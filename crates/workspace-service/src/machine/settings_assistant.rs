//! Machine-level Auto configuration.
//!
//! Presets compile locally from the selected inventory. A custom message may
//! use a hardened ACP session and a verified, proposal-only tool channel.
//! Only a separate owner action can confirm the exact preview. Chat and undo
//! state belong to the machine, never a project, sprint or task.
use super::{
    config_action, config_read, config_save, native::*, project_config as reader,
    project_config_save as write, settings, short_text,
};
use crate::native_routes::{auto_policy::Strategy, availability::Availability, RouteResolver};
#[path = "settings_assistant_preset.rs"]
mod preset;
#[path = "settings_assistant_preview.rs"]
mod preview;
use crate::short_text_engine::assistant::{self, Channel};
use cortex_engine::{broker::Handler, FutureResult};
use serde_json::{json, Map, Value};
use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, OnceLock},
    time::Duration,
};

/// One reply: engine start, session setup, the tool calls and the answer.
pub(super) const RUN_BUDGET: Duration = Duration::from_secs(420);
pub(super) const MAX_MESSAGE: usize = 4000;
const MAX_ANSWER: usize = 32 * 1024;
/// Exchanges kept; the oldest go first.
const MAX_ENTRIES: usize = 60;
/// Undoable applies kept; the oldest go first.
const MAX_REVISIONS: usize = 12;
const MAX_DIFF: usize = 600;
/// Rows of the difference a tool reply carries; the stored revision keeps up to `MAX_DIFF`.
const MAX_REPLY_DIFF: usize = 120;
const MAX_TOOL_REPLY: usize = 56 * 1024;
const MAX_EARLIER: usize = 6;
const MAX_EARLIER_TEXT: usize = 1500;
/// The surfaces this assistant may write, in the order they are applied: routing
/// first, because defaults and auxiliary choices refer to its routes. MCP servers,
/// connections and credentials are never among them.
const SURFACES: [&str; 6] = [
    "routing",
    "model_availability",
    "auxiliary_models",
    "user_defaults",
    "mcp_policy",
    "connection_limits",
];
/// The auxiliary jobs a complete configuration assigns a model to.
const AUX_JOBS: [&str; 7] = [
    "title",
    "sprint_title",
    "commit",
    "squash",
    "push",
    "question_translation",
    "task_classification",
];
/// The usage-policy fields of one MCP server the assistant may set. Launch commands,
/// arguments, environment values, credentials, file-system paths and `enabled` are the
/// owner's; the network flag can only be narrowed.
const MCP_POLICY_KEYS: [&str; 7] = [
    "allowedTools",
    "readOnlyTools",
    "coordinatorTools",
    "alwaysLoadTools",
    "roles",
    "engines",
    "network",
];

/// The three goals of the first message.
struct Goal {
    id: &'static str,
    label: &'static str,
    strategy: Strategy,
    complexity: &'static str,
    brief: &'static str,
}
const GOALS: [Goal; 3] = [
    Goal {
        id: "saving",
        label: "Minimal spend first, but quality must stay above average",
        strategy: Strategy::Fast,
        complexity: "normal",
        brief: "Prefer lower-effort work; keep flagship models out of general automation.",
    },
    Goal {
        id: "balanced",
        label: "Balance between quality and spend",
        strategy: Strategy::Balanced,
        complexity: "normal",
        brief: "Balance implementation, review and planning across selected subscription models.",
    },
    Goal {
        id: "quality",
        label: "Quality first, spend doesn't matter",
        strategy: Strategy::Quality,
        complexity: "high",
        brief:
            "Favor the most capable selected models for complex work without lifting owner limits.",
    },
];
fn goal(id: &str) -> Option<&'static Goal> {
    GOALS.iter().find(|g| g.id == id)
}

// ------------------------------------------------------------------ state

fn folder(state: &Path) -> PathBuf {
    state.join("settings-assistant")
}
fn chat_path(state: &Path) -> PathBuf {
    folder(state).join("chat.json")
}
fn empty_chat() -> Value {
    json!({"strategy":null,"models":null,"target":{"kind":"active"},"entries":[],"revisions":[]})
}
/// One reply being written: its state folder and whether it has published its end
/// state. A published run is no longer busy even while its row waits to be removed.
struct Run {
    state: PathBuf,
    published: std::sync::atomic::AtomicBool,
}
/// The replies being written, by entry id.
fn running() -> std::sync::MutexGuard<'static, std::collections::BTreeMap<String, Run>> {
    static RUNNING: OnceLock<Mutex<std::collections::BTreeMap<String, Run>>> = OnceLock::new();
    RUNNING
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}
/// Whether `state` has a run that has not published its end state yet. A run
/// publishes while it holds the chat lock, in one step with writing its end entry:
/// whoever sees the done or failed entry and then asks after the chat lock was
/// released also sees the run as published, and until then the run still blocks
/// every mutation, so a reply is never erased or built on before it is written.
/// Lock order everywhere: the chat lock first, then the run table.
fn blocked(runs: &std::collections::BTreeMap<String, Run>, state: &Path) -> bool {
    runs.values()
        .any(|run| run.state == state && !run.published.load(std::sync::atomic::Ordering::Acquire))
}
const CHAT_LOCK: &str = "settings-assistant.lock";
/// An early, advisory answer for a refusal before any work. It waits for the chat
/// lock, so a publication that is in flight has settled; the decisive check of each
/// mutation is `change_idle` or the admission in `begin`, made under that lock.
fn busy(state: &Path) -> bool {
    let _settled = settings::Lock::wait(state, CHAT_LOCK).ok();
    blocked(&running(), state)
}
fn busy_refusal(message: &'static str) -> Refused {
    refuse("assistant_busy", message)
}
fn read_chat(state: &Path) -> Result<Value> {
    let mut chat = settings::read_json(&chat_path(state), empty_chat())?;
    if !chat.is_object() || !chat["entries"].is_array() || !chat["revisions"].is_array() {
        return Err(refuse(
            "state_unreadable",
            "The settings assistant's chat could not be read.",
        ));
    }
    // A running entry with no live run (the service restarted mid-answer) reads as interrupted.
    let live = running();
    for entry in chat["entries"].as_array_mut().into_iter().flatten() {
        if entry["state"] == "running" && !live.contains_key(entry["id"].as_str().unwrap_or("")) {
            entry["state"] = json!("interrupted");
            entry["reason"] = json!("interrupted");
        }
    }
    Ok(chat)
}
fn change<T>(state: &Path, edit: impl FnOnce(&mut Value) -> T) -> Result<T> {
    let lock = settings::Lock::new(state, CHAT_LOCK)?;
    change_locked(state, &lock, edit)
}
/// A change that is refused while a reply is still being written; the check and the
/// write happen under one hold of the chat lock.
fn change_idle<T>(
    state: &Path,
    message: &'static str,
    edit: impl FnOnce(&mut Value) -> T,
) -> Result<T> {
    let lock = settings::Lock::new(state, CHAT_LOCK)?;
    if blocked(&running(), state) {
        return Err(busy_refusal(message));
    }
    change_locked(state, &lock, edit)
}
/// The read-modify-write of the chat; the caller holds the chat lock.
fn change_locked<T>(
    state: &Path,
    _lock: &settings::Lock,
    edit: impl FnOnce(&mut Value) -> T,
) -> Result<T> {
    let mut chat = read_chat(state)?;
    let out = edit(&mut chat);
    for (key, max) in [("entries", MAX_ENTRIES), ("revisions", MAX_REVISIONS)] {
        if let Some(items) = chat[key].as_array_mut() {
            if items.len() > max {
                items.drain(..items.len() - max);
            }
        }
    }
    settings::write_json(&chat_path(state), &chat)?;
    Ok(out)
}
fn new_id(prefix: &str) -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let seed = format!(
        "{}:{}:{:?}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed),
        std::time::SystemTime::now()
    );
    format!(
        "{prefix}_{}",
        &super::files::revision(seed.as_bytes())[..20]
    )
}

/// The chat as the screen shows it: no stored previous values or revision tokens.
fn chat_view(chat: &Value) -> Value {
    let revisions: Vec<Value> = chat["revisions"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|r| {
            let mut r = r.clone();
            if let Some(map) = r.as_object_mut() {
                map.remove("previous");
                map.remove("applied");
                map.remove("boundPreview");
            }
            r
        })
        .collect();
    json!({"strategy":chat["strategy"],"models":chat["models"],"target":chat["target"],"automationModels":chat["automationModels"],"entries":chat["entries"],
        "revisions":revisions,"preview":chat["pendingPreview"]["public"],
        "goals":GOALS.iter().map(|g| json!({"id":g.id,"label":g.label})).collect::<Vec<_>>()})
}

// -------------------------------------------------------------- secrets

/// Whether a key names something that must never reach a model.
fn secret_key(key: &str) -> bool {
    let k = key.to_ascii_lowercase();
    [
        "secret",
        "password",
        "passwd",
        "api_key",
        "apikey",
        "api-key",
        "credential",
        "authorization",
        "bearer",
        "cookie",
        "private_key",
        "privatekey",
        "access_token",
        "refresh_token",
        "id_token",
        "launch_command",
        "launchcommand",
        "environment",
        "endpoint",
    ]
    .iter()
    .any(|s| k.contains(s))
        || k == "token"
        || k == "env"
        || k == "key"
        || k == "command"
        || k == "args"
}
/// Whether a text looks like key or token material.
fn secret_text(text: &str) -> bool {
    let t = text.trim();
    if t.contains("PRIVATE KEY") || t.to_ascii_lowercase().starts_with("bearer ") {
        return true;
    }
    for prefix in [
        "sk-",
        "sk_",
        "ghp_",
        "gho_",
        "github_pat_",
        "xoxb-",
        "xoxp-",
        "AKIA",
        "eyJ",
        "AIza",
    ] {
        if t.starts_with(prefix) && t.len() >= 12 {
            return true;
        }
    }
    t.len() >= 40
        && !t.starts_with("xr_")
        && !t.starts_with("sha256:")
        && t.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_-+/=".contains(&b))
        && t.bytes().any(|b| b.is_ascii_digit())
        && t.bytes().any(|b| b.is_ascii_alphabetic())
}
/// A copy of `value` without secret-named fields, credential-like texts, absolute
/// paths and unbounded text. Applied to every tool reply.
pub(super) fn scrub(value: &Value) -> Value {
    match value {
        Value::Object(map) => Value::Object(
            map.iter()
                .filter(|(k, _)| !secret_key(k))
                .map(|(k, v)| (k.clone(), scrub(v)))
                .collect(),
        ),
        Value::Array(items) => Value::Array(items.iter().take(400).map(scrub).collect()),
        Value::String(s) if secret_text(s) => json!("[withheld]"),
        Value::String(s) if s.starts_with('/') && s.len() > 1 => json!("[path]"),
        Value::String(s) => json!(short_text::limited(s, 600)),
        other => other.clone(),
    }
}

/// The named fields of an object, nothing else. Plan facts are an allowlist: a field the
/// assistant should see is listed here, so a new secret-bearing field is never exposed
/// by accident (the reply is scrubbed as well).
fn pick(source: &Value, fields: &[&str]) -> Value {
    let mut out = Map::new();
    for field in fields {
        if !source[*field].is_null() {
            out.insert((*field).to_owned(), source[*field].clone());
        }
    }
    Value::Object(out)
}
fn each<'a>(value: &'a Value) -> impl Iterator<Item = &'a Value> {
    value.as_array().into_iter().flatten()
}
/// The plan and usage facts of the settings view, field by field: each account's engine,
/// provider, state and session limit; per account and engine the plan name (OpenKodo's,
/// from `plan_of`), the usage windows with their used percent and reset time; the
/// quota percentages observed; the weekly pace; and every limited target's effective
/// session and request-per-minute limits with where each comes from. Credentials,
/// endpoints, launch commands and paths are not in the list.
fn plans(view: &Value, plan_of: impl Fn(&str) -> Option<String>) -> Value {
    let connections: Vec<Value> = each(&view["connections"])
        .map(|c| {
            let mut row = pick(
                c,
                &["id", "engine", "label", "state", "sessions", "checkedAt"],
            );
            for (from, to) in [
                ("provider", "provider"),
                ("authMode", "authMode"),
                ("qualified", "qualified"),
            ] {
                if !c["detail"][from].is_null() {
                    row[to] = c["detail"][from].clone();
                }
            }
            if let Some(plan) = c["id"].as_str().and_then(&plan_of) {
                row["plan"] = json!(plan);
            }
            row
        })
        .collect();
    let usage: Vec<Value> = each(&view["usage"])
        .map(|u| {
            let mut row = pick(
                u,
                &[
                    "engine",
                    "providerId",
                    "connected",
                    "window",
                    "usedPercent",
                    "resetAt",
                    "observedAt",
                ],
            );
            row["windows"] = json!(each(&u["windows"])
                .map(|w| pick(w, &["name", "usedPercent", "resetAt", "observedAt"]))
                .collect::<Vec<_>>());
            if let Some(plan) = u["providerId"].as_str().and_then(&plan_of) {
                row["plan"] = json!(plan);
            }
            row
        })
        .collect();
    let mut observed = Map::new();
    for (engine, readings) in view["config"]["quotaObserved"]
        .as_object()
        .into_iter()
        .flatten()
    {
        observed.insert(
            engine.clone(),
            json!(each(readings)
                .map(|r| pick(r, &["window", "percent", "connectionId", "windowMinutes"]))
                .collect::<Vec<_>>()),
        );
    }
    let pace: Vec<Value> = each(&view["config"]["modelAvailability"]["pace"])
        .map(|p| {
            let mut row = pick(
                p,
                &[
                    "engine",
                    "connection",
                    "window",
                    "used",
                    "remaining",
                    "resetsAt",
                    "daysLeft",
                    "dailyBudget",
                    "expectedDaily",
                    "observedDays",
                    "enoughToday",
                    "lastsUntilReset",
                    "recommendation",
                ],
            );
            row["recent"] = json!(each(&p["recent"])
                .map(|d| pick(d, &["date", "used"]))
                .collect::<Vec<_>>());
            row
        })
        .collect();
    // The slot table names its target `key`, a word the scrub treats as secret.
    let slots: Vec<Value> = each(&view["config"]["modelAvailability"]["slots"])
        .map(|r| {
            let mut row = pick(
                r,
                &[
                    "active",
                    "waiting",
                    "maxSlots",
                    "rpm",
                    "requestsLastMinute",
                    "slotsSource",
                    "rpmSource",
                ],
            );
            row["target"] = r["key"].clone();
            row
        })
        .collect();
    json!({"connections":connections,"usage":usage,"quotaObserved":observed,
        "pace":pace,"slots":slots})
}

// ------------------------------------------------------------------ diff

fn leaves(prefix: &str, value: &Value, out: &mut Vec<(String, Value)>) {
    match value {
        Value::Object(map) if !map.is_empty() => {
            for (k, v) in map {
                leaves(&format!("{prefix}.{k}"), v, out);
            }
        }
        Value::Array(items) if items.iter().any(|v| v.is_object() || v.is_array()) => {
            for (i, v) in items.iter().enumerate() {
                leaves(&format!("{prefix}[{i}]"), v, out);
            }
        }
        other => out.push((prefix.to_owned(), other.clone())),
    }
}
fn shown(value: &Value) -> String {
    short_text::limited(&value.to_string(), 160)
}
/// The leaf-level difference of two surface values, as `{path, before, after}` rows.
pub(super) fn diff(surface: &str, before: &Value, after: &Value) -> Vec<Value> {
    let (mut a, mut b) = (Vec::new(), Vec::new());
    leaves(surface, before, &mut a);
    leaves(surface, after, &mut b);
    let (a, b): (Map<String, Value>, Map<String, Value>) =
        (a.into_iter().collect(), b.into_iter().collect());
    let mut rows = Vec::new();
    let paths: BTreeSet<&String> = a.keys().chain(b.keys()).collect();
    for path in paths {
        let (x, y) = (a.get(path), b.get(path));
        if x != y {
            rows.push(json!({"path":path,
                "before":x.map(shown),"after":y.map(shown)}));
        }
    }
    rows
}

// ------------------------------------------------- switched-on models

/// The models the owner switched on, per engine: the routing surface's `enabled` list
/// of each engine (Settings, Orchestration, Models). An empty or missing list means no
/// model of that engine is on; route selection treats it the same way.
fn enabled_models(view: &Value) -> std::collections::BTreeMap<String, BTreeSet<String>> {
    let engines = &view["config"]["surfaces"]["routing"]["engines"];
    ["claude-agent-acp", "codex-acp", "opencode"]
        .iter()
        .map(|e| {
            let on = engines[*e]["enabled"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect();
            ((*e).to_owned(), on)
        })
        .collect()
}

fn enabled_list(routing: &Value, engine: &str) -> BTreeSet<String> {
    routing["engines"][engine]["enabled"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect()
}

/// The catalogue reduced to the switched-on models, and the engines left with none.
fn usable_models(
    catalogue: &Value,
    on: &std::collections::BTreeMap<String, BTreeSet<String>>,
    only: Option<&str>,
) -> (Map<String, Value>, Vec<String>) {
    let mut none = Vec::new();
    let out = catalogue
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(engine, _)| only.is_none_or(|o| o == engine.as_str()))
        .map(|(engine, c)| {
            let mut c = c.clone();
            if let Some(models) = c["models"].as_array_mut() {
                models.retain(|m| {
                    m["id"]
                        .as_str()
                        .is_some_and(|id| on.get(engine).is_some_and(|a| a.contains(id)))
                });
                if models.is_empty() {
                    none.push(engine.clone());
                }
            }
            (engine.clone(), c)
        })
        .collect();
    (out, none)
}

// ------------------------------------------------- the owner's selection

/// One model of the owner's selection, as `(engine, model id)`.
type Pair = (String, String);
const ENGINE_IDS: [&str; 3] = ["claude-agent-acp", "codex-acp", "opencode"];

fn pairs_json(pairs: &[Pair]) -> Value {
    json!(pairs
        .iter()
        .map(|(e, m)| json!({"engine":e,"id":m}))
        .collect::<Vec<_>>())
}
/// Every switched-on model, in a stable order.
fn all_switched_on(view: &Value) -> Vec<Pair> {
    enabled_models(view)
        .into_iter()
        .flat_map(|(e, ms)| ms.into_iter().map(move |m| (e.clone(), m)))
        .collect()
}
/// The `models` parameter: `[{engine, id}]` of switched-on models. `None` when absent.
fn selection_param(view: &Value, p: &Value) -> Result<Option<Vec<Pair>>> {
    if p["models"].is_null() {
        return Ok(None);
    }
    let list = p["models"]
        .as_array()
        .filter(|a| a.len() <= 1000)
        .ok_or_else(|| {
            refuse(
                "invalid_models",
                "models must be a list of {engine, id} of switched-on models.",
            )
        })?;
    let on = enabled_models(view);
    let mut out = BTreeSet::new();
    let mut off = Vec::new();
    for item in list {
        let (Some(engine), Some(id)) = (item["engine"].as_str(), item["id"].as_str()) else {
            return Err(refuse(
                "invalid_models",
                "Each selected model names its engine and its id.",
            ));
        };
        if !ENGINE_IDS.contains(&engine) {
            return Err(refuse(
                "invalid_models",
                format!("'{engine}' is not an engine of this machine."),
            ));
        }
        if !on.get(engine).is_some_and(|a| a.contains(id)) {
            off.push(format!("{engine}/{id}"));
        }
        out.insert((engine.to_owned(), id.to_owned()));
    }
    if !off.is_empty() {
        return Err(refuse(
            "model_not_switched_on",
            format!("These models are not switched on under Settings, Orchestration, Models, so they cannot be selected: {}.", off.join(", ")),
        ));
    }
    if out.is_empty() {
        return Err(refuse(
            "invalid_models",
            "Select at least one switched-on model for the configuration to use.",
        ));
    }
    Ok(Some(out.into_iter().collect()))
}
/// The selection a reply runs on: the one sent, else the chat's remembered one (minus models switched off since),
/// else every switched-on model.
fn effective_selection(view: &Value, chat: &Value, p: &Value) -> Result<Vec<Pair>> {
    if let Some(sent) = selection_param(view, p)? {
        return Ok(sent);
    }
    let on = enabled_models(view);
    let remembered: Vec<Pair> = chat["models"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|m| {
            Some((
                m["engine"].as_str()?.to_owned(),
                m["id"].as_str()?.to_owned(),
            ))
        })
        .filter(|(e, m)| on.get(e).is_some_and(|a| a.contains(m)))
        .collect();
    let chosen = if chat["models"].is_array() {
        remembered
    } else {
        all_switched_on(view)
    };
    // With nothing switched on the selection is empty: the assistant says so and engages nothing.
    Ok(chosen)
}

/// The automatic provider pool of a routing value: the models an engine lists as automatic while the
/// engine takes part in `providers` (every engine when the value names no providers).
fn automatic_pool(routing: &Value) -> BTreeSet<Pair> {
    let providers: Option<BTreeSet<&str>> = routing["providers"]
        .as_array()
        .map(|a| a.iter().filter_map(Value::as_str).collect());
    let mut pool = BTreeSet::new();
    for engine in ENGINE_IDS {
        if providers.as_ref().is_some_and(|p| !p.contains(engine)) {
            continue;
        }
        for model in each(&routing["engines"][engine]["auto"]) {
            if let Some(id) = model.as_str() {
                pool.insert((engine.to_owned(), id.to_owned()));
            }
        }
    }
    pool
}

/// Whether a proposed field carries a value (an empty list, map or string carries none).
fn carries(v: &Value) -> bool {
    !(v.is_null()
        || v.as_array().is_some_and(Vec::is_empty)
        || v.as_object().is_some_and(Map::is_empty)
        || v.as_str().is_some_and(str::is_empty))
}

/// The runtime coverage rule for a proposed routing value, with the owner's selection `selected`.
/// Every selected model must be automatic with at least one tier, on an engine that automatic routing
/// uses and no deny entry refuses; no unselected switched-on model may be engaged (automatic, coordinator or pin).
/// A model outside the automatic provider pool is refused when the proposal newly gives it tiers, preferred
/// work or quota windows (`model_outside_automatic_pool`); the proposal is never changed into another one.
/// What a saved legacy configuration still carries for such a model, unchanged by the proposal, is normalized
/// (preferred work, tiers and the efforts that depend on them are cleared) so the saved file has no problem
/// the page would flag.
/// Returns the normalized value and what was cleared.
fn selection_rule(
    view: &Value,
    selected: &[Pair],
    value: &Value,
) -> std::result::Result<(Value, Vec<String>), Denied> {
    let on = enabled_models(view);
    let chosen: BTreeSet<&Pair> = selected.iter().collect();
    let auto_of = |v: &Value, engine: &str| -> BTreeSet<String> {
        v["engines"][engine]["auto"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect()
    };
    // 1. Nothing the owner left out may be engaged.
    let mut engaged = Vec::new();
    let mut check = |engine: &str, model: &str, place: &str| {
        let pair = (engine.to_owned(), model.to_owned());
        if on.get(engine).is_some_and(|a| a.contains(model)) && !chosen.contains(&pair) {
            engaged.push(format!("{engine}/{model} (in {place})"));
        }
    };
    for engine in ENGINE_IDS {
        for m in auto_of(value, engine) {
            check(engine, &m, "the auto list");
        }
    }
    for (role, p) in value["pins"].as_object().into_iter().flatten() {
        if let (Some(e), Some(m)) = (p["engine"].as_str(), p["model"].as_str()) {
            check(e, m, &format!("the {role} pin"));
        }
    }
    for c in value["coordinatorModels"].as_array().into_iter().flatten() {
        if let (Some(e), Some(m)) = (c["engine"].as_str(), c["model"].as_str()) {
            check(e, m, "the coordinator models");
        }
    }
    engaged.sort();
    engaged.dedup();
    if !engaged.is_empty() {
        return Err(denied(
            "unselected_model_engaged",
            format!("The owner did not select these models for orchestration, so they must stay out of automatic routing, the coordinator models and the pins: {}. Remove them; the runtime clears their preferred work and tiers.", engaged.join(", ")),
        ));
    }
    // 2. Every selected model is engaged.
    let providers: Option<BTreeSet<&str>> = value["providers"]
        .as_array()
        .map(|a| a.iter().filter_map(Value::as_str).collect());
    let deny: Vec<&str> = value["deny"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    let mut missing = Vec::new();
    for (engine, id) in selected {
        let mut why = Vec::new();
        if !auto_of(value, engine).contains(id) {
            why.push(format!("models.{engine}.auto must list it"));
        }
        let tiers = &value["engines"][engine]["tiers"][id.as_str()];
        if !(tiers.is_string() || tiers.as_array().is_some_and(|a| !a.is_empty())) {
            why.push(format!(
                "models.{engine}.tiers.{id} needs at least one tier"
            ));
        }
        if providers
            .as_ref()
            .is_some_and(|p| !p.contains(engine.as_str()))
        {
            why.push(format!("providers must include {engine}"));
        }
        if let Some(token) = deny
            .iter()
            .find(|t| **t == id || **t == format!("{engine}/{id}") || **t == format!("{engine}/*"))
        {
            why.push(format!("the deny entry '{token}' refuses it"));
        }
        if !why.is_empty() {
            missing.push(format!("{engine}/{id} ({})", why.join("; ")));
        }
    }
    if !missing.is_empty() {
        return Err(denied(
            "selected_models_not_engaged",
            format!("The owner selected these models for orchestration, so each must be automatic with at least one tier (and preferred work that fits it): {}.", missing.join("; ")),
        ));
    }
    // 3. No model outside the automatic provider pool is newly given tiers, work or quota windows.
    let pool = automatic_pool(value);
    let before = &view["config"]["surfaces"]["routing"];
    let mut newly: std::collections::BTreeMap<String, Vec<String>> = Default::default();
    for engine in ENGINE_IDS {
        let outside = |m: &str| !pool.contains(&(engine.to_owned(), m.to_owned()));
        let (now, was) = (&value["engines"][engine], &before["engines"][engine]);
        let mut add = |model: &str, what: String| {
            let list = newly.entry(format!("{engine}/{model}")).or_default();
            if !list.contains(&what) {
                list.push(what);
            }
        };
        for (m, v) in now["tiers"].as_object().into_iter().flatten() {
            if outside(m) && carries(v) && was["tiers"][m.as_str()] != *v {
                add(m, "tiers".into());
            }
        }
        for (m, p) in now["policy"].as_object().into_iter().flatten() {
            for (key, word) in [
                ("preferredFor", "preferred work"),
                ("preferredWhen", "a preferred-when condition"),
                ("tierEfforts", "tier efforts"),
            ] {
                if outside(m) && carries(&p[key]) && was["policy"][m.as_str()][key] != p[key] {
                    add(m, word.into());
                }
            }
        }
        for row in each(&now["quota"]) {
            let window = row["window"].as_str().unwrap_or("?");
            for m in each(&row["models"]).filter_map(Value::as_str) {
                let listed = each(&was["quota"])
                    .any(|r| r["window"] == window && each(&r["models"]).any(|x| x == m));
                if outside(m) && !listed {
                    add(m, format!("quota window {window}"));
                }
            }
        }
    }
    if !newly.is_empty() {
        let list: Vec<String> = newly
            .into_iter()
            .map(|(model, what)| format!("{model} ({})", what.join(", ")))
            .collect();
        return Err(denied(
            "model_outside_automatic_pool",
            format!("These models are outside the automatic provider pool (not in their engine's auto list, or their engine is not in providers), so they cannot get tiers, preferred work or quota windows: {}. Remove those entries to keep the models manual-only, or list each model under models.<engine>.auto with its engine in providers.", list.join("; ")),
        ));
    }
    // 4. Normalize what a saved legacy configuration still carries for them, unchanged by the proposal.
    let mut out = value.clone();
    let mut cleared = Vec::new();
    for engine in ENGINE_IDS {
        let auto: BTreeSet<String> = pool
            .iter()
            .filter(|(e, _)| e == engine)
            .map(|(_, m)| m.clone())
            .collect();
        let names: BTreeSet<String> = ["tiers", "policy"]
            .iter()
            .flat_map(|k| {
                value["engines"][engine][*k]
                    .as_object()
                    .into_iter()
                    .flatten()
                    .map(|(m, _)| m.clone())
            })
            .collect();
        for model in names.into_iter().filter(|m| !auto.contains(m)) {
            let mut did = Vec::new();
            if let Some(t) = out["engines"][engine]["tiers"].as_object_mut() {
                if t.remove(&model).is_some() {
                    did.push("tiers");
                }
            }
            if let Some(policy) = out["engines"][engine]["policy"][model.as_str()].as_object_mut() {
                for (key, word) in [
                    ("preferredFor", "preferred work"),
                    ("preferredWhen", "preferred-when condition"),
                    ("tierEfforts", "tier efforts"),
                ] {
                    if policy.remove(key).is_some_and(|v| !v.is_null()) {
                        did.push(word);
                    }
                }
                if policy.is_empty() {
                    if let Some(all) = out["engines"][engine]["policy"].as_object_mut() {
                        all.remove(&model);
                    }
                }
            }
            if !did.is_empty() {
                cleared.push(format!("{engine}/{model}: cleared {}", did.join(", ")));
            }
        }
    }
    Ok((out, cleared))
}

/// Every model a proposed surface value names, as `engine/model`, with where it is named.
/// Tier and policy entries count only when they are new or changed.
fn named_models(surface: &str, value: &Value, current: &Value) -> Vec<(String, String, String)> {
    let mut out = Vec::new();
    let mut add = |engine: Option<&str>, model: Option<&str>, place: &str| {
        if let (Some(e), Some(m)) = (engine, model) {
            out.push((e.to_owned(), m.to_owned(), place.to_owned()));
        }
    };
    match surface {
        "routing" => {
            for (engine, c) in value["engines"].as_object().into_iter().flatten() {
                for m in c["auto"].as_array().into_iter().flatten() {
                    add(Some(engine), m.as_str(), "the auto list");
                }
                for key in ["tiers", "policy"] {
                    for (m, v) in c[key].as_object().into_iter().flatten() {
                        // An inert entry already saved for a model that is off may stay.
                        if current["engines"][engine][key][m] != *v {
                            add(Some(engine), Some(m), key);
                        }
                    }
                }
            }
            for (role, p) in value["pins"].as_object().into_iter().flatten() {
                add(
                    p["engine"].as_str(),
                    p["model"].as_str(),
                    &format!("the {role} pin"),
                );
            }
            for c in value["coordinatorModels"].as_array().into_iter().flatten() {
                add(
                    c["engine"].as_str(),
                    c["model"].as_str(),
                    "the coordinator models",
                );
            }
        }
        "model_availability" => {
            for r in value["rules"].as_array().into_iter().flatten() {
                if r["scope"] == "model" {
                    if let Some((e, m)) = r["target"].as_str().and_then(|t| t.split_once('/')) {
                        add(Some(e), Some(m), "a model availability rule");
                    }
                }
            }
        }
        "auxiliary_models" => {
            for (job, c) in value.as_object().into_iter().flatten() {
                add(
                    c["engine"].as_str(),
                    c["model"].as_str(),
                    &format!("the {job} auxiliary model"),
                );
            }
        }
        "user_defaults" => {
            let c = &value["coordinator"];
            add(
                c["engine"].as_str(),
                c["model"].as_str(),
                "the default coordinator",
            );
        }
        _ => {}
    }
    out
}

/// The runtime rule that the assistant works only with the models the owner switched on:
/// it never changes the `enabled` lists, and never names a model that is off.
fn off_models(view: &Value, surface: &str, value: &Value) -> Option<Denied> {
    let on = enabled_models(view);
    let current = &view["config"]["surfaces"]["routing"];
    if surface == "routing" && value.is_object() {
        let mut changed = Vec::new();
        for engine in on.keys() {
            let proposed = enabled_list(value, engine);
            if proposed != on[engine] {
                let mut names: Vec<String> = proposed
                    .symmetric_difference(&on[engine])
                    .map(|m| format!("{engine}/{m}"))
                    .collect();
                names.sort();
                changed.extend(names);
            }
        }
        if !changed.is_empty() {
            return Some(denied(
                "enabled_models_are_the_owners",
                format!("Which models are switched on is the owner's choice under Settings, Orchestration, Models; this assistant cannot change it. Keep every engine's enabled list exactly as read_settings returned it (these differ: {}).", changed.join(", ")),
            ));
        }
    }
    let mut off: Vec<String> = named_models(surface, value, current)
        .into_iter()
        .filter(|(e, m, _)| !on.get(e).is_some_and(|a| a.contains(m)))
        .map(|(e, m, place)| format!("{e}/{m} (in {place})"))
        .collect();
    off.sort();
    off.dedup();
    if off.is_empty() {
        return None;
    }
    Some(denied(
        "model_not_switched_on",
        format!("These models are not switched on by the owner (Settings, Orchestration, Models) and cannot be used: {}. Use only models read_models lists, and remove these references.", off.join(", ")),
    ))
}

/// The settable usage policy of every registered MCP server (plus `enabled`, read-only).
fn mcp_policy_value(rows: &[Value]) -> Value {
    let mut servers = Map::new();
    for r in rows {
        let mut o = Map::new();
        o.insert("enabled".into(), r["enabled"].clone());
        for k in MCP_POLICY_KEYS {
            o.insert(k.into(), r[k].clone());
        }
        if let Some(name) = r["name"].as_str() {
            servers.insert(name.to_owned(), Value::Object(o));
        }
    }
    json!({"servers":servers})
}
/// A partial policy laid over the current one: a server or field not named keeps its value.
fn merge_mcp_policy(current: &Value, proposed: &Value) -> Value {
    let mut out = current.clone();
    for (name, p) in proposed["servers"].as_object().into_iter().flatten() {
        for (k, v) in p.as_object().into_iter().flatten() {
            if out["servers"][name].is_object() {
                out["servers"][name][k] = v.clone();
            }
        }
    }
    out
}
/// The editor rows with the policy fields of `policy` laid over them.
fn mcp_rows_with(rows: &[Value], policy: &Value) -> Vec<Value> {
    rows.iter()
        .map(|r| {
            let mut r = r.clone();
            if let Some(p) = r["name"]
                .as_str()
                .and_then(|n| policy["servers"][n].as_object())
            {
                for k in MCP_POLICY_KEYS {
                    if let Some(v) = p.get(k) {
                        r[k] = v.clone();
                    }
                }
            }
            r
        })
        .collect()
}
/// A partial connection-limits value laid over the current one.
fn merge_limits(current: &Value, proposed: &Value) -> Value {
    let mut out = current.clone();
    for (id, n) in proposed["maxConcurrentSessions"]
        .as_object()
        .into_iter()
        .flatten()
    {
        if out["maxConcurrentSessions"].get(id).is_some() {
            out["maxConcurrentSessions"][id] = n.clone();
        }
    }
    out
}

// ----------------------------------------------------------------- tools

fn tools() -> Value {
    let read = json!({"readOnlyHint":true,"destructiveHint":false,"idempotentHint":true,"openWorldHint":false});
    let stage = json!({"readOnlyHint":false,"destructiveHint":false,"idempotentHint":false,"openWorldHint":false});
    json!([
        {"name":"read_settings","description":"Read the effective model settings of this machine: the routing, model availability, auxiliary model and default surfaces, the revision of each, and the saved profiles.",
         "inputSchema":{"type":"object","properties":{},"additionalProperties":false},"annotations":read},
        {"name":"read_models","description":"Read the models the owner switched on (Settings, Orchestration, Models) per engine: each model's route id, label, advertised efforts and context window, and whether it was observed on a connected account. Only these models may be used; models that are switched off are not listed and cannot be configured. An engine with nothing switched on has no usable models. Also the providers availability rules can name.",
         "inputSchema":{"type":"object","properties":{
            "engine":{"type":"string","enum":["claude-agent-acp","codex-acp","opencode"],"description":"Only this engine's models; omitted reads every engine."}},
          "additionalProperties":false},"annotations":read},
        {"name":"read_plans","description":"Read the plan and usage facts of each connected account: engine, provider, plan tier where known, the usage windows observed so far, the weekly pace and the slot use. Never returns credentials.",
         "inputSchema":{"type":"object","properties":{},"additionalProperties":false},"annotations":read},
        {"name":"propose_configuration","description":"Prepare an owner-confirmable preview only. Use one of the preset goals as a starting point and optionally assign exact primary models to work kinds. This never changes Settings or saved profiles.",
            "inputSchema":{"type":"object","properties":{
                "goal":{"type":"string","enum":["saving","balanced","quality"],"description":"Base preset to use."},
                "work":{"type":"object","description":"Map work kind to exact {engine, model} primary overrides. Omit to use the base preset."}
            },"required":["goal"],"additionalProperties":false},"annotations":stage}
    ])
}

/// How a Codex model reaches the channel, rendered from [`tools`] itself (Codex's code
/// mode lists MCP tools by name only). Derived output, never authored per tool.
fn cheat_sheet() -> String {
    let server = assistant::SERVER;
    let mut out = format!(
        "# Settings assistant tools (code mode)\n\nThese tools are nested tools of `exec`; they are not \
         listed in its description, but they exist. Call them as \
         `await tools.mcp__{server}__<name>({{...}})` and print the result with `text(...)`; `ALL_TOOLS` lists them too.\n"
    );
    for tool in tools().as_array().into_iter().flatten() {
        let name = tool["name"].as_str().unwrap_or("");
        let required: Vec<&str> = tool["inputSchema"]["required"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect();
        let mut args = Vec::new();
        let mut example = Vec::new();
        for (arg, spec) in tool["inputSchema"]["properties"]
            .as_object()
            .into_iter()
            .flatten()
        {
            let kind = spec["type"].as_str().unwrap_or("string");
            let needed = required.contains(&arg.as_str());
            args.push(format!(
                "{arg} ({kind}, {}): {}",
                if needed { "required" } else { "optional" },
                spec["description"].as_str().unwrap_or("")
            ));
            if needed {
                example.push(match kind {
                    "string" => format!("{arg}: \"...\""),
                    "object" => format!("{arg}: {{}}"),
                    _ => format!("{arg}: 1"),
                });
            }
        }
        out.push_str(&format!(
            "\n- `{name}`: {}\n  Arguments: {}\n  `text(JSON.stringify(await tools.mcp__{server}__{name}({{{}}})))`\n",
            tool["description"].as_str().unwrap_or(""),
            if args.is_empty() { "none".to_owned() } else { args.join("; ") },
            example.join(", ")
        ));
    }
    out
}

/// One tool refusal: the code and the exact reason the model is told.
type Denied = (String, String);
fn denied(code: &str, message: impl Into<String>) -> Denied {
    (code.to_owned(), message.into())
}
fn from_refusal(r: Refused) -> Denied {
    (r.code.to_owned(), r.message)
}

/// The tool channel of one assistant reply. `entry` is the chat exchange the reply answers.
#[derive(Clone)]
pub(super) struct Toolbox {
    config: crate::Config,
    entry: String,
    target: Value,
    goal: &'static str,
    /// Selected models, when reading inventory for a model-backed proposal.
    selected: Option<Vec<Pair>>,
}
impl Toolbox {
    fn view(&self) -> std::result::Result<Value, Denied> {
        config_read::read_passive(&self.config).map_err(from_refusal)
    }
    fn surface_values(&self, view: &Value) -> Value {
        let surfaces = &view["config"]["surfaces"];
        let mut out = Map::new();
        for s in SURFACES {
            out.insert(s.into(), surfaces[s].clone());
        }
        out.insert(
            "mcp_policy".into(),
            self.mcp_rows()
                .map(|(rows, _)| mcp_policy_value(&rows))
                .unwrap_or(Value::Null),
        );
        out.insert(
            "connection_limits".into(),
            self.connection_limits()
                .map(|(v, _)| v)
                .unwrap_or(Value::Null),
        );
        Value::Object(out)
    }
    fn revisions(&self, view: &Value) -> Value {
        let mut out = Map::new();
        for s in SURFACES {
            out.insert(s.into(), view["config"]["revisions"][s].clone());
        }
        out.insert(
            "mcp_policy".into(),
            self.mcp_rows()
                .map(|(_, t)| json!(t))
                .unwrap_or(Value::Null),
        );
        out.insert(
            "connection_limits".into(),
            self.connection_limits()
                .map(|(_, t)| json!(t))
                .unwrap_or(Value::Null),
        );
        Value::Object(out)
    }

    /// The machine MCP registry as the editor's rows (environment values never included,
    /// built-in servers left out) and its revision.
    fn mcp_rows(&self) -> Result<(Vec<Value>, String)> {
        let path = reader::owner_folder(&self.config)?.join("mcp-servers.json");
        let bytes = reader::read_plain(&path, true)?;
        let observed = crate::config_read_model::mcp::observation(&path, bytes.as_deref())
            .map_err(|_| {
                refuse(
                    "invalid_mcp_registry",
                    "The MCP registry could not be read.",
                )
            })?;
        if observed["ok"] != true {
            return Err(refuse(
                "invalid_mcp_registry",
                "The MCP registry could not be read.",
            ));
        }
        let result = &observed["result"];
        let rows = crate::config_read_model::mcp::editor_rows(result)
            .as_array()
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .filter(|r| {
                !r["name"]
                    .as_str()
                    .is_some_and(crate::native_mcp::installed_builtin)
            })
            .collect();
        Ok((
            rows,
            result["revision"].as_str().unwrap_or("absent").to_owned(),
        ))
    }
    /// The connections' session limits and the revision of the registry.
    fn connection_limits(&self) -> Result<(Value, String)> {
        let path = reader::owner_folder(&self.config)?.join("connections.json");
        let bytes = reader::read_plain(&path, true)?;
        let input = config_action::registry_json::RegistryJson::parse(bytes.as_deref())?;
        let registry = config_action::registry::normalize(&input.value)?;
        let mut limits = Map::new();
        for (id, r) in registry["connections"].as_object().into_iter().flatten() {
            limits.insert(id.clone(), r["max_concurrent_sessions"].clone());
        }
        Ok((
            json!({"maxConcurrentSessions":limits}),
            write::token(bytes.as_deref()),
        ))
    }
    /// The revision token a surface's save is checked against, as the apply recorded it.
    fn token_of(&self, view: &Value, surface: &str) -> Value {
        match surface {
            "mcp_policy" => self
                .mcp_rows()
                .map(|(_, t)| json!(t))
                .unwrap_or(Value::Null),
            "connection_limits" => self
                .connection_limits()
                .map(|(_, t)| json!(t))
                .unwrap_or(Value::Null),
            _ => view["tokens"][surface].clone(),
        }
    }
    fn save_mcp_policy(&self, value: &Value) -> std::result::Result<Value, Denied> {
        let (rows, token) = self.mcp_rows().map_err(from_refusal)?;
        let params = json!({"surface":"mcp_servers","value":mcp_rows_with(&rows, value),
            "tokens":{"mcp_servers":token}});
        write::user_mcp::save(&self.config, &params).map_err(from_refusal)
    }
    fn check_mcp_policy(&self, value: &Value) -> std::result::Result<&'static str, Denied> {
        let bad = |m: String| denied("invalid_mcp_policy", m);
        let (rows, token) = self.mcp_rows().map_err(from_refusal)?;
        let servers = value["servers"]
            .as_object()
            .filter(|_| value.as_object().is_some_and(|o| o.len() == 1));
        let Some(servers) = servers else {
            return Err(bad("An mcp_policy value is {\"servers\": {<server name>: {allowedTools, readOnlyTools, coordinatorTools, alwaysLoadTools, roles, engines, network}}} naming servers read_settings lists.".into()));
        };
        let strings = |v: &Value, max: usize| {
            v.as_array().is_some_and(|a| {
                a.len() <= max
                    && a.iter()
                        .all(|s| s.as_str().is_some_and(|s| !s.is_empty() && s.len() <= 256))
            })
        };
        for (name, policy) in servers {
            let Some(row) = rows.iter().find(|r| r["name"] == name.as_str()) else {
                return Err(bad(format!("'{name}' is not a registered MCP server; only servers read_settings lists can be set.")));
            };
            let Some(policy) = policy.as_object() else {
                return Err(bad(format!("{name}: the policy must be an object.")));
            };
            for (key, v) in policy {
                match key.as_str() {
                    "enabled" => {
                        if *v != row["enabled"] {
                            return Err(denied("mcp_enabled_is_the_owners", format!("{name}: whether a server is enabled is the owner's choice; keep enabled as read.")));
                        }
                    }
                    "network" => {
                        if !v.is_boolean() || (*v == true && row["network"] != true) {
                            return Err(denied("mcp_network_is_the_owners", format!("{name}: network must be a boolean and the assistant can only turn it off, never on.")));
                        }
                    }
                    "allowedTools" | "readOnlyTools" if !strings(v, 500) => {
                        return Err(bad(format!(
                            "{name}.{key} must be a list of tool names (at most 500)."
                        )));
                    }
                    "coordinatorTools" | "alwaysLoadTools" | "roles" | "engines"
                        if !(v.is_null() || strings(v, 500)) =>
                    {
                        return Err(bad(format!(
                            "{name}.{key} must be null or a list of names."
                        )));
                    }
                    "engines"
                        if v.as_array().is_some_and(|a| {
                            a.iter()
                                .any(|e| !ENGINE_IDS.contains(&e.as_str().unwrap_or("")))
                        }) =>
                    {
                        return Err(bad(format!(
                            "{name}.engines may name only {}.",
                            ENGINE_IDS.join(", ")
                        )));
                    }
                    "allowedTools" | "readOnlyTools" | "coordinatorTools" | "alwaysLoadTools"
                    | "roles" | "engines" => {}
                    other => {
                        return Err(bad(format!("{name}.{other} cannot be set here. Settable: {}. Commands, arguments, environment, credentials and paths are the owner's.", MCP_POLICY_KEYS.join(", "))));
                    }
                }
            }
        }
        // The Settings save's own validation, without writing.
        let merged = merge_mcp_policy(&mcp_policy_value(&rows), value);
        let params = json!({"surface":"mcp_servers","value":mcp_rows_with(&rows, &merged),
            "tokens":{"mcp_servers":token}});
        write::user_mcp::save_with(&self.config, &params, |_, _| Ok(()))
            .map(|_| "full")
            .map_err(from_refusal)
    }
    fn check_connection_limits(&self, value: &Value) -> std::result::Result<&'static str, Denied> {
        let (current, _) = self.connection_limits().map_err(from_refusal)?;
        let limits = value["maxConcurrentSessions"]
            .as_object()
            .filter(|_| value.as_object().is_some_and(|o| o.len() == 1));
        let Some(limits) = limits else {
            return Err(denied("invalid_connection_limits", "A connection_limits value is {\"maxConcurrentSessions\": {<connection id>: 1-64}} naming connections read_settings lists."));
        };
        for (id, n) in limits {
            if current["maxConcurrentSessions"].get(id).is_none() {
                return Err(denied(
                    "invalid_connection_limits",
                    format!("'{id}' is not a registered connection."),
                ));
            }
            if !n.as_u64().is_some_and(|n| (1..=64).contains(&n)) {
                return Err(denied(
                    "invalid_connection_limits",
                    format!("{id}: the session limit must be an integer from 1 through 64."),
                ));
            }
        }
        Ok("full")
    }
    fn save_connection_limits_at(
        &self,
        value: &Value,
        expected: &Value,
    ) -> std::result::Result<Value, Denied> {
        let expected = match expected.as_str() {
            Some(expected) => expected.to_owned(),
            None => self.connection_limits().map_err(from_refusal)?.1,
        };
        config_action::assistant_limits(&self.config, value, &expected).map_err(from_refusal)
    }

    fn read_settings(&self) -> std::result::Result<Value, Denied> {
        let view = self.view()?;
        let profiles: Vec<Value> = view["config"]["profiles"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|p| json!({"id":p["id"],"name":p["name"],"description":p["description"]}))
            .collect();
        Ok(
            json!({"surfaces":self.surface_values(&view),"revisions":self.revisions(&view),
            "activeProfile":view["config"]["active"],"profiles":profiles,
            "target":self.target,"goal":self.goal,
            "selectedModels":self.selected.as_deref().map(pairs_json)}),
        )
    }
    fn read_models(&self, args: &Value) -> std::result::Result<Value, Denied> {
        let view = self.view()?;
        let only = args["engine"].as_str();
        // Only the owner's selection is listed: it is the set to configure, and the only one that may be engaged.
        let mut on = enabled_models(&view);
        if let Some(selected) = &self.selected {
            for (engine, models) in on.iter_mut() {
                models.retain(|m| selected.contains(&(engine.clone(), m.clone())));
            }
        }
        let (catalogue, none) = usable_models(&view["config"]["catalogue"], &on, only);
        Ok(json!({"engines":catalogue,
            "enginesWithoutUsableModels":none,
            "selectedModels":self.selected.as_deref().map(pairs_json),
            "note":"Only the models the owner selected for this configuration (all switched on under Settings, Orchestration, Models) are listed. Every one of them must end up automatic with at least one tier and preferred work that fits it; no other model may be engaged. The assistant cannot switch models on or off.",
            "availabilityProviders":view["config"]["modelAvailability"]["providers"],
            "coordinatorModels":view["config"]["surfaces"]["routing"]["coordinatorModels"]}))
    }
    fn read_plans(&self) -> std::result::Result<Value, Denied> {
        let view = self.view()?;
        let environment = config_read::environment(&self.config).ok();
        Ok(plans(&view, |id| {
            environment
                .as_ref()
                .and_then(|env| super::openkodo_usage::plan(env, id))
        }))
    }

    /// The routing value that would be saved: the proposal with the models outside the owner's
    /// selection normalized, after the coverage rule held. Without a selection, the proposal itself.
    fn routing_candidate(
        &self,
        view: &Value,
        value: &Value,
    ) -> std::result::Result<(Value, Vec<String>), Denied> {
        match &self.selected {
            Some(selected) => selection_rule(view, selected, value),
            None => Ok((value.clone(), Vec::new())),
        }
    }
    /// With an owner selection, an auxiliary job the proposal newly assigns must run on a model of the
    /// automatic provider pool the configuration ends with: the proposed routing, else the saved one.
    fn auxiliary_outside_pool(
        &self,
        current: &Value,
        proposal: &Map<String, Value>,
    ) -> Option<Denied> {
        self.selected.as_ref()?;
        let aux = proposal.get("auxiliary_models")?;
        let pool = automatic_pool(proposal.get("routing").unwrap_or(&current["routing"]));
        let mut outside = Vec::new();
        for (job, choice) in aux.as_object().into_iter().flatten() {
            if current["auxiliary_models"][job.as_str()] == *choice {
                continue;
            }
            if let (Some(e), Some(m)) = (choice["engine"].as_str(), choice["model"].as_str()) {
                if !pool.contains(&(e.to_owned(), m.to_owned())) {
                    outside.push(format!("{job}: {e}/{m}"));
                }
            }
        }
        if outside.is_empty() {
            return None;
        }
        outside.sort();
        Some(denied(
            "auxiliary_outside_automatic_pool",
            format!("Auxiliary jobs may only use a model of the automatic provider pool (listed under models.<engine>.auto with its engine in providers); these are outside it: {}. Choose an automatic model for each job.", outside.join("; ")),
        ))
    }
    /// One surface against the rules its save applies. `full` checks are the save's own
    /// preparation (nothing written); the others are the structural part of it.
    fn check(&self, view: &Value, surface: &str, value: &Value) -> Value {
        let outcome: std::result::Result<&str, Denied> = (|| {
            if !SURFACES.contains(&surface) {
                return Err(denied(
                    "unsupported_surface",
                    format!("'{surface}' cannot be changed here. Editable surfaces: {}. Accounts, credentials and MCP servers are never changed by this assistant.", SURFACES.join(", ")),
                ));
            }
            if !value.is_object() {
                return Err(denied(
                    "invalid_value",
                    "A surface value must be an object.",
                ));
            }
            if let Some(refusal) = off_models(view, surface, value) {
                return Err(refusal);
            }
            match surface {
                "routing" => {
                    let value = &self.routing_candidate(view, value)?.0;
                    let token = view["tokens"]["routing"].clone();
                    let params = json!({"surface":"routing","value":value,"tokens":{"routing":token}});
                    super::project_config_save::user_routing::PreparedUserRouting::prepare(
                        &self.config,
                        &params,
                    )
                    .map(|_| "full")
                    .map_err(from_refusal)
                }
                "mcp_policy" => self.check_mcp_policy(value),
                "connection_limits" => self.check_connection_limits(value),
                "model_availability" => Availability::from_value(value)
                    .map(|_| "structural")
                    .map_err(|_| {
                        denied(
                            "invalid_model_availability",
                            "Use a known provider or model, 24-hour start and end times that differ, and at least one setting per rule.",
                        )
                    }),
                "auxiliary_models" => workspace_protocol::validate("AuxiliaryModelOverrides", value)
                    .map(|_| "structural")
                    .map_err(|_| {
                        denied(
                            "invalid_auxiliary_models",
                            "Choose an exact engine, model and effort for a known auxiliary job.",
                        )
                    }),
                _ => Ok("structural"),
            }
        })();
        match outcome {
            Ok(level) => json!({"surface":surface,"valid":true,"checked":level}),
            Err((code, reason)) => {
                json!({"surface":surface,"valid":false,"code":code,"reason":reason})
            }
        }
    }
    #[cfg(test)]
    fn validate(&self, args: &Value) -> std::result::Result<Value, Denied> {
        let proposal = args["surfaces"]
            .as_object()
            .filter(|m| !m.is_empty())
            .ok_or_else(|| {
                denied(
                    "invalid_request",
                    "surfaces must name at least one surface.",
                )
            })?;
        let view = self.view()?;
        let results: Vec<Value> = proposal
            .iter()
            .map(|(s, v)| self.check(&view, s, v))
            .collect();
        let valid = results.iter().all(|r| r["valid"] == true);
        Ok(json!({"valid":valid,"surfaces":results}))
    }

    fn save_surface_at(
        &self,
        surface: &str,
        value: &Value,
        expected: &Value,
    ) -> std::result::Result<Value, Denied> {
        match surface {
            "mcp_policy" => return self.save_mcp_policy(value),
            "connection_limits" => return self.save_connection_limits_at(value, expected),
            _ => {}
        }
        let token = if expected.is_null() {
            self.view()?["tokens"][surface].clone()
        } else {
            expected.clone()
        };
        config_save::save(
            &self.config,
            &json!({"surface":surface,"value":value,"tokens":{surface:token}}),
        )
        .map_err(from_refusal)
    }
    fn save_preview_surface_at(
        &self,
        surface: &str,
        value: &Value,
        expected: &Value,
        restoring: bool,
    ) -> std::result::Result<Value, Denied> {
        if surface == "mcp_policy" {
            return config_action::profiles::assistant_mcp_save(
                &self.config,
                expected,
                value,
                restoring,
            )
            .map_err(from_refusal);
        }
        self.save_surface_at(surface, value, expected)
    }

    /// Profiles follow the applied settings: the active one is saved, or a new one is created.
    fn follow_in_profile(&self, summary: &str) -> Value {
        let call = |fields: Value| -> std::result::Result<Value, Denied> {
            let view = self.view()?;
            let mut params = json!({"action":"profile",
                "expected_revision":view["tokens"]["routing_profiles"],
                "expected_revisions":view["tokens"]["profile_sections"]});
            for (k, v) in fields.as_object().into_iter().flatten() {
                params[k] = v.clone();
            }
            config_action::action(
                &self.config,
                &params,
                std::time::Instant::now() + Duration::from_secs(30),
            )
            .map_err(from_refusal)
        };
        let view = match self.view() {
            Ok(v) => v,
            Err((code, reason)) => return json!({"kind":"none","failed":code,"reason":reason}),
        };
        if self.target["kind"] == "new_profile" {
            let name = self.target["name"].as_str().unwrap_or("").to_owned();
            return match call(json!({"verb":"create","name":name,
                "description":short_text::limited(summary, 200)}))
            {
                Ok(_) => json!({"kind":"created","name":name}),
                Err((code, reason)) => json!({"kind":"none","failed":code,"reason":reason}),
            };
        }
        match view["config"]["active"].as_str() {
            Some("infinity") => {
                json!({"kind":"none","failed":"protected_reference","reason":"Infinity is not written by Auto configuration."})
            }
            Some(name) => match call(json!({"verb":"save","name":name})) {
                Ok(_) => json!({"kind":"saved","name":name}),
                Err((code, reason)) => json!({"kind":"none","failed":code,"reason":reason}),
            },
            None => json!({"kind":"none"}),
        }
    }

    /// What the resulting configuration still lacks for the owner's selection: every selected
    /// model needs tiers, an effort setting inside its advertised efforts and preferred work,
    /// a coordinator must be selected, every auxiliary job needs a selected model, the
    /// default must be deliberate, and the first apply of a chat reconsiders every surface.
    fn incomplete(
        &self,
        view: &Value,
        current: &Value,
        proposal: &Map<String, Value>,
    ) -> Vec<String> {
        let Some(selected) = self.selected.as_ref().filter(|s| !s.is_empty()) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        let first = read_chat(&self.config.state_dir)
            .map(|c| c["revisions"].as_array().is_none_or(|r| r.is_empty()))
            .unwrap_or(true);
        if first {
            let mut required = vec![
                "routing",
                "auxiliary_models",
                "user_defaults",
                "model_availability",
            ];
            if current["mcp_policy"]["servers"]
                .as_object()
                .is_some_and(|m| !m.is_empty())
            {
                required.push("mcp_policy");
            }
            if current["connection_limits"]["maxConcurrentSessions"]
                .as_object()
                .is_some_and(|m| !m.is_empty())
            {
                required.push("connection_limits");
            }
            let absent: Vec<&str> = required
                .into_iter()
                .filter(|s| !proposal.contains_key(*s))
                .collect();
            if !absent.is_empty() {
                out.push(format!("surfaces: this first configuration must reconsider every surface; add {} (resubmit the current value where it is already right)", absent.join(", ")));
            }
        }
        let value = |surface: &str| proposal.get(surface).unwrap_or(&current[surface]);
        let routing = value("routing");
        let advertised = |engine: &str, id: &str| -> BTreeSet<String> {
            view["config"]["catalogue"][engine]["models"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|m| m["id"] == id)
                .flat_map(|m| m["efforts"].as_array().into_iter().flatten())
                .filter_map(|e| {
                    e.as_str()
                        .or_else(|| e["id"].as_str())
                        .or_else(|| e["value"].as_str())
                })
                .map(str::to_owned)
                .collect()
        };
        fn strings(v: &Value, out: &mut Vec<String>) {
            match v {
                Value::String(s) => out.push(s.clone()),
                Value::Array(a) => a.iter().for_each(|x| strings(x, out)),
                Value::Object(o) => o.values().for_each(|x| strings(x, out)),
                _ => {}
            }
        }
        for (engine, id) in selected {
            let policy = &routing["engines"][engine]["policy"][id.as_str()];
            let label = format!("{engine}/{id}");
            let tiers = &routing["engines"][engine]["tiers"][id.as_str()];
            if !(tiers.is_string() || tiers.as_array().is_some_and(|a| !a.is_empty())) {
                out.push(format!(
                    "{label}: at least one tier in models.{engine}.tiers.{id}"
                ));
            }
            if !policy["preferredFor"]
                .as_array()
                .is_some_and(|a| !a.is_empty())
            {
                out.push(format!("{label}: non-empty policy.{id}.preferredFor (the kinds of work it is preferred for)"));
            }
            let has_ladder = policy["effortLadder"]
                .as_array()
                .is_some_and(|a| !a.is_empty());
            let has_tier_efforts = policy["tierEfforts"]
                .as_object()
                .is_some_and(|o| !o.is_empty());
            if !(has_ladder || has_tier_efforts) {
                out.push(format!("{label}: policy.{id}.tierEfforts or policy.{id}.effortLadder (the efforts it runs at)"));
            } else {
                let known = advertised(engine, id);
                if !known.is_empty() {
                    let mut named = Vec::new();
                    strings(&policy["effortLadder"], &mut named);
                    strings(&policy["tierEfforts"], &mut named);
                    strings(&policy["maxEffort"], &mut named);
                    strings(&policy["effortFloor"], &mut named);
                    let mut off: Vec<String> = named
                        .into_iter()
                        .filter(|e| {
                            ["minimal", "low", "medium", "high", "xhigh", "max"]
                                .contains(&e.as_str())
                                && !known.contains(e)
                        })
                        .collect();
                    off.sort();
                    off.dedup();
                    if !off.is_empty() {
                        out.push(format!("{label}: efforts {} are not advertised by the model (it advertises {})", off.join(", "), known.into_iter().collect::<Vec<_>>().join(", ")));
                    }
                }
            }
        }
        let coordinates = routing["coordinatorModels"].as_array().is_some_and(|a| {
            a.iter().any(|c| {
                selected
                    .iter()
                    .any(|(e, m)| c["engine"] == e.as_str() && c["model"] == m.as_str())
            })
        });
        if !coordinates {
            out.push("routing.coordinatorModels: at least one selected model, with the efforts it coordinates at".into());
        }
        let aux = value("auxiliary_models");
        let aux_missing: Vec<&str> = AUX_JOBS
            .into_iter()
            .filter(|job| {
                !selected.iter().any(|(e, m)| {
                    aux[*job]["engine"] == e.as_str() && aux[*job]["model"] == m.as_str()
                })
            })
            .collect();
        if !aux_missing.is_empty() {
            out.push(format!(
                "auxiliary_models: a selected model (engine, model, effort) for each of {}",
                aux_missing.join(", ")
            ));
        }
        let defaults = value("user_defaults");
        let default_ok = defaults["autoCoordinator"].is_object()
            || selected.iter().any(|(e, m)| {
                defaults["coordinator"]["engine"] == e.as_str()
                    && defaults["coordinator"]["model"] == m.as_str()
            });
        if !default_ok {
            out.push("user_defaults: the default coordinator, either Auto (autoCoordinator with a strategy) or a selected model with its effort".into());
        }
        out
    }

    /// What this apply configured, per surface and per selected model, for the reply summary.
    fn configured(&self, after: &Value, ordered: &[&str]) -> Value {
        let routing = &after["routing"];
        let models: Vec<Value> = self
            .selected
            .iter()
            .flatten()
            .map(|(engine, id)| {
                let p = &routing["engines"][engine]["policy"][id.as_str()];
                json!({"model":format!("{engine}/{id}"),
                    "tiers":routing["engines"][engine]["tiers"][id.as_str()],
                    "tierEfforts":p["tierEfforts"],"effortLadder":p["effortLadder"],
                    "maxEffort":p["maxEffort"],"preferredFor":p["preferredFor"],
                    "preferredWhen":p["preferredWhen"],
                    "coordinator":routing["coordinatorModels"].as_array().into_iter().flatten()
                        .filter(|c| c["engine"] == engine.as_str() && c["model"] == id.as_str())
                        .collect::<Vec<_>>()})
            })
            .collect();
        json!({"surfacesChanged":ordered,"models":models,
            "auxiliaryModels":after["auxiliary_models"],"defaults":after["user_defaults"],
            "modelAvailability":after["model_availability"],
            "mcpPolicy":after["mcp_policy"],"connectionLimits":after["connection_limits"]})
    }

    fn apply(&self, args: &Value) -> std::result::Result<Value, Denied> {
        let proposal = args["surfaces"]
            .as_object()
            .filter(|m| !m.is_empty())
            .ok_or_else(|| {
                denied(
                    "invalid_request",
                    "surfaces must name at least one surface.",
                )
            })?;
        let summary = args["summary"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty() && s.chars().count() <= 300)
            .ok_or_else(|| {
                denied(
                    "invalid_request",
                    "summary must be one sentence of at most 300 characters.",
                )
            })?;
        let based_on = args["based_on"].as_object().ok_or_else(|| {
            denied(
                "invalid_request",
                "based_on must be the revisions object read_settings returned.",
            )
        })?;
        if self.target["kind"] == "new_profile" && !self.target["name"].is_string() {
            return Err(denied(
                "invalid_target",
                "The chat's new profile has no name.",
            ));
        }
        let view = self.view()?;
        let checked = &args["checked_tokens"];
        let bound = !checked.is_null();
        if bound && view["tokens"] != *checked {
            return Err(denied(
                "settings_changed_since_read",
                "Settings changed after preview; nothing was applied.",
            ));
        }
        let mut current = self.surface_values(&view);
        if bound {
            let mcp = config_action::profiles::assistant_mcp(&self.config, &checked["mcp_servers"])
                .map_err(from_refusal)?;
            current["mcp_policy"] = mcp.current();
            mcp.project(&proposal["mcp_policy"]).map_err(from_refusal)?;
        }
        // Everything is validated before the first write.
        let checks: Vec<Value> = proposal
            .iter()
            .filter(|(s, _)| !bound || *s != "mcp_policy")
            .map(|(s, v)| self.check(&view, s, v))
            .collect();
        if let Some(bad) = checks.iter().find(|c| c["valid"] != true) {
            return Err(denied(
                bad["code"].as_str().unwrap_or("invalid_value"),
                format!(
                    "{}: {}",
                    bad["surface"].as_str().unwrap_or("?"),
                    bad["reason"].as_str().unwrap_or("refused")
                ),
            ));
        }
        if let Some(refusal) = self.auxiliary_outside_pool(&current, proposal) {
            return Err(refusal);
        }
        let mut proposal = proposal.clone();
        let mut normalized = Vec::new();
        if let Some(routing) = proposal.get("routing").cloned() {
            let (value, cleared) = self.routing_candidate(&view, &routing)?;
            proposal.insert("routing".into(), value);
            normalized = cleared;
        }
        let mut revisions = self.revisions(&view);
        if bound {
            revisions["mcp_policy"] = checked["mcp_servers"].clone();
        }
        let stale: Vec<&str> = proposal
            .keys()
            .map(String::as_str)
            .filter(|s| based_on.get(*s) != Some(&revisions[*s]))
            .collect();
        if !stale.is_empty() {
            return Err(denied(
                "settings_changed_since_read",
                format!("{} changed since the read (or based_on does not carry its revision). Read the settings again and propose the change on top of them. Nothing was changed.", stale.join(", ")),
            ));
        }
        // Partial policies and limits are laid over the current ones, so the diff and the
        // stored previous value are whole surfaces.
        if !bound {
            if let Some(p) = proposal.get("mcp_policy").cloned() {
                proposal.insert(
                    "mcp_policy".into(),
                    merge_mcp_policy(&current["mcp_policy"], &p),
                );
            }
        }
        if let Some(p) = proposal.get("connection_limits").cloned() {
            proposal.insert(
                "connection_limits".into(),
                merge_limits(&current["connection_limits"], &p),
            );
        }
        let missing = self.incomplete(&view, &current, &proposal);
        if !missing.is_empty() {
            return Err(denied(
                "configuration_incomplete",
                format!("The configuration is not complete, so nothing was changed. Add what is missing in the same proposal and apply again:\n- {}", missing.join("\n- ")),
            ));
        }
        let ordered: Vec<&str> = SURFACES
            .iter()
            .copied()
            .filter(|s| proposal.contains_key(*s) && proposal[*s] != current[*s])
            .collect();
        if ordered.is_empty() {
            return Ok(
                json!({"changed":false,"message":"The proposed configuration equals the current one. Nothing was changed."}),
            );
        }
        let save = |surface, value: &Value, expected: &Value, restoring| {
            if bound {
                self.save_preview_surface_at(surface, value, expected, restoring)
            } else {
                self.save_surface_at(surface, value, expected)
            }
        };
        let mut written: Vec<(&str, Value)> = Vec::new();
        for &surface in &ordered {
            let expected = if !bound {
                Value::Null
            } else if surface == "mcp_policy" {
                checked["mcp_servers"].clone()
            } else {
                self.token_of(&view, surface)
            };
            let result = save(surface, &proposal[surface], &expected, false);
            match result {
                Err((code, reason)) => {
                    // Restore what this apply already wrote; the owner's settings end as they began.
                    let mut restored = Vec::new();
                    let mut stuck = Vec::new();
                    for (done, revision) in written.iter().rev() {
                        match save(done, &current[*done], revision, true) {
                            Ok(_) => restored.push(*done),
                            Err(_) => stuck.push(*done),
                        }
                    }
                    let mut message = format!("{surface}: {reason}. ");
                    message.push_str(&if stuck.is_empty() {
                        "Nothing was changed.".to_owned()
                    } else {
                        format!("Restoring {} failed; check the settings.", stuck.join(", "))
                    });
                    let _ = restored;
                    return Err(denied(&code, message));
                }
                Ok(reply) => {
                    let revision = reply
                        .get("written_revision")
                        .unwrap_or(&reply["revision"])
                        .clone();
                    written.push((surface, revision));
                }
            }
        }
        let after_view = self.view()?;
        let after = self.surface_values(&after_view);
        let mut rows = Vec::new();
        let (mut previous, mut applied) = (Map::new(), Map::new());
        let mut concurrent = false;
        let mut mcp_count = None;
        for (surface, revision) in &written {
            if bound && *surface == "mcp_policy" {
                mcp_count = Some(
                    config_action::profiles::assistant_mcp_delta(
                        Some(&current[*surface]),
                        &proposal[*surface],
                    )["count"]
                        .clone(),
                );
            } else {
                rows.extend(diff(surface, &current[*surface], &after[*surface]));
            }
            previous.insert((*surface).into(), current[*surface].clone());
            let observed = self.token_of(&after_view, surface);
            if !revision.is_null() && observed != *revision {
                concurrent = true;
            }
            applied.insert(
                (*surface).into(),
                if revision.is_null() {
                    observed
                } else {
                    revision.clone()
                },
            );
        }
        let truncated = rows.len() > MAX_DIFF;
        let mut diff_rows = Map::new();
        for surface in &ordered {
            let n = rows
                .iter()
                .filter(|r| r["path"].as_str().is_some_and(|p| p.starts_with(*surface)))
                .count();
            diff_rows.insert((*surface).into(), json!(n));
        }
        if let Some(count) = mcp_count {
            diff_rows.insert("mcp_policy".into(), count);
        }
        rows.truncate(MAX_DIFF);
        let profile = if concurrent
            || view["tokens"]["routing_profiles"] != after_view["tokens"]["routing_profiles"]
        {
            json!({"kind":"none","failed":"settings_changed_after_apply",
                "reason":"Settings or the active profile changed concurrently. No saved profile was updated."})
        } else {
            self.follow_in_profile(summary)
        };
        let id = new_id("sr");
        let record = json!({"id":id,"entry":self.entry,"at":now_ms(),"summary":summary,
            "surfaces":ordered,"diff":rows,"truncated":truncated,"profile":profile,
            "undone":false,"previous":previous,"applied":applied,"boundPreview":bound});
        change(&self.config.state_dir, |chat| {
            chat["revisions"]
                .as_array_mut()
                .unwrap()
                .push(record.clone())
        })
        .map_err(from_refusal)?;
        let mut configured = self.configured(&after, &ordered);
        if bound {
            configured["mcpPolicy"] = Value::Null;
        }
        Ok(json!({"changed":true,"revision":id,"surfaces":ordered,
            "diffRows":diff_rows,"diff":rows.iter().take(MAX_REPLY_DIFF).collect::<Vec<_>>(),
            "truncated":truncated || rows.len() > MAX_REPLY_DIFF,"profile":profile,
            "normalized":normalized,"configured":configured}))
    }

    fn call(&self, name: &str, args: &Value) -> std::result::Result<Value, Denied> {
        if !args.is_null() && !args.is_object() {
            return Err(denied("invalid_request", "Arguments must be an object."));
        }
        match name {
            "read_settings" => self.read_settings(),
            "read_models" => self.read_models(args),
            "read_plans" => self.read_plans(),
            "propose_configuration" => {
                let goal = args["goal"]
                    .as_str()
                    .and_then(goal)
                    .ok_or_else(|| denied("invalid_goal", "Choose a supported base preset."))?;
                let work = &args["work"];
                if args
                    .as_object()
                    .is_none_or(|o| o.keys().any(|k| k != "goal" && k != "work"))
                    || (!work.is_null()
                        && work.as_object().is_none_or(|o| {
                            o.len() > 14
                                || o.iter().any(|(kind, v)| {
                                    !preset::WORK.contains(&kind.as_str())
                                        || v.as_object().is_none_or(|r| {
                                            r.len() != 2
                                                || !v["engine"].is_string()
                                                || !v["model"].is_string()
                                        })
                                })
                        }))
                {
                    return Err(denied(
                        "invalid_work_override",
                        "Name a supported work kind and an exact {engine, model}.",
                    ));
                }
                let chat = read_chat(&self.config.state_dir).map_err(from_refusal)?;
                let models = self.selected.as_deref().unwrap_or(&[]);
                preview::stage(
                    &self.config,
                    json!({"goal":goal.id,"models":pairs_json(models),
                    "automationModels":chat["automationModels"],"target":self.target,"work":work}),
                    Some(&self.entry),
                )
                .map_err(from_refusal)
            }
            "apply_configuration" => Err(denied(
                "owner_confirmation_required",
                "Only the owner can confirm a validated preview.",
            )),
            _ => Err(denied("unknown_tool", "This channel has no such tool.")),
        }
    }
}

/// The JSON-RPC face of [`Toolbox`] the verified broker serves.
pub(super) struct Channel_(pub(super) Toolbox);
impl Handler for Channel_ {
    fn handle<'a>(&'a self, request: Value) -> FutureResult<'a, Option<Value>> {
        Box::pin(async move {
            let Some(id) = request.get("id").cloned() else {
                return Ok(None);
            };
            let ok = |result: Value| Some(json!({"jsonrpc":"2.0","id":id,"result":result}));
            Ok(match request["method"].as_str().unwrap_or("") {
                "initialize" => ok(json!({
                    "protocolVersion": request["params"]["protocolVersion"].as_str().unwrap_or("2025-06-18"),
                    "capabilities": {"tools": {"listChanged": false}},
                    "serverInfo": {"name": "cortex-settings-assistant", "version": env!("CARGO_PKG_VERSION")},
                })),
                "ping" => ok(json!({})),
                "tools/list" => ok(json!({"tools": tools()})),
                "tools/call" => {
                    let name = request["params"]["name"].as_str().unwrap_or("").to_owned();
                    let args = request["params"]["arguments"].clone();
                    let toolbox = self.0.clone();
                    let outcome = tokio::task::spawn_blocking(move || toolbox.call(&name, &args))
                        .await
                        .unwrap_or_else(|_| {
                            Err(denied("tool_failed", "The tool stopped unexpectedly."))
                        });
                    let (text, error) = match outcome {
                        Ok(value) => (reply_text(&scrub(&value)), false),
                        Err((code, reason)) => (
                            reply_text(&json!({"ok":false,"code":code,"reason":reason})),
                            true,
                        ),
                    };
                    ok(json!({"content":[{"type":"text","text":text}],"isError":error}))
                }
                _ => Some(
                    json!({"jsonrpc":"2.0","id":id,"error":{"code":-32601,"message":"method not found"}}),
                ),
            })
        })
    }
    fn expected_tools(&self) -> FutureResult<'_, Vec<String>> {
        Box::pin(async {
            Ok(tools()
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|t| t["name"].as_str().map(str::to_owned))
                .collect())
        })
    }
}
fn reply_text(value: &Value) -> String {
    let text = value.to_string();
    if text.len() <= MAX_TOOL_REPLY {
        return text;
    }
    let mut end = MAX_TOOL_REPLY;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    json!({"truncated":true,"text":&text[..end]}).to_string()
}

// ----------------------------------------------------------------- route

/// A chosen route and the one reply it allows.
pub(super) struct Chosen {
    pub route: Value,
    /// Instructions, prompt, the tool channel and the budget in; the reply or the reason there is none out.
    #[allow(clippy::type_complexity)]
    pub run: Box<
        dyn FnOnce(
                &str,
                &str,
                Arc<dyn Handler>,
                Duration,
            ) -> std::result::Result<String, &'static str>
            + Send,
    >,
}
fn private_folder(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)
}
fn choose(
    config: &crate::Config,
    goal: &'static Goal,
    explicit: Option<&Pair>,
) -> std::result::Result<Chosen, &'static str> {
    #[cfg(test)]
    if explicit.is_none() {
        #[cfg(test)]
        if let Some(chosen) = tests::injected(&config.state_dir, goal.strategy) {
            return chosen;
        }
    }
    let environment = config_read::environment(config).map_err(|_| "no_settings")?;
    let resolver = RouteResolver::load_machine_passive(environment).map_err(|_| "no_routing")?;
    let selected = if let Some((engine, model)) = explicit {
        resolver
            .manual_assistant_route(engine, model)
            .map_err(|error| error.code())?
    } else {
        resolver
            .assistant_route(goal.strategy, goal.complexity)
            .map_err(|_| "no_route")?
            .ok_or("no_route")?
    };
    #[cfg(test)]
    if let Some(chosen) = tests::injected_explicit(&config.state_dir, goal.strategy, &selected) {
        return chosen;
    }
    // Machine-level private folders: the session's working folder and the broker's socket.
    let home = folder(&config.state_dir).join("home");
    let broker_parent = folder(&config.state_dir).join("run");
    private_folder(&home).map_err(|_| "no_private_directory")?;
    private_folder(&broker_parent).map_err(|_| "no_private_directory")?;
    let launch = selected
        .session_launch(&home)
        .map_err(|_| "engine_unavailable")?;
    let relay = std::env::current_exe().map_err(|_| "relay_unavailable")?;
    let (model, parameters) = (selected.model().to_owned(), selected.parameters.clone());
    Ok(Chosen {
        route: json!({"engine":selected.engine(),"model":model,
            "effort":parameters.get("thought_level"),"strategy":goal.id,"selection":if explicit.is_some() {"explicit"} else {"auto"}}),
        run: Box::new(move |system, prompt, handler, budget| {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|_| "engine_unavailable")?;
            runtime.block_on(assistant::run(
                launch,
                &model,
                &parameters,
                system,
                prompt,
                budget,
                Channel {
                    handler,
                    relay,
                    broker_parent,
                    cheat_sheet: cheat_sheet(),
                },
            ))
        }),
    })
}

// ---------------------------------------------------------------- prompt

fn system(goal: &Goal) -> String {
    format!("You are the Cortex machine settings assistant. The current starting goal is {}. {} \
        Use read_settings, read_models and read_plans for evidence. Translate the owner's request into a preset \
        and optional work-kind primary assignments using propose_configuration. You cannot apply, enable models, \
        opt in a provider, change a target profile or widen permissions. The runtime generates and validates the \
        proposal; only the owner can confirm. If the request cannot be expressed with this proposal, explain which \
        part is unsupported. Do not claim that anything changed. Reply in the owner's language.",goal.label,goal.brief)
}
fn prompt(earlier: &[Value], message: &str, selected: &[Pair]) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "<selected_models>\n{}\n</selected_models>\n\n",
        pairs_json(selected)
    ));
    let past: Vec<String> = earlier
        .iter()
        .filter(|e| e["state"] == "done")
        .rev()
        .take(MAX_EARLIER)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .map(|e| {
            format!(
                "Owner: {}\nYou: {}\n",
                short_text::limited(e["question"].as_str().unwrap_or(""), MAX_EARLIER_TEXT),
                short_text::limited(e["answer"].as_str().unwrap_or(""), MAX_EARLIER_TEXT)
            )
        })
        .collect();
    if !past.is_empty() {
        out.push_str(&format!(
            "<earlier_messages>\n{}</earlier_messages>\n\n",
            past.join("\n")
        ));
    }
    out.push_str(&format!("<owner_message>\n{message}\n</owner_message>\n"));
    out
}

// ------------------------------------------------------------------- job

fn finish(state: &Path, id: &str, outcome: std::result::Result<String, &'static str>) {
    #[cfg(test)]
    tests::stage("before_publish", state);
    // Writing the end entry and ending the run are one step under the chat lock: until
    // it is released the run still blocks clear, send, preview and confirm, and
    // anyone who then gets the lock sees the finished entry and a finished run. The
    // row is removed afterwards by the run's own thread, by id, so it can never
    // clear a newer run's slot.
    let lock = settings::Lock::wait(state, CHAT_LOCK);
    let _ = lock.as_ref().map(|lock| {
        change_locked(state, lock, |chat| {
            if let Some(entry) = chat["entries"]
                .as_array_mut()
                .into_iter()
                .flatten()
                .find(|e| e["id"] == id)
            {
                entry["finishedAt"] = json!(now_ms());
                match &outcome {
                    Ok(answer) => {
                        entry["state"] = json!("done");
                        entry["answer"] = json!(short_text::limited(
                            &short_text::visible(answer),
                            MAX_ANSWER
                        ));
                    }
                    Err(reason) => {
                        entry["state"] = json!("failed");
                        entry["reason"] = json!(reason);
                    }
                }
            }
        })
    });
    #[cfg(test)]
    tests::stage("written", state);
    // Even when the end entry could not be written, the run is over.
    if let Some(run) = running().get(id) {
        run.published
            .store(true, std::sync::atomic::Ordering::Release);
    }
    drop(lock);
    #[cfg(test)]
    tests::stage("published", state);
}
fn job(
    config: crate::Config,
    id: String,
    goal: &'static Goal,
    message: String,
    selected: Vec<Pair>,
    chosen: Chosen,
) {
    let state = config.state_dir.clone();
    let started = std::time::Instant::now();
    let chat = read_chat(&state).unwrap_or_else(|_| empty_chat());
    let earlier: Vec<Value> = chat["entries"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .filter(|e| e["id"] != id.as_str())
        .collect();
    let toolbox = Toolbox {
        config: config.clone(),
        entry: id.clone(),
        target: chat["target"].clone(),
        goal: goal.id,
        selected: Some(selected.clone()),
    };
    let outcome = (chosen.run)(
        &system(goal),
        &prompt(&earlier, &message, &selected),
        Arc::new(Channel_(toolbox)),
        RUN_BUDGET,
    );
    let mut fields = chosen.route.clone();
    fields["ms"] = json!(started.elapsed().as_millis() as u64);
    match &outcome {
        Ok(_) => short_text::log(&state, "settings_assistant_answered", fields),
        Err(reason) => {
            fields["outcome"] = json!(reason);
            short_text::log(&state, "settings_assistant_failed", fields)
        }
    }
    finish(&state, &id, outcome);
}

fn begin(
    config: &crate::Config,
    goal: &'static Goal,
    message: &str,
    selected: Vec<Pair>,
    options: &Value,
    explicit: Option<&Pair>,
) -> Result<Value> {
    let state = &config.state_dir;
    let chosen = choose(config, goal, explicit).map_err(|reason| {
        if explicit.is_some() {
            return refuse("assistant_explicit_model_unavailable",
                "The selected assistant model cannot run. Check that it is enabled on one available connection or choose Auto.")
                .with(json!({"reason":reason}));
        }
        short_text::log(
            state,
            "settings_assistant_refused",
            json!({"outcome":reason}),
        );
        refuse(
            "assistant_no_route",
            "No model can run the assistant. Connect an engine account first.",
        )
        .with(json!({"reason":reason}))
    })?;
    let id = new_id("sa");
    let entry = json!({"id":id,"question":message,"at":now_ms(),"state":"running",
        "strategy":goal.id,"route":chosen.route,"models":pairs_json(&selected)});
    {
        // Admission is decided and the run recorded under the chat lock, the same
        // hold that a finishing reply takes to write its end entry and end its run.
        let lock = settings::Lock::new(state, CHAT_LOCK)?;
        {
            let mut live = running();
            if blocked(&live, state) {
                return Err(busy_refusal(
                    "The assistant is still answering. Wait for its reply.",
                ));
            }
            live.insert(
                id.clone(),
                Run {
                    state: state.to_owned(),
                    published: std::sync::atomic::AtomicBool::new(false),
                },
            );
        }
        if let Err(error) = change_locked(state, &lock, |chat| {
            chat["strategy"] = json!(goal.id);
            chat["models"] = pairs_json(&selected);
            chat["target"] = options["target"].clone();
            chat["automationModels"] = options["automationModels"].clone();
            chat["pendingPreview"] = Value::Null;
            chat["entries"].as_array_mut().unwrap().push(entry.clone());
        }) {
            running().remove(&id);
            return Err(error);
        }
    }
    let (job_config, job_id, job_message) = (config.clone(), id.clone(), message.to_owned());
    let job_selected = selected;
    let spawned = std::thread::Builder::new()
        .name("settings-assistant".into())
        .spawn(move || {
            struct Slot(String);
            impl Drop for Slot {
                fn drop(&mut self) {
                    running().remove(&self.0);
                }
            }
            let _slot = Slot(job_id.clone());
            let state = job_config.state_dir.clone();
            let done = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                job(
                    job_config,
                    job_id.clone(),
                    goal,
                    job_message,
                    job_selected,
                    chosen,
                )
            }));
            if done.is_err() {
                finish(&state, &job_id, Err("failed"));
            }
        });
    if spawned.is_err() {
        running().remove(&id);
        finish(state, &id, Err("failed"));
        return Err(refuse(
            "machine_busy",
            "The assistant could not be started.",
        ));
    }
    Ok(json!({"entryId":id,"entry":entry}))
}

// ------------------------------------------------------------------ undo

fn undo(config: &crate::Config, revision: &str) -> Result<Value> {
    let state = &config.state_dir;
    let chat = read_chat(state)?;
    let record = chat["revisions"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|r| r["id"] == revision)
        .cloned()
        .ok_or_else(|| refuse("unknown_revision", "This change is no longer kept."))?;
    if record["undone"] == true {
        return Err(refuse("already_undone", "This change was already undone."));
    }
    if busy(state) {
        return Err(refuse(
            "assistant_busy",
            "Wait for the assistant's reply, then undo.",
        ));
    }
    if matches!(
        record["profile"]["kind"].as_str(),
        Some("replaced" | "created_inactive")
    ) {
        let profile = super::config_action::profiles::assistant_restore(
            config,
            &record["profile"],
            &record["previous"]["profile"],
            &record["applied"]["profile"],
        )?;
        mark_undone(state, revision)?;
        return Ok(json!({"revision":revision,"restored":[],"profile":profile}));
    }
    let toolbox = Toolbox {
        config: config.clone(),
        entry: record["entry"].as_str().unwrap_or("").to_owned(),
        target: json!({"kind":"active"}),
        goal: "",
        selected: None,
    };
    let view = toolbox
        .view()
        .map_err(|(c, m)| refuse("undo_unavailable", format!("{c}: {m}")))?;
    let surfaces: Vec<&str> = SURFACES
        .iter()
        .copied()
        .filter(|s| record["previous"].get(*s).is_some())
        .collect();
    // Never overwrite a change made since: each surface must still be what the apply wrote.
    let moved: Vec<&str> = surfaces
        .iter()
        .copied()
        .filter(|s| toolbox.token_of(&view, s) != record["applied"][*s])
        .collect();
    if !moved.is_empty() {
        return Err(refuse(
            "settings_changed_since",
            format!("{} changed after this change, so it cannot be undone without overwriting that. Nothing was changed.", moved.join(", ")),
        ));
    }
    let mut before_values = toolbox.surface_values(&view);
    let bound = record["boundPreview"] == true;
    if bound && surfaces.contains(&"mcp_policy") {
        before_values["mcp_policy"] =
            config_action::profiles::assistant_mcp(config, &record["applied"]["mcp_policy"])?
                .current();
    }
    let save = |surface, value: &Value, expected: &Value| {
        if bound {
            toolbox.save_preview_surface_at(surface, value, expected, true)
        } else {
            toolbox.save_surface_at(surface, value, expected)
        }
    };
    let mut restored: Vec<(&str, Value)> = Vec::new();
    for &surface in surfaces.iter().rev() {
        match save(
            surface,
            &record["previous"][surface],
            &record["applied"][surface],
        ) {
            Ok(reply) => restored.push((
                surface,
                reply
                    .get("written_revision")
                    .unwrap_or(&reply["revision"])
                    .clone(),
            )),
            Err((code, reason)) => {
                let mut stuck = Vec::new();
                for (done, revision) in restored.iter().rev() {
                    if save(done, &before_values[*done], revision).is_err() {
                        stuck.push(*done);
                    }
                }
                let recovery = if stuck.is_empty() {
                    "Nothing was changed.".into()
                } else {
                    format!("Restoring {} failed; check the settings.", stuck.join(", "))
                };
                return Err(refuse(
                    "undo_refused",
                    format!("{surface}: {reason} ({code}). {recovery}"),
                ));
            }
        }
    }
    // The profile the apply saved into follows back; one it created is removed.
    let profile = match record["profile"]["kind"].as_str() {
        Some("saved") if view["config"]["active"] == record["profile"]["name"] => {
            toolbox.follow_in_profile("Auto configuration undone")
        }
        Some("saved") => {
            json!({"kind":"kept","reason":"The original profile is no longer active; only machine settings were restored."})
        }
        Some("created") => {
            let name = record["profile"]["name"].as_str().unwrap_or("");
            let call = |verb: &str| {
                let v = toolbox.view().ok()?;
                config_action::action(
                    config,
                    &json!({"action":"profile","verb":verb,"name":name,
                        "expected_revision":v["tokens"]["routing_profiles"]}),
                    std::time::Instant::now() + Duration::from_secs(30),
                )
                .ok()
            };
            match call("delete") {
                Some(_) => json!({"kind":"removed","name":name}),
                None => json!({"kind":"kept","name":name,
                    "reason":"The profile this change created is the active one or could not be removed; delete it in Profiles."}),
            }
        }
        _ => json!({"kind":"none"}),
    };
    mark_undone(state, revision)?;
    Ok(json!({"revision":revision,"restored":surfaces,"profile":profile}))
}

fn mark_undone(state: &Path, revision: &str) -> Result<()> {
    change(state, |chat| {
        if let Some(r) = chat["revisions"]
            .as_array_mut()
            .into_iter()
            .flatten()
            .find(|r| r["id"] == revision)
        {
            r["undone"] = json!(true);
            r["undoneAt"] = json!(now_ms());
        }
    })
}

// ---------------------------------------------------------------- actions

/// Whether `op` is this module's machine operation.
pub(super) const OP: &str = "settings.assistant";

fn target_param(p: &Value) -> Result<Option<Value>> {
    let t = &p["target"];
    if t.is_null() {
        return Ok(None);
    }
    match t["kind"].as_str() {
        Some("active") => Ok(Some(json!({"kind":"active"}))),
        Some(kind @ ("new_profile" | "saved_profile")) => {
            let name = t["name"].as_str().unwrap_or("");
            let valid = (1..=48).contains(&name.len())
                && name
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
                && !name.starts_with('-');
            if !valid {
                return Err(refuse(
                    "invalid_target",
                    "A new profile's name uses lowercase letters, digits and dashes.",
                ));
            }
            if name == "infinity" {
                return Err(refuse(
                    "protected_reference",
                    "Auto configuration does not replace infinity.",
                ));
            }
            if t.get("replace").is_some_and(|v| !v.is_boolean()) {
                return Err(refuse(
                    "invalid_target",
                    "Profile replacement must be explicitly selected.",
                ));
            }
            Ok(Some(
                json!({"kind":kind,"name":name,"replace":kind == "saved_profile" && t["replace"] == true}),
            ))
        }
        _ => Err(refuse(
            "invalid_target",
            "Apply to the active settings, or save as a new profile.",
        )),
    }
}

fn assistant_model(p: &Value) -> Result<Option<Pair>> {
    let choice = &p["assistantModel"];
    if choice.is_null() {
        return Ok(None);
    }
    let engine = choice["engine"].as_str().unwrap_or("");
    let id = choice["id"].as_str().unwrap_or("");
    if !matches!(engine, "claude-agent-acp" | "codex-acp")
        || id.is_empty()
        || id.len() > 256
        || !choice.as_object().is_some_and(|o| o.len() == 2)
    {
        return Err(refuse(
            "invalid_assistant_model",
            "Choose an exact Claude or Codex assistant model, or Auto.",
        ));
    }
    Ok(Some((engine.into(), id.into())))
}

/// Reads, deterministic previews, custom messages, owner confirmation and undo.

pub(super) fn run(config: &crate::Config, p: &Value) -> Result<Value> {
    object_params(p)?;
    let state = &config.state_dir;
    match p["action"].as_str().unwrap_or("") {
        "history" => Ok(json!({"chat":chat_view(&read_chat(state)?)})),
        "model_choices" => {
            let resolver =
                RouteResolver::load_machine_passive(config_read::environment(config)?)
                    .map_err(|e| refuse(e.code(), "Assistant model choices are unavailable."))?;
            Ok(json!({"auto":true,"models":resolver.manual_assistant_models()}))
        }
        "confirm" => {
            let applied = preview::confirm(config, string(p, "previewId")?)?;
            Ok(json!({"applied":applied,"chat":chat_view(&read_chat(state)?)}))
        }
        "poll" => {
            let id = string(p, "entryId")?;
            let chat = read_chat(state)?;
            let entry = chat["entries"]
                .as_array()
                .into_iter()
                .flatten()
                .find(|e| e["id"] == id)
                .cloned()
                .ok_or_else(|| refuse("unknown_entry", "This message is no longer kept."))?;
            Ok(json!({"entry":entry,"chat":chat_view(&chat)}))
        }
        "clear" => {
            if busy(state) {
                return Err(busy_refusal("Wait for the assistant's reply, then clear."));
            }
            change_idle(
                state,
                "Wait for the assistant's reply, then clear.",
                |chat| *chat = empty_chat(),
            )?;
            Ok(json!({"cleared":true}))
        }
        "undo" => undo(config, string(p, "revisionId")?).map(|r| {
            let chat = read_chat(state)
                .map(|c| chat_view(&c))
                .unwrap_or(Value::Null);
            json!({"undo":r,"chat":chat})
        }),
        "compare" => preview::compare(config, p),
        action @ ("start" | "send") => {
            if busy(state) {
                return Err(refuse(
                    "assistant_busy",
                    "Wait for the assistant to finish.",
                ));
            }
            let chat = read_chat(state)?;
            let view = config_read::read_passive(config)?;
            if action == "start" && view["config"]["files"]["invalidRouting"] == true {
                return Err(refuse("invalid_current_routing","Repair or migrate the current routing in Settings before generating a profile."));
            }
            let selected = effective_selection(&view, &chat, p)?;
            let options = preview::options(p, &chat, &view, &selected)?;
            let (goal, message) = if action == "start" {
                let goal = goal(string(p, "goal")?).ok_or_else(|| {
                    refuse("invalid_goal", "Choose one of the three offered goals.")
                })?;
                let draft = preview::stage(
                    config,
                    json!({"goal":goal.id,"models":pairs_json(&selected),
                    "target":options["target"],"automationModels":options["automationModels"]}),
                    None,
                )?;
                return Ok(json!({"preview":draft,"chat":chat_view(&read_chat(state)?)}));
            } else {
                let message = string(p, "message")?.trim();
                if message.is_empty() || message.chars().count() > MAX_MESSAGE {
                    return Err(refuse(
                        "invalid_message",
                        format!("Write a message of at most {MAX_MESSAGE} characters."),
                    ));
                }
                let remembered = chat["strategy"]
                    .as_str()
                    .and_then(goal)
                    .unwrap_or(&GOALS[1]);
                (remembered, short_text::visible(message))
            };
            let explicit = assistant_model(p)?;
            let mut reply = begin(
                config,
                goal,
                &message,
                selected,
                &options,
                explicit.as_ref(),
            )?;
            reply["chat"] = chat_view(&read_chat(state)?);
            Ok(reply)
        }
        _ => Err(refuse(
            "unsupported_action",
            "This machine does not support that yet.",
        )),
    }
}

#[cfg(test)]
#[path = "settings_assistant_tests.rs"]
mod tests;

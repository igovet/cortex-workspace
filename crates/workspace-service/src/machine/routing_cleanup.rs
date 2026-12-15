//! Machine-wide stale-model normalization. Only explicit enable changes (a
//! recorded editor toggle, or a machine `enabled` list edited since the applied
//! profile was synchronized) and complete, registry-bound inventory can
//! establish deletion.
use super::{native::*, project_config as reader, project_config_save as write};

#[cfg(test)]
#[path = "routing_cleanup_tests.rs"]
mod tests;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

const ENGINES: [&str; 3] = ["claude-agent-acp", "codex-acp", "opencode"];
const ROUTING: &str = "routing.json";
const DEFAULTS: &str = "defaults.json";
const PROFILES: &str = "routing-profiles.json";
const AUXILIARY: &str = "auxiliary-models.json";
const AVAILABILITY: &str = "model-availability.json";
const STATE: &str = "model-cleanup.json";
const JOURNAL: &str = ".model-cleanup-pending.json";
const TARGETS: [&str; 6] = [ROUTING, DEFAULTS, PROFILES, AUXILIARY, AVAILABILITY, STATE];
type Models = BTreeMap<String, BTreeSet<String>>;
/// Model id to the connections that offered it in the observation.
pub(in crate::machine) type Seen = BTreeMap<String, BTreeSet<String>>;
/// Engine to the per-connection offers of one complete observation.
pub(in crate::machine) type Exposure = BTreeMap<String, Seen>;

#[derive(Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct State {
    disabled: Models,
    inventory: Models,
    /// Which connection offered each inventory model; recorded with `inventory`
    /// for the same registry revision. Absent for an engine without it.
    #[serde(default)]
    exposure: Exposure,
    registry_revision: String,
    notice: Value,
    #[serde(default)]
    previous_notices: Vec<Value>,
}

#[derive(Default, Serialize)]
struct Removal {
    count: usize,
    active: bool,
    profiles: BTreeSet<String>,
}

#[derive(Default)]
pub(super) struct Report {
    rows: BTreeMap<(String, String), Removal>,
    profile: Option<String>,
}
impl Report {
    fn record(&mut self, model: (String, String)) {
        let row = self.rows.entry(model).or_default();
        row.count += 1;
        if let Some(name) = &self.profile {
            row.profiles.insert(name.clone());
        } else {
            row.active = true;
        }
    }

    fn result(&self) -> Option<Value> {
        (!self.rows.is_empty()).then(|| {
            json!({"id": settings_id(), "models": self.rows.iter().map(|((engine, model), row)| {
                json!({"engine":engine, "model":model, "count":row.count,
                    "active":row.active, "profiles":row.profiles})
            }).collect::<Vec<_>>()})
        })
    }
}

fn settings_id() -> String {
    super::settings::unique().to_string()
}

pub(super) struct Stale {
    disabled: Models,
    complete: Models,
    known: Models,
    connections: BTreeMap<String, String>,
    /// Connections dispatch can use (native account, qualified, configured).
    qualified: BTreeSet<String>,
    exposure: Exposure,
}

fn strings(v: &Value) -> impl Iterator<Item = &str> {
    v.as_array().into_iter().flatten().filter_map(Value::as_str)
}

fn exact_id(engine: &str, model: &str) -> bool {
    !model.is_empty()
        && !model.contains('*')
        && !model.chars().any(char::is_whitespace)
        && if engine == "opencode" {
            model
                .split_once('/')
                .is_some_and(|(p, m)| !p.is_empty() && !m.is_empty())
        } else {
            !model.contains('/')
        }
}

impl Stale {
    /// Whether a portable `{engine, model}` coordinator names exactly one route.
    /// Dispatch refuses a model offered by two qualified connections
    /// (`portable_coordinator_ambiguous`) and one offered by none, so cleanup
    /// never installs such a default. Without a complete per-connection
    /// observation the model is accepted only when the engine has exactly one
    /// qualified connection (the one route dispatch can use); with none the
    /// engine is unusable (`portable_coordinator_unavailable`) and with several
    /// the candidate is not guessed.
    fn resolvable(&self, engine: &str, model: &str) -> bool {
        let accounts: BTreeSet<&str> = self
            .connections
            .iter()
            .filter(|(id, e)| e.as_str() == engine && self.qualified.contains(*id))
            .map(|(id, _)| id.as_str())
            .collect();
        match self.exposure.get(engine) {
            Some(seen) => {
                seen.get(model).map_or(0, |ids| {
                    ids.iter()
                        .filter(|id| accounts.contains(id.as_str()))
                        .count()
                }) == 1
            }
            None => accounts.len() == 1,
        }
    }

    fn model(&self, engine: &str, id: &str) -> Option<(String, String)> {
        if !ENGINES.contains(&engine) {
            return None;
        }
        let opted_out = self.disabled.get(engine).is_some_and(|ms| ms.contains(id));
        let absent = self.complete.get(engine).is_some_and(|ms| {
            if engine == "opencode" {
                if let Some(family) = id
                    .strip_suffix("/*")
                    .filter(|p| !p.contains('/') && !p.is_empty())
                {
                    return !ms.iter().any(|m| {
                        m.starts_with(family) && m.as_bytes().get(family.len()) == Some(&b'/')
                    });
                }
            }
            exact_id(engine, id)
                && !ms.contains(id)
                && !(engine == "opencode"
                    && id
                        .split_once('/')
                        .is_some_and(|(family, _)| ms.contains(&format!("{family}/*"))))
        });
        (opted_out || absent).then(|| (engine.into(), id.into()))
    }

    fn selector(&self, token: &str) -> Option<(String, String)> {
        if let Some((engine, model)) = token.split_once('/') {
            if ENGINES.contains(&engine) {
                return self.model(engine, model);
            }
            // A bare provider/model was written by older OpenCode editors.
            return self.model("opencode", token);
        }
        // An unqualified exact token applies across engines. Do not remove it
        // when there is positive evidence it still names an enabled/offered model.
        if self
            .known
            .iter()
            .chain(&self.complete)
            .any(|(e, ids)| ids.contains(token) && self.model(e, token).is_none())
        {
            return None;
        }
        // Do not infer the owning engine of an unknown bare token from absence.
        // Exact bare references to a known removed model are safe to remove.
        ENGINES
            .into_iter()
            .find_map(|e| {
                self.disabled
                    .get(e)
                    .filter(|ids| ids.contains(token))
                    .and_then(|_| self.model(e, token))
            })
            .or_else(|| {
                ENGINES.into_iter().find_map(|e| {
                    self.known
                        .get(e)
                        .filter(|ids| ids.contains(token))
                        .and_then(|_| self.model(e, token))
                })
            })
    }
}

fn retain_list(
    v: &mut Value,
    classify: impl Fn(&Value) -> Option<(String, String)>,
    report: &mut Report,
) -> bool {
    let Some(rows) = v.as_array_mut() else {
        return false;
    };
    let len = rows.len();
    rows.retain(|v| {
        if let Some(model) = classify(v) {
            report.record(model);
            false
        } else {
            true
        }
    });
    len != rows.len()
}

fn retain_map(
    v: &mut Value,
    classify: impl Fn(&str, &Value) -> Option<(String, String)>,
    report: &mut Report,
) {
    if let Some(entries) = v.as_object_mut() {
        entries.retain(|k, v| {
            if let Some(model) = classify(k, v) {
                report.record(model);
                false
            } else {
                true
            }
        });
    }
}

fn route(v: &Value) -> Option<(&str, &str)> {
    Some((v["engine"].as_str()?, v["model"].as_str()?))
}

fn normalize_routing(doc: &mut Value, stale: &Stale, report: &mut Report) {
    let Some(r) = doc.as_object_mut() else { return };
    for key in ["auto_allow", "deny"] {
        if let Some(a) = r.get_mut(key) {
            retain_list(a, |v| stale.selector(v.as_str()?), report);
        }
    }
    for key in ["pin", "engine_affinity"] {
        if let Some(m) = r.get_mut(key) {
            retain_map(
                m,
                |_, v| {
                    if let Some((e, m)) = route(v) {
                        return stale.model(e, m);
                    }
                    stale.selector(v.as_str()?.split(':').next()?)
                },
                report,
            );
        }
    }
    if let Some(tiers) = r.get_mut("tiers") {
        retain_map(tiers, |k, _| stale.selector(k), report);
    }
    if let Some(candidates) = r.get_mut("coordinator_models") {
        if retain_list(
            candidates,
            |v| {
                let (e, m) = route(v)?;
                stale.model(e, m)
            },
            report,
        ) && candidates.as_array().is_some_and(Vec::is_empty)
        {
            r.remove("coordinator_models");
        }
    }
    for engine in ENGINES {
        if let Some(a) = r.get_mut("enabled").and_then(|v| v.get_mut(engine)) {
            retain_list(a, |v| stale.model(engine, v.as_str()?), report);
        }
        if let Some(m) = r.get_mut("models").and_then(|v| v.get_mut(engine)) {
            if let Some(a) = m.get_mut("auto") {
                retain_list(a, |v| stale.model(engine, v.as_str()?), report);
            }
            for key in ["tiers", "policy"] {
                if let Some(entries) = m.get_mut(key) {
                    retain_map(entries, |k, _| stale.model(engine, k), report);
                }
            }
            if let Some(policies) = m.get_mut("policy").and_then(Value::as_object_mut) {
                for policy in policies.values_mut() {
                    let Some(entries) = policy["preferred_when"]
                        .as_str()
                        .and_then(|s| s.strip_prefix(crate::native_routes::GENERATED_BACKUP))
                    else {
                        continue;
                    };
                    let entries: Vec<_> = entries
                        .split(';')
                        .filter(|row| {
                            if let Some((e, m)) =
                                row.split_once('=').and_then(|(_, r)| r.split_once('/'))
                            {
                                if let Some(removed) = stale.model(e, m) {
                                    report.record(removed);
                                    return false;
                                }
                            }
                            true
                        })
                        .collect();
                    policy["preferred_when"] = json!(format!(
                        "{}{}",
                        crate::native_routes::GENERATED_BACKUP,
                        entries.join(";")
                    ));
                }
            }
        }
        if let Some(windows) = r
            .get_mut("quota_windows")
            .and_then(|v| v.get_mut(engine))
            .and_then(Value::as_array_mut)
        {
            windows.retain_mut(|window| {
                let Some(models) = window.get_mut("models") else {
                    return true;
                };
                let removed = retain_list(models, |v| stale.model(engine, v.as_str()?), report);
                !(removed && models.as_array().is_some_and(Vec::is_empty))
            });
        }
    }
}

fn normalize_defaults(doc: &mut Value, rules: &Value, stale: &Stale, report: &mut Report) {
    let Some(d) = doc.get_mut("defaults").and_then(Value::as_object_mut) else {
        return;
    };
    let removed = d
        .get("coordinator")
        .and_then(route)
        .and_then(|(e, m)| stale.model(e, m))
        .or_else(|| {
            let bound = d.get("route_connection_id")?.as_str()?;
            let model = d.get("route_model")?.as_str()?;
            match stale.connections.get(bound) {
                Some(engine) => stale.model(engine, model),
                None => stale.selector(model),
            }
        });
    if let Some(model) = removed {
        report.record(model);
        for k in [
            "coordinator",
            "route_id",
            "route_connection_id",
            "route_model",
            "parameters",
        ] {
            d.remove(k);
        }
        // Preserve the configured list order and the list itself. A candidate the
        // dispatcher would refuse (ambiguous across accounts, or unobserved where
        // that matters) is skipped, never resolved by picking an account. Do not
        // inherit parameters from the removed route; empty parameters delegate to
        // the new route's defaults.
        if let Some((engine, model)) = rules["coordinator_models"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|c| crate::native_routes::coordinator_models_valid(&json!([c])))
            .filter_map(route)
            .find(|(e, m)| {
                stale.model(e, m).is_none()
                    && stale.resolvable(e, m)
                    && rules["enabled"][*e]
                        .as_array()
                        .is_some_and(|a| a.iter().any(|v| v == *m))
                    && !strings(&rules["deny"])
                        .any(|v| v == *m || v == format!("{e}/{m}") || v == format!("{e}/*"))
            })
        {
            d.insert(
                "coordinator".into(),
                json!({"engine":engine,"model":model,"parameters":{}}),
            );
        }
    }
}

pub(super) fn normalize_profile(entry: &mut Value, name: &str, stale: &Stale, report: &mut Report) {
    report.profile = Some(name.into());
    if let Some(rules) = entry.get_mut("rules") {
        normalize_routing(rules, stale, report);
    }
    if let Some(s) = entry.get_mut("settings") {
        if let Some(r) = s.get_mut("routing") {
            normalize_routing(r, stale, report);
        }
        let rules = s["routing"].clone();
        if let Some(d) = s.get_mut("user_defaults") {
            normalize_defaults(d, &rules, stale, report);
        }
    }
    report.profile = None;
}

fn invalid() -> Refused {
    refuse(
        "invalid_model_cleanup",
        "Model cleanup could not safely read the current configuration.",
    )
}

fn incomplete() -> Refused {
    refuse("machine_outcome_unknown", "A model cleanup was committed but could not be fully installed. Re-read Settings after recovery; do not retry the change.")
}

fn load(bytes: Option<&[u8]>) -> Result<Value> {
    let Some(bytes) = bytes else {
        return Ok(json!({}));
    };
    write::user_defaults::exact_numbers(bytes)?;
    serde_json::from_slice::<Value>(bytes)
        .ok()
        .filter(Value::is_object)
        .ok_or_else(invalid)
}

fn pretty(v: &Value) -> Vec<u8> {
    let mut b = serde_json::to_vec_pretty(v).expect("JSON value");
    b.push(b'\n');
    b
}

fn read(folder: &Path, file: &str) -> Result<Option<Vec<u8>>> {
    reader::read_plain(&folder.join(file), true)
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Step {
    file: String,
    before: String,
    after: String,
}

fn stage(file: &str) -> String {
    format!(".model-cleanup-{file}")
}

fn clear(folder: &Path, file: &str) -> Result<()> {
    match std::fs::remove_file(folder.join(file)) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.into()),
    }
}

fn sync(folder: &Path) -> Result<()> {
    std::fs::File::open(folder)?.sync_all()?;
    Ok(())
}

/// The synced journal is the commit point. Before it, staged files are
/// disposable; after it, install exactly those bytes under the same owner lock.
/// Each recovery fences all remaining inputs before touching any live file.
pub(super) fn recover(folder: &Path) -> Result<()> {
    install(folder, write::replace)
}

fn install(folder: &Path, mut replace: impl FnMut(&Path, &[u8]) -> Result<()>) -> Result<()> {
    let Some(bytes) = read(folder, JOURNAL)? else {
        return Ok(());
    };
    let steps: Vec<Step> = serde_json::from_slice(&bytes).map_err(|_| incomplete())?;
    if steps.is_empty() || steps.len() > TARGETS.len() {
        return Err(incomplete());
    }
    let mut installs = Vec::new();
    let mut seen = BTreeSet::new();
    for step in &steps {
        if !TARGETS.contains(&step.file.as_str()) || !seen.insert(&step.file) {
            return Err(incomplete());
        }
        let current = write::token(read(folder, &step.file)?.as_deref());
        if current == step.after {
            continue;
        }
        let body = read(folder, &stage(&step.file))?.ok_or_else(incomplete)?;
        if current != step.before || write::token(Some(&body)) != step.after {
            return Err(incomplete());
        }
        installs.push((&step.file, body));
    }
    for (file, body) in installs {
        replace(&folder.join(file), &body).map_err(|_| incomplete())?;
    }
    // Clear the commit marker durably before reclaiming the staged inputs.
    clear(folder, JOURNAL)
        .and_then(|()| sync(folder))
        .map_err(|_| incomplete())?;
    for step in &steps {
        let _ = clear(folder, &stage(&step.file));
    }
    Ok(())
}

#[derive(Default)]
pub(super) struct Transaction {
    changes: Vec<(Step, Vec<u8>)>,
    pub(super) notice: Option<Value>,
}

impl Transaction {
    fn add(&mut self, file: &str, before: Option<&[u8]>, body: Vec<u8>) {
        if before != Some(body.as_slice()) {
            self.changes.push((
                Step {
                    file: file.into(),
                    before: write::token(before),
                    after: write::token(Some(&body)),
                },
                body,
            ));
        }
    }

    pub(super) fn add_editor_routing(&mut self, before: Option<&[u8]>, body: &[u8]) {
        if !self.changes.is_empty() {
            self.add(ROUTING, before, body.to_vec());
        }
    }

    pub(super) fn candidate_defaults(&self) -> Option<&[u8]> {
        self.candidate(DEFAULTS)
    }

    pub(super) fn candidate_profiles(&self) -> Option<&[u8]> {
        self.candidate(PROFILES)
    }

    fn candidate(&self, file: &str) -> Option<&[u8]> {
        self.changes
            .iter()
            .find(|(step, _)| step.file == file)
            .map(|(_, b)| b.as_slice())
    }

    pub(super) fn is_empty(&self) -> bool {
        self.changes.is_empty()
    }

    pub(super) fn commit(self, folder: &Path) -> Result<()> {
        if self.changes.is_empty() {
            return Ok(());
        }
        for (step, body) in &self.changes {
            write::check(
                &step.file,
                &step.before,
                &write::token(read(folder, &step.file)?.as_deref()),
            )?;
            if body.len() > FRAME_BUDGET {
                return Err(refuse(
                    "machine_reply_too_large",
                    "Model cleanup settings exceed the file limit.",
                ));
            }
        }
        let mut staged: Vec<String> = Vec::new();
        for (step, body) in &self.changes {
            let path = stage(&step.file);
            if let Err(error) = write::replace(&folder.join(&path), body) {
                for path in staged {
                    let _ = clear(folder, path.as_str());
                }
                return Err(error);
            }
            staged.push(path);
        }
        let manifest = self
            .changes
            .iter()
            .map(|(step, _)| step)
            .collect::<Vec<_>>();
        write::replace(
            &folder.join(JOURNAL),
            &serde_json::to_vec(&manifest).expect("manifest"),
        )?;
        recover(folder)
    }
}

fn collect_known(rules: &Value, known: &mut Models) {
    for engine in ENGINES {
        let config = &rules["models"][engine];
        let ids = known.entry(engine.into()).or_default();
        ids.extend(
            strings(&rules["enabled"][engine])
                .chain(strings(&config["auto"]))
                .map(str::to_owned),
        );
        for key in ["tiers", "policy"] {
            ids.extend(
                config[key]
                    .as_object()
                    .into_iter()
                    .flat_map(|m| m.keys())
                    .cloned(),
            );
        }
    }
}

fn read_state(folder: &Path) -> Result<(Option<Vec<u8>>, State)> {
    let bytes = read(folder, STATE)?;
    let state = match &bytes {
        Some(body) => serde_json::from_slice(body).map_err(|_| invalid())?,
        None => State::default(),
    };
    Ok((bytes, state))
}

/// An observation can publish its inventory while Settings is being projected.
/// Share only the publication lock, never the engine's observation lock. The
/// first publication may create the lock during an initially unlocked read.
/// In that case discard that projection and read once under the new lock.
pub(super) fn snapshot<T>(
    folder: &Path,
    wait: std::time::Duration,
    mut display: impl FnMut() -> Result<T>,
) -> Result<T> {
    let path = folder.join("connections.lock");
    if reader::read_plain(&path, true)?.is_none() {
        let first = display();
        if reader::read_plain(&path, true)?.is_none() {
            return first;
        }
    }
    let _shared = cortex_core::store::locks::AccessLock::acquire(&path, false, false, wait)
        .map_err(|error| {
            refuse(
                if error.code() == "busy" {
                    "machine_busy"
                } else {
                    "unsafe_storage"
                },
                "The settings publication lock is busy or unsafe.",
            )
        })?;
    display()
}

pub(super) fn notices(folder: &Path) -> Result<Vec<Value>> {
    // A prepared, partially installed cleanup never reports a completed notice.
    if read(folder, JOURNAL)?.is_some() {
        return Err(incomplete());
    }
    let (_, state) = read_state(folder)?;
    let mut notices = Vec::new();
    if !state.notice.is_null() {
        notices.push(state.notice);
    }
    notices.extend(state.previous_notices);
    Ok(notices)
}

pub(super) fn has_evidence(folder: &Path) -> bool {
    read_state(folder).is_ok_and(|(_, state)| {
        !state.inventory.is_empty() || state.disabled.values().any(|ids| !ids.is_empty())
    })
}

/// An otherwise invalid editor form only reaches locked normalization when
/// there is plausible deletion evidence. This shortcut never admits a write.
pub(super) fn may_normalize_editor(
    folder: &Path,
    before: Option<&[u8]>,
    candidate: &Value,
) -> bool {
    if has_evidence(folder) {
        return true;
    }
    let Some(previous) = before.and_then(|body| serde_json::from_slice::<Value>(body).ok()) else {
        return false;
    };
    ENGINES.iter().any(|engine| {
        let (Some(was), Some(now)) = (
            previous["enabled"][*engine].as_array(),
            candidate["enabled"][*engine].as_array(),
        ) else {
            return false;
        };
        was.iter().any(|model| {
            model.as_str().is_some_and(|id| exact_id(engine, id)) && !now.contains(model)
        })
    })
}

/// Explicit machine-wide disables made before the cleanup recorded events.
///
/// The only authoritative global input is the machine's own explicit `enabled`
/// list in `routing.json`. A profile activation or capture also writes that
/// list, so a difference between it and a profile is not a disable by itself.
/// What separates the two is the profile document's `applied` record: it names
/// the profile whose routing was last written to, or captured from, the machine
/// file, and the revision it had then. When the machine file has changed since
/// (the Settings → Models editor is the only owner path that edits it) an exact
/// id that the applied profile lists in an explicit `enabled` array and the
/// machine file's explicit array no longer lists was switched off after that
/// sync. Nothing is inferred from a missing array (implicit default), a pending
/// activation, an unrecorded or unsynchronized profile, a profile that merely
/// selects fewer models, a family/wildcard or any catalogue observation.
fn legacy_disabled(route: Option<&[u8]>, profiles: Option<&[u8]>) -> Models {
    let mut found = Models::new();
    let (Some(route), Some(profiles)) = (route, profiles) else {
        return found;
    };
    let Ok(routing) = serde_json::from_slice::<Value>(route) else {
        return found;
    };
    let current = write::token(Some(route));
    // An unreadable profile document is no evidence; the callers that need it
    // report its own error.
    let _ = super::config_action::profiles::edit_cleanup_document(profiles, |doc| {
        let applied = &doc["applied"];
        let (Some(name), Some(synced)) = (
            applied["profile"].as_str(),
            applied["revisions"]["routing"].as_str(),
        ) else {
            return;
        };
        if !doc["pending"].is_null() || synced == current {
            return;
        }
        let Some(entry) = doc["profiles"].get(name) else {
            return;
        };
        let rules = entry.get("rules").unwrap_or(&entry["settings"]["routing"]);
        for engine in ENGINES {
            let (Some(was), Some(now)) = (
                rules["enabled"][engine].as_array(),
                routing["enabled"][engine].as_array(),
            ) else {
                continue;
            };
            for id in was
                .iter()
                .filter(|v| !now.contains(v))
                .filter_map(Value::as_str)
                .filter(|m| exact_id(engine, m))
            {
                found.entry(engine.into()).or_default().insert(id.into());
            }
        }
    });
    found
}

/// An editor save changing the explicit enabled lists is a global toggle.
/// Profile materialization/capture instead reuses established evidence and
/// never infers deletion from local selection.
pub(super) fn prepare_editor(
    folder: &Path,
    before: Option<&[u8]>,
    candidate: &mut Value,
) -> Result<Transaction> {
    let Some(before) = before else {
        return Ok(Transaction::default());
    };
    // Leave malformed preexisting routing to the editor's own refusal.
    let Ok(previous) = serde_json::from_slice::<Value>(before) else {
        return Ok(Transaction::default());
    };
    prepare(folder, Some((&previous, candidate)), None, false)
}

/// Caller holds the owner lock. An inventory map contains only engines for
/// which every known connection produced a complete result in this refresh.
pub(in crate::machine) fn finish_refresh(
    folder: &Path,
    inventory: Models,
    exposure: Exposure,
    reply: &mut Value,
) -> Result<()> {
    let transaction = prepare(folder, None, Some((inventory, Some(exposure))), false)?;
    if let Some(notice) = &transaction.notice {
        reply["modelCleanup"] = notice.clone();
        if serde_json::to_vec(reply).expect("catalog reply").len() > FRAME_BUDGET {
            return Err(refuse("machine_outcome_unknown", "Catalog snapshots were published but the cleanup reply exceeds its limit; no cleanup was committed."));
        }
    }
    transaction.commit(folder)
}

pub(in crate::machine) fn reconcile(folder: &Path) -> Result<Option<Value>> {
    let transaction = prepare(folder, None, None, false)?;
    let notice = transaction.notice.clone();
    transaction.commit(folder)?;
    Ok(notice)
}

fn prepare(
    folder: &Path,
    mut editor: Option<(&Value, &mut Value)>,
    inventory: Option<(Models, Option<Exposure>)>,
    retain_inventory: bool,
) -> Result<Transaction> {
    let (state_bytes, mut state) = read_state(folder)?;
    let mut update_state = false;
    let previous_inventory = state.inventory.clone();
    // Disables the owner made before this version recorded them (no event, no
    // inventory). Merged first so an editor re-enable in the same save still wins.
    // An unreadable or unsafe file is no evidence here; the strict reads below
    // refuse it exactly as before whenever the cleanup proceeds.
    let early_route = read(folder, ROUTING).ok().flatten();
    let early_profiles = read(folder, PROFILES).ok().flatten();
    for (engine, ids) in legacy_disabled(early_route.as_deref(), early_profiles.as_deref()) {
        for id in ids {
            update_state |= state.disabled.entry(engine.clone()).or_default().insert(id);
        }
    }
    if let Some((before, after)) = &editor {
        for engine in ENGINES {
            let (Some(was), Some(now)) = (
                before["enabled"][engine].as_array(),
                after["enabled"][engine].as_array(),
            ) else {
                continue;
            };
            for id in was
                .iter()
                .filter(|v| !now.contains(v))
                .filter_map(Value::as_str)
                .filter(|m| exact_id(engine, m))
            {
                state
                    .disabled
                    .entry(engine.into())
                    .or_default()
                    .insert(id.into());
                update_state = true;
            }
            if let Some(disabled) = state.disabled.get_mut(engine) {
                for id in now
                    .iter()
                    .filter(|v| !was.contains(v))
                    .filter_map(Value::as_str)
                {
                    update_state |= disabled.remove(id);
                }
            }
        }
    }
    if !update_state
        && state.disabled.values().all(BTreeSet::is_empty)
        && state.inventory.is_empty()
        && inventory
            .as_ref()
            .is_none_or(|(models, _)| models.is_empty())
    {
        return Ok(Transaction::default());
    }
    let registry_bytes = read(folder, "connections.json")?;
    let registry_revision = write::token(registry_bytes.as_deref());
    if let Some((inventory, exposure)) = inventory {
        let moved = state.registry_revision != registry_revision;
        // Per-connection evidence is bound to the observation it came from. A
        // caller without it keeps the earlier one only for the same registry.
        let mut exposure = exposure.unwrap_or_else(|| {
            if moved {
                Exposure::new()
            } else {
                state.exposure.clone()
            }
        });
        exposure.retain(|engine, _| inventory.contains_key(engine));
        update_state |= inventory != state.inventory || moved || exposure != state.exposure;
        state.inventory = inventory;
        state.exposure = exposure;
        state.registry_revision = registry_revision.clone();
    }
    let (complete, observed) = if state.registry_revision == registry_revision {
        (state.inventory.clone(), state.exposure.clone())
    } else {
        (Models::new(), Exposure::new())
    };
    if complete.is_empty() && !update_state && state.disabled.values().all(BTreeSet::is_empty) {
        return Ok(Transaction::default());
    }
    let registry =
        super::config_action::registry_json::RegistryJson::parse(registry_bytes.as_deref())?;
    let registry = super::config_action::registry::normalize(&registry.value)?;
    let connections = registry["connections"]
        .as_object()
        .into_iter()
        .flat_map(|m| m.iter())
        .filter_map(|(id, r)| Some((id.clone(), r["engine"].as_str()?.to_owned())))
        .collect();
    // The same filter dispatch applies before it reads a connection's catalogue.
    let qualified = registry["connections"]
        .as_object()
        .into_iter()
        .flat_map(|m| m.iter())
        .filter(|(_, r)| {
            r["auth_mode"] == "native_account"
                && r["qualified"] == true
                && r["state"] == "configured"
        })
        .map(|(id, _)| id.clone())
        .collect();

    let route_bytes = read(folder, ROUTING)?;
    let profile_bytes = read(folder, PROFILES)?;
    let mut routing = load(route_bytes.as_deref())?;
    let mut known = previous_inventory;
    collect_known(&routing, &mut known);
    if let Some(bytes) = &profile_bytes {
        super::config_action::profiles::edit_cleanup_document(bytes, |doc| {
            if let Some(profiles) = doc["profiles"].as_object() {
                for entry in profiles.values() {
                    let r = entry.get("rules").unwrap_or(&entry["settings"]["routing"]);
                    collect_known(r, &mut known);
                }
            }
        })?;
    }

    let stale = Stale {
        disabled: state.disabled.clone(),
        complete,
        known,
        connections,
        qualified,
        exposure: observed,
    };
    let mut report = Report::default();
    let mut transaction = Transaction::default();
    let original = routing.clone();
    normalize_routing(&mut routing, &stale, &mut report);
    if let Some((_, candidate)) = editor.as_mut() {
        const LIST: &str = crate::native_routes::COORDINATOR_MODELS;
        // An omitted form key inherits the stored coordinator list. Materialize
        // it in the draft before normalization so the writer cannot preserve a
        // stale list as an unknown key when the last candidate is removed.
        if candidate.get(LIST).is_none() {
            if let Some(stored) = original.get(LIST) {
                candidate[LIST] = stored.clone();
            }
        }
        let had_list = candidate.get(LIST).is_some();
        // Count removals from the saved copy, not both the copy and the draft.
        normalize_routing(candidate, &stale, &mut Report::default());
        if had_list && candidate.get(LIST).is_none() {
            candidate[LIST] = Value::Null;
        }
        routing.clone_from(candidate);
    } else if routing != original {
        transaction.add(ROUTING, route_bytes.as_deref(), pretty(&routing));
    }

    let defaults = read(folder, DEFAULTS)?;
    let mut document = load(defaults.as_deref())?;
    let before = document.clone();
    normalize_defaults(&mut document, &routing, &stale, &mut report);
    if document != before {
        transaction.add(DEFAULTS, defaults.as_deref(), pretty(&document));
    }
    if let Some(bytes) = &profile_bytes {
        if let Some(body) = super::config_action::profiles::edit_cleanup_document(bytes, |doc| {
            for (name, entry) in doc["profiles"]
                .as_object_mut()
                .into_iter()
                .flat_map(|m| m.iter_mut())
            {
                normalize_profile(entry, name, &stale, &mut report);
            }
        })? {
            transaction.add(PROFILES, Some(bytes), body);
        }
    }
    for file in [AUXILIARY, AVAILABILITY] {
        let bytes = read(folder, file)?;
        let mut document = load(bytes.as_deref())?;
        let before = document.clone();
        if file == AUXILIARY {
            retain_map(
                &mut document,
                |_, v| {
                    let (e, m) = route(v)?;
                    stale.model(e, m)
                },
                &mut report,
            );
        } else if let Some(rules) = document.get_mut("rules") {
            retain_list(
                rules,
                |v| {
                    let scope = v["scope"].as_str()?;
                    let target = v["target"].as_str()?;
                    match scope {
                        "model" => stale.selector(target),
                        "provider" => {
                            let family = target.strip_prefix("opencode/")?;
                            stale.model("opencode", &format!("{family}/*"))
                        }
                        _ => None,
                    }
                },
                &mut report,
            );
        }
        if document != before {
            transaction.add(file, bytes.as_deref(), pretty(&document));
        }
    }
    transaction.notice = report.result();
    if let Some(summary) = &transaction.notice {
        if !state.notice.is_null() {
            state
                .previous_notices
                .insert(0, std::mem::take(&mut state.notice));
        }
        // Keep background sweeps separately visible, but do not grow the
        // reply/state with an unbounded activity log.
        let mut bytes = summary.to_string().len();
        let retained = state
            .previous_notices
            .iter()
            .take(15)
            .take_while(|item| {
                bytes += item.to_string().len();
                bytes <= 64 * 1024
            })
            .count();
        state.previous_notices.truncate(retained);
        state.notice = summary.clone();
        update_state = true;
    }
    if update_state
        && (retain_inventory
            || state_bytes.is_some()
            || transaction.notice.is_some()
            || editor.is_some()
            || !transaction.changes.is_empty())
    {
        transaction.add(
            STATE,
            state_bytes.as_deref(),
            serde_json::to_vec(&state).expect("cleanup state"),
        );
    }
    Ok(transaction)
}

/// Only preexisting settings need the initial full observation. No cached
/// projection without producer completeness is ever used as deletion evidence.
pub(in crate::machine) fn needs_bootstrap(folder: &Path) -> bool {
    [ROUTING, PROFILES]
        .iter()
        .any(|file| read(folder, file).is_ok_and(|b| b.is_some()))
        && read_state(folder).is_ok_and(|(_, state)| state.inventory.is_empty())
}

pub(in crate::machine) fn finish_background(
    folder: &Path,
    registry_revision: &str,
    engine: &str,
    seen: Option<Seen>,
) -> Result<()> {
    let (_, state) = read_state(folder)?;
    let same = state.registry_revision == registry_revision;
    let (mut inventory, mut exposure) = if same {
        (state.inventory, state.exposure)
    } else {
        (Models::new(), Exposure::new())
    };
    if let Some(seen) = seen {
        inventory.insert(engine.into(), seen.keys().cloned().collect());
        exposure.insert(engine.into(), seen);
    } else {
        inventory.remove(engine);
        exposure.remove(engine);
    }
    prepare(folder, None, Some((inventory, Some(exposure))), true)?.commit(folder)
}

/// The synchronous part of `startup`: recover a cleanup committed by a previous
/// run, or honor a disable recorded only in the machine file before this version
/// had an event. Production `startup` runs exactly this before it may queue the
/// first catalogue observation; that detached observation is not part of the
/// cleanup decision, so a caller can observe this outcome without racing it.
fn reconcile_startup(folder: &Path) -> Result<()> {
    let committed = read(folder, JOURNAL).map_err(|_| incomplete())?.is_some();
    if committed || read(folder, STATE)?.is_some() {
        let _lock =
            write::owner_lock(folder)
                .map_err(|error| if committed { incomplete() } else { error })?;
        reconcile(folder)?;
    } else if read(folder, PROFILES).is_ok_and(|b| b.is_some()) {
        // First start of a version with cleanup: no event has been recorded yet, but
        // the machine file may already carry an explicit disable made since the
        // applied profile was synchronized. Honor it before the catalogue
        // observation, which does not depend on provider availability. A refusal
        // here is not fatal; every later reconcile or refresh repeats the check.
        if let Ok(_lock) = write::owner_lock(folder) {
            if let Err(error) = reconcile(folder) {
                if error.code == "machine_outcome_unknown" {
                    return Err(error);
                }
                eprintln!(
                    "workspace-service: first-start model cleanup deferred ({})",
                    error.code
                );
            }
        }
    }
    Ok(())
}

pub(crate) fn startup(config: &crate::Config) -> Result<()> {
    let folder = reader::owner_folder(config)?;
    reconcile_startup(&folder)?;
    if needs_bootstrap(&folder) {
        super::config_action::catalog_refresh::startup::bootstrap(config);
    }
    Ok(())
}

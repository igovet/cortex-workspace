//! A task's, sprint's or project's saved settings profile as the routing scope of its sessions.
//!
//! A profile is a named snapshot of the owner's routing, defaults and connection limits
//! (`routing-profiles.json`). The machine's active profile is already what the owner files
//! hold, so "the global default" needs no extra work: a task without a profile reads them
//! unchanged. A task, sprint or project that names another profile is pinned here: the
//! profile's routing, defaults and session limits at that moment are copied into a
//! content-addressed snapshot file, and the task keeps `{id, digest}`. Later edits of the
//! profile never change a running task; pinning again (re-apply) is an explicit act.
//!
//! A snapshot only replaces what a profile section stores: the model policy, the
//! `defaults` map of `defaults.json` and the connections' session limits. The owner
//! ceiling and MCP policy are not task-scoped and keep following the machine files.
use super::{digest, read_bytes, refuse, RouteEnvironment};
use cortex_core::{CoreError, CoreResult};
use serde_json::{json, Map, Value};
use std::{io::Write, os::unix::fs::OpenOptionsExt, path::PathBuf};

const FORMAT: u64 = 1;
/// The profile sections a task scope carries (`routing`, `user_defaults`, `connections`).
const SCOPED: [&str; 3] = ["routing", "user_defaults", "connections"];
/// Routing keys a profile owns; any other key of the routing file stays the machine's.
const ROUTING_KEYS: [&str; 11] = [
    "model_policy_version",
    "pin",
    "deny",
    "enabled",
    "auto_allow",
    "tiers",
    "providers",
    "engine_affinity",
    "models",
    "quota_windows",
    "coordinator_models",
];

std::thread_local! {
    static CURRENT: std::cell::RefCell<Value> = const { std::cell::RefCell::new(Value::Null) };
}
/// Run one synchronous route decision for a task under its pinned profile reference
/// (`settings.profile`; Null is the machine files). Route decisions are synchronous and
/// never await, so the scope cannot leak across tasks; the previous scope is restored.
pub(crate) fn scoped<T>(profile: &Value, decide: impl FnOnce() -> T) -> T {
    let previous = CURRENT.with(|c| c.replace(profile.clone()));
    struct Restore(Option<Value>);
    impl Drop for Restore {
        fn drop(&mut self) {
            if let Some(v) = self.0.take() {
                CURRENT.with(|c| *c.borrow_mut() = v);
            }
        }
    }
    let _restore = Restore(Some(previous));
    decide()
}
pub(crate) fn current() -> Value {
    CURRENT.with(|c| c.borrow().clone())
}

fn directory(environment: &RouteEnvironment) -> PathBuf {
    environment.config.join("cortex/profile-snapshots")
}
fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 40
        && id.starts_with(|c: char| c.is_ascii_lowercase() || c.is_ascii_digit())
        && id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}
fn valid_digest(d: &str) -> bool {
    d.len() == 64
        && d.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}
fn sections_digest(sections: &Value) -> CoreResult<String> {
    Ok(digest(&serde_json::to_vec(sections)?))
}

/// The pinned reference `{id, digest}` of a profile as the owner's file holds it now. The
/// snapshot is written first, so a reference never names a missing file. Refuses with
/// `profile_unknown` when the profile does not exist (for example it was deleted).
pub(crate) fn pin(environment: &RouteEnvironment, id: &str) -> CoreResult<Value> {
    if !valid_id(id) {
        return refuse("profile_unknown");
    }
    let profiles =
        crate::config_read_model::ConfigurationReader::new(environment.clone())?.profiles()?;
    let entry = &profiles["document"]["profiles"][id];
    if !entry.is_object() {
        return refuse("profile_unknown");
    }
    let stored: Vec<&str> = entry["sections"]
        .as_array()
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let mut sections = Map::new();
    for name in SCOPED.iter().filter(|s| stored.contains(s)) {
        sections.insert((*name).into(), entry["settings"][*name].clone());
    }
    let sections = Value::Object(sections);
    let digest = sections_digest(&sections)?;
    let reference = json!({"id": id, "digest": digest});
    match load(environment, &reference) {
        Ok(_) => return Ok(reference),
        Err(CoreError::Refused("task_profile_snapshot_missing")) => {}
        Err(error) => return Err(error),
    }
    let path = directory(environment).join(format!("{digest}.json"));
    write(
        environment,
        &path,
        &json!({"format": FORMAT, "id": id, "digest": digest, "sections": sections}),
    )?;
    // Another writer may have published this digest first. Verify the file
    // that actually won publication before returning its reference.
    load(environment, &reference)?;
    Ok(reference)
}

/// Fix the settings profile of a new task, sprint or settings change.
///
/// Resolution order, first match wins: the settings' own `profile` (an explicit pick: a
/// reference with a digest is kept as is, one with only an `id` is pinned now, which is
/// also how an owner re-applies a profile); the project's profile `project_default`
/// (pinned now; when it no longer exists the settings stay unpinned, so the task follows
/// the global default and the Profiles page tells the owner); nothing, which is the global
/// default, the files the machine holds. An explicit pick of a missing profile is refused.
pub(crate) fn pin_settings(
    environment: &RouteEnvironment,
    settings: &mut Value,
    project_default: Option<&str>,
) -> CoreResult<()> {
    let Some(map) = settings.as_object_mut() else {
        return Ok(());
    };
    match map.get("profile").cloned() {
        Some(reference) => {
            if reference.get("digest").is_some() {
                load(environment, &reference)?;
            } else {
                let id = reference["id"].as_str().unwrap_or_default();
                map.insert("profile".into(), pin(environment, id)?);
            }
        }
        None => {
            if let Some(id) = project_default {
                match pin(environment, id) {
                    Ok(reference) => {
                        map.insert("profile".into(), reference);
                    }
                    Err(e) if e.code() == "profile_unknown" => {}
                    Err(e) => return Err(e),
                }
            }
        }
    }
    Ok(())
}

fn write(environment: &RouteEnvironment, path: &std::path::Path, body: &Value) -> CoreResult<()> {
    use cortex_core::store::locks;
    let folder = directory(environment);
    locks::private_directory(&environment.config.join("cortex"), false)?;
    locks::private_directory(&folder, true)?;
    let temporary = folder.join(format!(".snapshot.{}.tmp", crate::identity()?));
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(&temporary)?;
    let result = (|| -> CoreResult<()> {
        file.write_all(&serde_json::to_vec(body)?)?;
        file.sync_all()?;
        // A digest is immutable. Replacing an existing inode could also make
        // a concurrent reader see its link count drop to zero.
        let name = |p: &std::path::Path| {
            std::ffi::CString::new(p.as_os_str().as_encoded_bytes())
                .map_err(|_| CoreError::Refused("task_profile_snapshot_invalid"))
        };
        let source = name(&temporary)?;
        let target = name(path)?;
        if unsafe {
            libc::renameat2(
                libc::AT_FDCWD,
                source.as_ptr(),
                libc::AT_FDCWD,
                target.as_ptr(),
                libc::RENAME_NOREPLACE,
            )
        } != 0
        {
            let error = std::io::Error::last_os_error();
            if error.kind() != std::io::ErrorKind::AlreadyExists {
                return Err(error.into());
            }
            std::fs::remove_file(&temporary)?;
        }
        locks::sync_directory(&folder)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    result
}

/// The snapshot a task's `profile` reference names, verified against its digest. A
/// reference that has no digest (or no file) is refused: a task never falls back to the
/// live profile, so its effective settings stay what they were when it was pinned.
pub(crate) fn load(environment: &RouteEnvironment, reference: &Value) -> CoreResult<Value> {
    let (id, digest) = (reference["id"].as_str(), reference["digest"].as_str());
    let (Some(id), Some(wanted)) = (id, digest) else {
        return refuse("task_profile_unpinned");
    };
    if !valid_id(id) || !valid_digest(wanted) {
        return refuse("task_profile_unpinned");
    }
    let path = directory(environment).join(format!("{wanted}.json"));
    let bytes =
        read_bytes(&path, true)?.ok_or(CoreError::Refused("task_profile_snapshot_missing"))?;
    let snapshot: Value = serde_json::from_slice(&bytes)
        .map_err(|_| CoreError::Refused("task_profile_snapshot_invalid"))?;
    // Identical sections share a file across profiles. Its id names the
    // original publisher, while the digest identifies the pinned settings.
    if snapshot["format"] != FORMAT
        || !snapshot["id"].as_str().is_some_and(valid_id)
        || snapshot["digest"] != wanted
        || !snapshot["sections"].is_object()
        || sections_digest(&snapshot["sections"])? != wanted
    {
        return refuse("task_profile_snapshot_invalid");
    }
    Ok(snapshot)
}

/// Replace the machine's routing document with the profile's. Keys the profile does not
/// own (anything outside `ROUTING_KEYS`) stay as the machine file has them.
pub(crate) fn overlay_rules(rules: Option<Value>, snapshot: &Value) -> Option<Value> {
    let routing = snapshot["sections"]["routing"].as_object()?;
    let mut merged = Map::new();
    if let Some(Value::Object(base)) = rules {
        merged.extend(
            base.into_iter()
                .filter(|(k, _)| !ROUTING_KEYS.contains(&k.as_str())),
        );
    }
    merged.extend(routing.iter().map(|(k, v)| (k.clone(), v.clone())));
    Some(Value::Object(merged))
}

/// The profile's coordinator and language defaults over the machine's `defaults` map.
pub(crate) fn overlay_defaults(defaults: &mut Value, snapshot: &Value) {
    let Some(saved) = snapshot["sections"]["user_defaults"]["defaults"].as_object() else {
        return;
    };
    if !defaults["defaults"].is_object() {
        defaults["defaults"] = json!({});
    }
    let target = defaults["defaults"].as_object_mut().unwrap();
    // The profile owns the keys it stored; a key it omits is the profile's "unset".
    target.clear();
    target.extend(saved.iter().map(|(k, v)| (k.clone(), v.clone())));
}

/// The profile's per-connection session limit (`max_concurrent_sessions`).
pub(crate) fn connection_limit(snapshot: &Value, connection: &str) -> Option<Value> {
    snapshot["sections"]["connections"]
        .get(connection)
        .and_then(|c| c.get("max_concurrent_sessions"))
        .cloned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snapshot() -> Value {
        json!({"format":1,"id":"p","digest":"d","sections":{
            "routing":{"model_policy_version":2,"enabled":["a"]},
            "user_defaults":{"defaults":{"language":"ru"}},
            "connections":{"cn_1":{"max_concurrent_sessions":2}}}})
    }
    #[test]
    fn profile_routing_replaces_the_owned_keys_and_keeps_the_rest() {
        let machine =
            json!({"model_policy_version":2,"enabled":["z"],"pin":{"x":"y"},"note":"kept"});
        let merged = overlay_rules(Some(machine), &snapshot()).unwrap();
        assert_eq!(merged["enabled"], json!(["a"]));
        assert_eq!(merged["note"], "kept");
        assert!(
            merged.get("pin").is_none(),
            "a key the profile omits is unset by it"
        );
        assert!(overlay_rules(Some(json!({"enabled":["z"]})), &json!({"sections":{}})).is_none());
    }
    #[test]
    fn profile_defaults_and_limits_replace_the_machine_values() {
        let mut defaults = json!({"defaults":{"language":"en","route":"r"},"ceiling":{"c":1}});
        overlay_defaults(&mut defaults, &snapshot());
        assert_eq!(defaults["defaults"], json!({"language":"ru"}));
        assert_eq!(
            defaults["ceiling"],
            json!({"c":1}),
            "the owner ceiling is never task-scoped"
        );
        assert_eq!(connection_limit(&snapshot(), "cn_1"), Some(json!(2)));
        assert_eq!(connection_limit(&snapshot(), "cn_2"), None);
    }
    #[test]
    fn identifiers_are_checked_before_any_path_is_built() {
        assert!(valid_id("profile-1") && !valid_id("../x") && !valid_id("") && !valid_id("A"));
        assert!(valid_digest(&"a".repeat(64)) && !valid_digest("abc"));
    }

    /// A private config root holding `routing-profiles.json` with the given profiles.
    struct Owner {
        base: std::path::PathBuf,
        environment: RouteEnvironment,
    }
    impl Owner {
        fn new(name: &str) -> Self {
            use std::os::unix::fs::DirBuilderExt;
            let base =
                std::env::temp_dir().join(format!("profile-scope-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&base);
            for dir in ["", "config", "config/cortex", "state"] {
                std::fs::DirBuilder::new()
                    .recursive(true)
                    .mode(0o700)
                    .create(base.join(dir))
                    .unwrap();
            }
            let environment = RouteEnvironment {
                home: base.clone(),
                config: base.join("config"),
                state: base.join("state"),
                routing_override: None,
            };
            Self { base, environment }
        }
        fn profiles(&self, entries: &[(&str, Value)]) {
            let mut profiles = serde_json::Map::new();
            for (id, enabled) in entries {
                profiles.insert(
                    (*id).into(),
                    json!({
                        "description": "", "sections": ["routing"],
                        "settings": {"routing": {"model_policy_version": 2, "enabled": enabled}},
                    }),
                );
            }
            let body =
                json!({"format":2,"active":null,"applied":null,"pending":null,"profiles":profiles});
            let path = self.base.join("config/cortex/routing-profiles.json");
            let _ = std::fs::remove_file(&path);
            std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&path)
                .unwrap()
                .write_all(body.to_string().as_bytes())
                .unwrap();
        }
    }
    impl Drop for Owner {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.base);
        }
    }

    #[test]
    fn a_pinned_profile_keeps_its_content_when_the_profile_changes_and_repinning_takes_the_new_one()
    {
        let owner = Owner::new("pin");
        owner.profiles(&[("profile-2", json!({"codex-acp":["a"]}))]);
        let first = pin(&owner.environment, "profile-2").unwrap();
        assert_eq!(first["id"], "profile-2");
        assert_eq!(
            pin(&owner.environment, "profile-2").unwrap(),
            first,
            "pinning is idempotent"
        );
        owner.profiles(&[("profile-2", json!({"codex-acp":["b"]}))]);
        let held = load(&owner.environment, &first).unwrap();
        assert_eq!(
            held["sections"]["routing"]["enabled"],
            json!({"codex-acp":["a"]}),
            "a running task keeps its settings"
        );
        let again = pin(&owner.environment, "profile-2").unwrap();
        assert_ne!(
            again["digest"], first["digest"],
            "re-applying takes the edited profile"
        );
        assert_eq!(
            load(&owner.environment, &again).unwrap()["sections"]["routing"]["enabled"],
            json!({"codex-acp":["b"]})
        );
    }
    #[test]
    fn a_deleted_profile_cannot_be_pinned_but_a_task_pinned_before_keeps_running() {
        let owner = Owner::new("deleted");
        owner.profiles(&[("profile-2", json!({"codex-acp":["a"]}))]);
        let reference = pin(&owner.environment, "profile-2").unwrap();
        owner.profiles(&[]);
        assert_eq!(
            pin(&owner.environment, "profile-2").unwrap_err().code(),
            "profile_unknown"
        );
        assert!(load(&owner.environment, &reference).is_ok());
    }
    #[test]
    fn a_tampered_or_unpinned_reference_is_refused_and_never_falls_back_to_the_live_profile() {
        let owner = Owner::new("tamper");
        owner.profiles(&[("profile-2", json!({"codex-acp":["a"]}))]);
        let reference = pin(&owner.environment, "profile-2").unwrap();
        assert_eq!(
            load(&owner.environment, &json!({"id":"profile-2"}))
                .unwrap_err()
                .code(),
            "task_profile_unpinned"
        );
        let digest = reference["digest"].as_str().unwrap();
        let path = directory(&owner.environment).join(format!("{digest}.json"));
        let mut body: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        body["sections"]["routing"]["enabled"] = json!({"codex-acp":["x"]});
        std::fs::write(&path, serde_json::to_vec(&body).unwrap()).unwrap();
        assert_eq!(
            load(&owner.environment, &reference).unwrap_err().code(),
            "task_profile_snapshot_invalid"
        );
        std::fs::remove_file(&path).unwrap();
        assert_eq!(
            load(&owner.environment, &reference).unwrap_err().code(),
            "task_profile_snapshot_missing"
        );
    }
    #[test]
    fn concurrent_profile_pins_publish_only_their_own_sections() {
        let owner = Owner::new("concurrent");
        owner.profiles(&[
            ("profile-2", json!({"codex-acp":["a"]})),
            ("profile-3", json!({"codex-acp":["b"]})),
            ("profile-4", json!({"codex-acp":["a"]})),
        ]);
        let environment = &owner.environment;
        let folder = directory(environment);
        cortex_core::store::locks::private_directory(&folder, true).unwrap();
        // A staging name left by another writer is never ours to remove.
        let other = folder.join(format!(".snapshot.{}.tmp", std::process::id()));
        std::fs::write(&other, b"other writer").unwrap();
        let pins = [
            ("profile-2", "a"),
            ("profile-3", "b"),
            ("profile-4", "a"),
            ("profile-3", "b"),
        ];
        let barrier = std::sync::Barrier::new(pins.len());
        std::thread::scope(|scope| {
            let barrier = &barrier;
            for (id, model) in pins {
                scope.spawn(move || {
                    barrier.wait();
                    let reference = pin(environment, id).unwrap();
                    assert_eq!(reference["id"], id);
                    let snapshot = load(environment, &reference).unwrap();
                    assert_eq!(
                        snapshot["sections"]["routing"]["enabled"],
                        json!({"codex-acp":[model]})
                    );
                });
            }
        });
        assert_eq!(std::fs::read(other).unwrap(), b"other writer");
        // Two immutable contents plus the unrelated staging name, no leftovers.
        assert_eq!(std::fs::read_dir(folder).unwrap().count(), 3);
    }

    #[test]
    fn pin_by_id_refuses_corrupt_existing_snapshots_without_replacing_them() {
        let owner = Owner::new("pin-corrupt");
        owner.profiles(&[("profile-2", json!({"codex-acp":["a"]}))]);
        let reference = pin(&owner.environment, "profile-2").unwrap();
        let digest = reference["digest"].as_str().unwrap();
        let path = directory(&owner.environment).join(format!("{digest}.json"));
        let mut altered = load(&owner.environment, &reference).unwrap();
        let mut wrong_digest = altered.clone();
        altered["sections"]["routing"]["enabled"] = json!({"codex-acp":["b"]});
        wrong_digest["digest"] = json!("0".repeat(64));
        for bytes in [
            serde_json::to_vec(&altered).unwrap(),
            serde_json::to_vec(&wrong_digest).unwrap(),
            b"{".to_vec(),
        ] {
            std::fs::write(&path, &bytes).unwrap();
            assert_eq!(
                pin(&owner.environment, "profile-2").unwrap_err().code(),
                "task_profile_snapshot_invalid"
            );
            assert_eq!(std::fs::read(&path).unwrap(), bytes);
        }
    }

    #[test]
    fn saving_pinned_settings_never_repins_a_missing_or_altered_snapshot() {
        let owner = Owner::new("save-stale");
        owner.profiles(&[("profile-2", json!({"codex-acp":["a"]}))]);
        let reference = pin(&owner.environment, "profile-2").unwrap();
        let digest = reference["digest"].as_str().unwrap();
        let path = directory(&owner.environment).join(format!("{digest}.json"));
        owner.profiles(&[("profile-2", json!({"codex-acp":["b"]}))]);
        let mut settings = json!({"profile":reference});
        std::fs::write(&path, b"{}").unwrap();
        assert_eq!(
            pin_settings(&owner.environment, &mut settings, None)
                .unwrap_err()
                .code(),
            "task_profile_snapshot_invalid"
        );
        std::fs::remove_file(path).unwrap();
        assert_eq!(
            pin_settings(&owner.environment, &mut settings, None)
                .unwrap_err()
                .code(),
            "task_profile_snapshot_missing"
        );
        assert_eq!(settings["profile"], reference);
        settings["profile"] = json!({"id":"profile-2"});
        pin_settings(&owner.environment, &mut settings, None).unwrap();
        assert_ne!(settings["profile"]["digest"], digest);
    }

    #[test]
    fn settings_take_their_own_profile_then_the_projects_then_the_global_default() {
        let owner = Owner::new("order");
        owner.profiles(&[
            ("profile-2", json!({"codex-acp":["a"]})),
            ("profile-3", json!({"codex-acp":["c"]})),
        ]);
        let id = |settings: &Value| settings["profile"]["id"].as_str().map(str::to_owned);
        // The task's own pick beats the project's.
        let mut own = json!({"model":"m","profile":{"id":"profile-3"}});
        pin_settings(&owner.environment, &mut own, Some("profile-2")).unwrap();
        assert_eq!(id(&own).as_deref(), Some("profile-3"));
        assert!(own["profile"]["digest"].is_string());
        // No pick: the project's profile.
        let mut inherited = json!({"model":"m"});
        pin_settings(&owner.environment, &mut inherited, Some("profile-2")).unwrap();
        assert_eq!(id(&inherited).as_deref(), Some("profile-2"));
        // A project that follows the global default pins nothing: the machine files apply.
        let mut global = json!({"model":"m"});
        pin_settings(&owner.environment, &mut global, None).unwrap();
        assert!(global.get("profile").is_none());
        // A project profile that was deleted falls back to the global default; an explicit pick is refused.
        let mut fallback = json!({"model":"m"});
        pin_settings(&owner.environment, &mut fallback, Some("profile-9")).unwrap();
        assert!(fallback.get("profile").is_none());
        let mut refused = json!({"model":"m","profile":{"id":"profile-9"}});
        assert_eq!(
            pin_settings(&owner.environment, &mut refused, None)
                .unwrap_err()
                .code(),
            "profile_unknown"
        );
    }
    #[test]
    fn a_scope_applies_only_inside_its_call_and_is_restored() {
        let reference = json!({"id":"p","digest":"d"});
        assert!(current().is_null());
        scoped(&reference, || {
            assert_eq!(current(), reference);
            scoped(&Value::Null, || assert!(current().is_null()));
            assert_eq!(current(), reference);
        });
        assert!(current().is_null());
    }
}

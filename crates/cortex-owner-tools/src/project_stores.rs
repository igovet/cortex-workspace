//! Local owner administration. These operations have no ACP or MCP entry point.
use cortex_core::{
    store::{administration, migration, StoreRoot},
    CoreError, CoreResult, StoreChannel,
};
use std::ffi::OsString;
use workspace_service::native_routes::RouteEnvironment;

/// Split `--channel release|dev` from the arguments. Without it the compiled channel
/// applies; with it one build reaches the other channel's stores.
fn select_channel(args: &[OsString]) -> CoreResult<(Vec<OsString>, bool)> {
    let mut rest = Vec::new();
    let mut release = !workspace_protocol::channel::current().is_dev();
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        if arg == "--channel" {
            release = match iter.next().and_then(|v| v.to_str()) {
                Some("release") => true,
                Some("dev") => false,
                _ => return Err(CoreError::Refused("invalid_project_store_command")),
            };
        } else {
            rest.push(arg.clone());
        }
    }
    Ok((rest, release))
}

/// The user state directory in which the channel's stores and service state live.
fn channel_state(release: bool) -> CoreResult<std::path::PathBuf> {
    let state = RouteEnvironment::for_user()?.state;
    Ok(if release {
        state
    } else {
        workspace_protocol::channel::dev()
            .state_dir(&state)
            .join("state")
    })
}

pub fn run(args: &[OsString]) -> CoreResult<()> {
    let (args, release) = select_channel(args)?;
    let args = args.as_slice();
    let channel = if release {
        StoreChannel::Release
    } else {
        StoreChannel::Dev
    };
    let root = StoreRoot::new(&channel_state(release)?, channel)?;
    match args {
        [operation, project, id, confirm]
            if operation == "return-to-project" && confirm == "--confirm" =>
        {
            migration::return_to_project(
                &root.project_key(std::path::Path::new(project))?,
                id.to_str()
                    .ok_or(CoreError::Refused("project_store_not_found"))?,
                true,
            )
        }
        [operation, target, mode]
            if operation == "purge-unbound" && (mode == "--dry-run" || mode == "--confirm") =>
        {
            let dry_run = mode == "--dry-run";
            let roots: Vec<std::path::PathBuf> = if target == "--all" {
                known_projects(&root, release)?
            } else {
                vec![std::path::PathBuf::from(target)]
            };
            let mut failed = false;
            for project in roots {
                match purge_unbound(&root, &project, dry_run) {
                    Ok(line) => println!("{}", serde_json::to_string(&line)?),
                    Err(error) => {
                        failed = true;
                        println!(
                            "{}",
                            serde_json::json!({"project":project,"error":error.code(),"detail":error.to_string()})
                        );
                    }
                }
            }
            if failed {
                Err(CoreError::Refused("purge_unbound_incomplete"))
            } else {
                Ok(())
            }
        }
        [operation] if operation == "list" => {
            serde_json::to_writer_pretty(std::io::stdout().lock(), &administration::list(&root)?)?;
            println!();
            Ok(())
        }
        [operation, id, confirm]
            if (operation == "delete" || operation == "cleanup-original")
                && confirm == "--confirm" =>
        {
            let action = if operation == "delete" {
                administration::Removal::Database
            } else {
                administration::Removal::Originals
            };
            administration::remove(
                &root,
                id.to_str()
                    .ok_or(CoreError::Refused("project_store_not_found"))?,
                action,
                true,
            )
        }
        _ => Err(CoreError::Refused("invalid_project_store_command")),
    }
}

/// Delete (or count) the tasks of one project that no Workspace task is bound to. Idle for
/// an hour is required, a live process, retained checkout or unintegrated work keeps a task and is
/// reported. The file is rewritten once at the end of a confirmed run.
fn purge_unbound(
    root: &StoreRoot,
    project: &std::path::Path,
    dry_run: bool,
) -> CoreResult<serde_json::Value> {
    use cortex_core::store::UNBOUND_BATCH;
    let idle = std::time::Duration::from_secs(3600);
    let key = root.project_key(project)?;
    // A count is read-only and works while the service runs. A deletion needs the exclusive
    // access lock; while the service holds the store it is refused as `service_running`.
    let (store, mut total) = if dry_run {
        let store = cortex_core::Store::read_for_workspace_retention(key)?;
        let total = store.count_unbound_tasks(idle)?;
        (store, total)
    } else {
        let store = cortex_core::Store::open_for_workspace_retention(key).map_err(busy)?;
        let total = store
            .purge_unbound_tasks(false, UNBOUND_BATCH, idle)
            .map_err(busy)?;
        (store, total)
    };
    if !dry_run {
        let mut guard = 0;
        while total.more && guard < 100_000 {
            guard += 1;
            let next = store
                .purge_unbound_tasks(false, UNBOUND_BATCH, idle)
                .map_err(busy)?;
            total.deleted += next.deleted;
            if next.deleted == 0 {
                total.more = false;
                total.retained = next.retained;
                break;
            }
            total.more = next.more;
            total.retained = next.retained;
        }
    }
    let space = if !dry_run && total.deleted > 0 {
        match store.reclaim_space().map_err(busy) {
            Ok((before, after)) => serde_json::json!({"before_bytes":before,"after_bytes":after}),
            Err(error) => serde_json::json!({"not_reclaimed":error.code()}),
        }
    } else {
        serde_json::Value::Null
    };
    Ok(serde_json::json!({
        "project": project, "store": store.key().directory(), "dry_run": dry_run, "candidates": total.candidates,
        "deleted": total.deleted, "by_state": total.by_state,
        "workspace_bound_untouched": total.bound_untouched,
        "retained": total.retained, "space": space,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn channel_flag_is_split_from_the_arguments() {
        let args: Vec<OsString> = ["purge-unbound", "--all", "--dry-run", "--channel", "release"]
            .iter()
            .map(OsString::from)
            .collect();
        let (rest, release) = select_channel(&args).unwrap();
        assert!(release);
        assert_eq!(rest.len(), 3);
        let bad: Vec<OsString> = vec!["--channel".into(), "other".into()];
        assert!(select_channel(&bad).is_err());
    }

    #[test]
    fn registered_projects_cover_present_folders_and_skip_missing_ones() {
        let dir = std::env::temp_dir().join(format!("cortex-reg-{}", std::process::id()));
        let project = dir.join("alpha");
        std::fs::create_dir_all(&project).unwrap();
        let registry = dir.join("projects.json");
        let json = serde_json::json!([
            {"projectId":"a","canonicalRoot":project,"displayName":"alpha","activation":null},
            {"projectId":"b","canonicalRoot":dir.join("gone"),"displayName":"gone","activation":null}
        ]);
        std::fs::write(&registry, json.to_string()).unwrap();
        let state = dir.join("state");
        std::fs::create_dir_all(&state).unwrap();
        std::fs::set_permissions(&state, std::os::unix::fs::PermissionsExt::from_mode(0o700))
            .unwrap();
        let root = StoreRoot::new(&state, StoreChannel::Release).unwrap();
        assert_eq!(registered_projects(&registry, &root).unwrap(), vec![project]);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// An exclusive access lock that cannot be taken means another process, normally the
/// running Workspace service, has the store open.
fn busy(error: CoreError) -> CoreError {
    match error {
        CoreError::Refused("busy") => CoreError::Refused("service_running"),
        other => other,
    }
}

/// Every project the service knows: the registered projects of its state directory (their
/// stores sit in the checkout or, when relocated, in the XDG store root) plus every relocated
/// store whose project folder is present. Missing project folders are skipped.
fn known_projects(root: &StoreRoot, release: bool) -> CoreResult<Vec<std::path::PathBuf>> {
    let channel = if release {
        workspace_protocol::channel::release()
    } else {
        workspace_protocol::channel::dev()
    };
    let base = RouteEnvironment::for_user()?.state;
    registered_projects(&channel.state_dir(&base).join("projects.json"), root)
}

fn registered_projects(
    registry: &std::path::Path,
    root: &StoreRoot,
) -> CoreResult<Vec<std::path::PathBuf>> {
    let mut found = std::collections::BTreeSet::new();
    match std::fs::read(registry) {
        Ok(bytes) => {
            let projects: Vec<serde_json::Value> = serde_json::from_slice(&bytes)
                .map_err(|_| CoreError::Refused("invalid_registry"))?;
            for project in projects {
                if let Some(path) = project.get("canonicalRoot").and_then(|v| v.as_str()) {
                    let path = std::path::PathBuf::from(path);
                    if path.is_dir() {
                        found.insert(path);
                    }
                }
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    for store in administration::list(root)? {
        // An unavailable root cannot be verified here; the open reports the real reason.
        if !matches!(store.root_status, administration::RootStatus::Missing) {
            found.insert(store.project_root);
        }
    }
    Ok(found.into_iter().collect())
}

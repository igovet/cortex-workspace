//! Local owner administration. These operations have no ACP or MCP entry point.
use cortex_core::{
    store::{administration, migration, StoreRoot},
    CoreError, CoreResult, StoreChannel,
};
use std::ffi::OsString;
use workspace_service::native_routes::RouteEnvironment;

pub(crate) fn run(args: &[OsString]) -> CoreResult<()> {
    let channel = if workspace_protocol::channel::current().is_dev() {
        StoreChannel::Dev
    } else {
        StoreChannel::Release
    };
    let environment = cortex_acp::startup::channel_environment(RouteEnvironment::for_user()?);
    let root = StoreRoot::new(&environment.state, channel)?;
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
                administration::list(&root)?
                    .into_iter()
                    .filter(|s| matches!(s.root_status, administration::RootStatus::Present))
                    .map(|s| s.project_root)
                    .collect()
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
                            serde_json::json!({"project":project,"error":error.code()})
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
    let store = cortex_core::Store::open_for_workspace_retention(root.project_key(project)?)?;
    let mut total = store.purge_unbound_tasks(dry_run, UNBOUND_BATCH, idle)?;
    if !dry_run {
        let mut guard = 0;
        while total.more && guard < 100_000 {
            guard += 1;
            let next = store.purge_unbound_tasks(false, UNBOUND_BATCH, idle)?;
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
        match store.reclaim_space() {
            Ok((before, after)) => serde_json::json!({"before_bytes":before,"after_bytes":after}),
            Err(error) => serde_json::json!({"not_reclaimed":error.code()}),
        }
    } else {
        serde_json::Value::Null
    };
    Ok(serde_json::json!({
        "project": project, "dry_run": dry_run, "candidates": total.candidates,
        "deleted": total.deleted, "by_state": total.by_state,
        "workspace_bound_untouched": total.bound_untouched,
        "retained": total.retained, "space": space,
    }))
}

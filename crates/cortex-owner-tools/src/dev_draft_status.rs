//! Independent, read-only evidence for a draft in a disposable Dev web run.

use cortex_core::{store::StoreRoot, CoreError, CoreResult, OpenMode, Store, StoreChannel};
use serde_json::json;
use std::{
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
};

const ISOLATION: CoreError = CoreError::Refused("isolated_dev_store_required");

pub fn run(argv: &[String]) -> (String, i32) {
    let [project, task] = argv else {
        return (
            "usage: cortex-owner-tools dev-draft-status PROJECT_ROOT TASK_ID\n".into(),
            2,
        );
    };
    match verify(project, task) {
        Ok(()) => (
            format!(
                "{}\n",
                json!({"taskId": task, "state": "draft", "committed": true})
            ),
            0,
        ),
        Err(error) => (format!("{}\n", json!({"error": error.code()})), 1),
    }
}

fn verify(project: &str, task: &str) -> CoreResult<()> {
    if !task.strip_prefix("wt_").is_some_and(|id| {
        id.len() == 32 && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    }) {
        return Err(CoreError::Refused("invalid_task"));
    }
    let scratch = std::env::var_os("WEBDEV_SCRATCH")
        .map(PathBuf::from)
        .ok_or(ISOLATION)?;
    let state = std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .ok_or(ISOLATION)?;
    if state != scratch.join("state") {
        return Err(ISOLATION);
    }
    private_directory(&scratch)?;
    private_directory(&state)?;

    let project_root = Path::new(project);
    if !project_root.is_absolute() || project_root.canonicalize()? != project_root {
        return Err(CoreError::Refused("invalid_project"));
    }
    let state = workspace_protocol::channel::dev()
        .state_dir(&state)
        .join("state");
    let key = StoreRoot::new(&state, StoreChannel::Dev)?.project_key(project_root)?;
    if key.root() != project_root || key.checkout_root() != project_root {
        return Err(ISOLATION);
    }
    let expected = key.home_directory().ok_or(ISOLATION)?;
    if key.clone().resolve_existing()?.directory() != expected {
        return Err(ISOLATION);
    }
    if cortex_core::store::owner_commands::verify_file_draft(key.clone(), &expected, task)? {
        return Ok(());
    }
    let store = Store::open_waiting(key, OpenMode::LiveReadOnly)?;
    if store.key().directory() != expected {
        return Err(ISOLATION);
    }
    verify_committed_draft(&store, project, task)
}

fn private_directory(path: &Path) -> CoreResult<()> {
    let metadata = path.symlink_metadata()?;
    // SAFETY: geteuid takes no arguments and returns the process identity.
    let uid = unsafe { libc::geteuid() };
    if !path.is_absolute()
        || path.canonicalize()? != path
        || !metadata.is_dir()
        || metadata.uid() != uid
        || metadata.mode() & 0o077 != 0
    {
        return Err(ISOLATION);
    }
    Ok(())
}

fn verify_committed_draft(store: &Store, checkout: &str, task: &str) -> CoreResult<()> {
    // Holding the reader pin across the SQL snapshot avoids losing a pending
    // command while its receipt is handed over to the materialized task row.
    let _pin = cortex_core::store::owner_commands::pin(store)?;
    store.read(|db| {
        let mut registration = db.prepare(
            "SELECT project_id,activated_by FROM workspace_projects WHERE project_root=? LIMIT 2",
        )?;
        let rows = registration
            .query_map([checkout], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        let [(project, actor)] = rows.as_slice() else {
            return Err(CoreError::Refused("project_binding_unobserved"));
        };
        let materialized: i64 = db.query_row(
            "SELECT COALESCE((SELECT CASE WHEN execution_id IS NULL THEN 1 ELSE 2 END
             FROM workspace_tasks WHERE project_id=? AND task_id=?), 0)",
            (project, task),
            |row| row.get(0),
        )?;
        if materialized == 2 {
            return Err(CoreError::Refused("not_a_draft"));
        }
        if materialized == 1
            || cortex_core::projections::pending_board_drafts(db, project, actor, checkout)?
                .iter()
                .any(|draft| draft.id() == task)
        {
            return Ok(());
        }
        Err(CoreError::Refused("draft_not_observed"))
    })
}

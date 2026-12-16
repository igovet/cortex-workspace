//! Task branch labels are read-only observations, separate from checkout control.
use super::git::Git;
use cortex_core::{CoreError, CoreResult};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

pub(crate) type Branches = BTreeMap<PathBuf, String>;

pub(crate) async fn observe_for_service(root: &Path, config: &crate::Config) -> Branches {
    observe(root, &mut Git::for_service(config)).await
}

/// One bounded Git read per project, without reading files or asking every
/// task's checkout to run a separate status command.
pub(crate) async fn observe(root: &Path, git: &mut Git) -> Branches {
    if !root.join(".git").exists() {
        return Branches::new();
    }
    let Ok(project) = super::context::key(root) else {
        return Branches::new();
    };
    git.trees(root)
        .await
        .unwrap_or_default()
        .into_iter()
        .filter_map(|tree| {
            let path = PathBuf::from(tree["path"].as_str()?);
            let branch = tree["branch"].as_str().filter(|name| !name.is_empty())?;
            if tree["prunable"] == true
                || !path.join(".git").exists()
                || !super::context::key(&path)
                    .is_ok_and(|key| key.root() == project.root() && key.checkout_root() == path)
            {
                return None;
            }
            Some((path, branch.to_owned()))
        })
        .collect()
}

fn label<'a>(
    branches: &'a Branches,
    root: &Path,
    workspace: Option<&Path>,
    kind: Option<&str>,
) -> Option<&'a str> {
    let path = workspace.or_else(|| (kind == Some("main")).then_some(root))?;
    branches.get(path).map(String::as_str)
}

pub(super) fn project_draft(
    record: &mut Value,
    branches: &Branches,
    root: &Path,
    checkout: &Value,
) {
    record["checkoutBranch"] = json!(label(branches, root, None, checkout["kind"].as_str()));
    record["checkoutBranchSelection"] = json!(checkout["existingBranch"].as_str());
}

fn accepted_branch<'a>(record: &'a Value, checkout: Option<&str>) -> Option<&'a str> {
    let source = &record["acceptance"]["commitSource"];
    (checkout.map_or_else(
        || source["checkoutId"].is_null(),
        |id| source["checkoutId"] == id,
    ) && source["head"].as_str().is_some_and(|head| !head.is_empty()))
    .then(|| source["branch"].as_str())
    .flatten()
    .filter(|name| !name.is_empty())
}

fn historical_branch(
    db: &rusqlite::Connection,
    project: &str,
    task: &str,
    root: &Path,
    workspace: Option<&Path>,
    kind: Option<&str>,
    record: &Value,
) -> Option<String> {
    project_historical_branch(root, workspace, kind, record, || {
        cortex_core::workspace::worktrees::owned_on(db, project, task).ok()?
    })
}

fn project_historical_branch(
    root: &Path,
    workspace: Option<&Path>,
    kind: Option<&str>,
    record: &Value,
    owned: impl FnOnce() -> Option<cortex_core::workspace::worktrees::Worktree>,
) -> Option<String> {
    if kind == Some("worktree") || workspace.is_some_and(|path| path != root) {
        let binding = owned()?;
        return Some(
            accepted_branch(record, Some(&binding.id))
                .unwrap_or(&binding.branch)
                .to_owned(),
        );
    }
    // A recorded Workspace commit is allowed only on the task's own branch.
    // Other integration targets identify the destination rather than the task's checkout.
    let integration = &record["integration"];
    if integration["method"] == "commit"
        && integration["sourceHead"]
            .as_str()
            .is_some_and(|head| !head.is_empty())
    {
        if let Some(name) = integration["targetBranch"]
            .as_str()
            .filter(|name| !name.is_empty())
        {
            return Some(name.to_owned());
        }
    }
    accepted_branch(record, None).map(str::to_owned)
}

pub(super) fn project_file_card(
    card: &Value,
    record: &mut Value,
    branches: &Branches,
    root: &Path,
    workspace: Option<&Path>,
    owned: impl FnOnce() -> Option<cortex_core::workspace::worktrees::Worktree>,
) {
    if record.is_null() {
        *record = json!({});
    }
    if !record.is_object() {
        return;
    }
    let checkout = &card["draft_options"]["checkout"];
    if card["execution_id"].is_null() {
        project_draft(record, branches, root, checkout);
        return;
    }
    let kind = checkout["kind"].as_str();
    let historical = matches!(
        card["state"].as_str(),
        Some("COMPLETED" | "FAILED" | "CANCELLED")
    ) || !record["archive"].is_null()
        || matches!(record["status"].as_str(), Some("done" | "closed_unverified"));
    let name = if historical {
        project_historical_branch(root, workspace, kind, record, owned)
    } else {
        label(branches, root, workspace, kind).map(str::to_owned)
    };
    record["checkoutBranch"] = json!(name);
    record["checkoutBranchSelection"] = Value::Null;
}

pub(crate) fn project_on(
    db: &rusqlite::Connection,
    project: &str,
    root: &Path,
    product: &mut Value,
    branches: &Branches,
    scope: Option<&str>,
) -> CoreResult<()> {
    let filter = super::task_scope_sql(scope, 4);
    let mut query = db.prepare(&format!(
        "SELECT t.task_id,w.workspace_root,json_extract(o.options_json,'$.checkout.kind'),
                json_extract(o.options_json,'$.checkout.existingBranch'),t.execution_id IS NOT NULL,r.state
         FROM workspace_tasks t
         JOIN workspace_projects p USING(project_id)
         LEFT JOIN workspace_task_options o USING(task_id)
         LEFT JOIN workspace_executions e ON e.task_id=t.task_id AND e.execution_id=t.execution_id
         LEFT JOIN task_workspaces w ON w.task_id=e.runtime_task_id
         LEFT JOIN runtime_tasks r ON r.task_id=e.runtime_task_id
         WHERE t.project_id=? AND p.project_root=? AND p.activated_by=?
         {filter} ORDER BY t.sequence LIMIT 10001"
    ))?;
    let rows = query.query_map((project, root.to_str(), crate::actor(), scope), |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, Option<String>>(1)?,
            row.get::<_, Option<String>>(2)?,
            row.get::<_, Option<String>>(3)?,
            row.get::<_, bool>(4)?,
            row.get::<_, Option<String>>(5)?,
        ))
    })?;
    for (index, row) in rows.enumerate() {
        if index == 10000 {
            return Err(CoreError::Refused("machine_reply_too_large"));
        }
        let (task, workspace, kind, selected, started, state) = row?;
        let record = &mut product["tasks"][&task];
        if record.is_null() {
            *record = json!({});
        }
        let workspace = workspace.as_deref().map(Path::new);
        let kind = kind.as_deref();
        let historical = started
            && (matches!(state.as_deref(), Some("COMPLETED" | "FAILED" | "CANCELLED"))
                || !record["archive"].is_null()
                || matches!(
                    record["status"].as_str(),
                    Some("done" | "closed_unverified")
                ));
        let name = if historical {
            historical_branch(db, project, &task, root, workspace, kind, record)
        } else {
            label(branches, root, workspace, kind).map(str::to_owned)
        };
        let selection = (!started).then_some(selected).flatten();
        if let Some(record) = record.as_object_mut() {
            record.insert("checkoutBranch".to_owned(), json!(name));
            record.insert("checkoutBranchSelection".to_owned(), json!(selection));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    fn git(folder: &Path, args: &[&str]) {
        let out = Command::new("git")
            .current_dir(folder)
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    struct Scratch(PathBuf);
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[tokio::test]
    async fn observes_exact_task_checkout_and_omits_unavailable_branches() {
        let scratch = Scratch(std::env::temp_dir().join(format!(
            "cw-task-branches-{}",
            super::super::settings::unique()
        )));
        std::fs::create_dir(&scratch.0).unwrap();
        let base = scratch.0.canonicalize().unwrap();
        let root = base.join("project");
        let linked = base.join("linked");
        std::fs::create_dir(&root).unwrap();
        git(&root, &["init", "-b", "project-head"]);
        git(
            &root,
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.invalid",
                "commit",
                "--allow-empty",
                "-m",
                "initial",
            ],
        );
        git(
            &root,
            &[
                "worktree",
                "add",
                "-b",
                "first-task-head",
                linked.to_str().unwrap(),
            ],
        );
        git(&linked, &["branch", "-m", "current-task-head"]);
        git(&root, &["branch", "dev"]);

        let branches = observe(&root, &mut Git::new()).await;
        assert_eq!(
            label(&branches, &root, None, Some("main")),
            Some("project-head")
        );
        assert_eq!(
            label(&branches, &root, Some(&linked), Some("main")),
            Some("current-task-head")
        );
        assert_eq!(label(&branches, &root, None, Some("worktree")), None);
        assert_eq!(label(&branches, &root, None, None), None);
        assert_eq!(label(&branches, &root, Some(&base), Some("main")), None);

        let key = cortex_core::ProjectKey::new(&root, cortex_core::StoreChannel::Release).unwrap();
        let store = cortex_core::Store::open(key, cortex_core::OpenMode::Initialize).unwrap();
        store.write(|db| {
            let folder = root.to_str().unwrap();
            db.execute("INSERT INTO workspace_projects VALUES ('project',?1,?2,'now',1)", (folder, crate::actor()))?;
            db.execute_batch(
                "INSERT INTO workspace_tasks(task_id,project_id,description,execution_id,created_at)
                   VALUES ('draft','project','Draft',NULL,'now'),('task','project','Running','execution','now');
                 INSERT INTO workspace_task_options VALUES
                   ('draft','{\"checkout\":{\"kind\":\"main\"}}'),
                   ('task','{\"checkout\":{\"kind\":\"worktree\"}}');
                 INSERT INTO workspace_executions VALUES ('execution','task','runtime','session',1,1,'now');",
            )?;
            db.execute("INSERT INTO tasks VALUES ('runtime',?1,'now')", [folder])?;
            db.execute("INSERT INTO task_workspaces VALUES ('runtime',?1,'now')", [linked.to_str()])?;
            Ok(())
        }).unwrap();
        let mut product = json!({"tasks":{}});
        store
            .read(|db| project_on(db, "project", &root, &mut product, &branches, None))
            .unwrap();
        assert_eq!(product["tasks"]["draft"]["checkoutBranch"], "project-head");
        assert_eq!(
            product["tasks"]["task"]["checkoutBranch"],
            "current-task-head"
        );

        git(&linked, &["switch", "--detach"]);
        let branches = observe(&root, &mut Git::new()).await;
        assert_eq!(
            label(&branches, &root, Some(&linked), Some("worktree")),
            None
        );
        store
            .read(|db| {
                project_on(
                    db,
                    "project",
                    &root,
                    &mut product,
                    &branches,
                    Some("[\"task\"]"),
                )
            })
            .unwrap();
        assert_eq!(product["tasks"]["draft"]["checkoutBranch"], "project-head");
        assert!(product["tasks"]["task"]["checkoutBranch"].is_null());
        assert!(observe(&base, &mut Git::new()).await.is_empty());

        store.write(|db| {
            let folder = root.to_str().unwrap();
            db.execute("INSERT INTO tasks VALUES ('completed-project',?1,'now')", [folder])?;
            db.execute_batch(
                r#"INSERT INTO workspace_tasks(task_id,project_id,description,execution_id,created_at)
                   VALUES ('selected','project','Selected',NULL,'now'),('history','project','Archived','old-execution','now');
                 INSERT INTO workspace_task_options VALUES
                   ('selected','{"checkout":{"kind":"worktree","existingBranch":"dev"}}'),
                   ('history','{"checkout":{"kind":"main"}}');
                 INSERT INTO workspace_executions VALUES ('old-execution','history','completed-project','old-session',1,1,'now');
                 INSERT INTO runtime_tasks(task_id,state,goal,created_at,updated_at)
                   VALUES ('completed-project','COMPLETED','Goal','now','now');"#,
            )?;
            Ok(())
        }).unwrap();
        git(&root, &["switch", "-c", "staging"]);
        let branches = observe(&root, &mut Git::new()).await;
        store
            .read(|db| project_on(db, "project", &root, &mut product, &branches, None))
            .unwrap();
        assert_eq!(product["tasks"]["draft"]["checkoutBranch"], "staging");
        assert!(product["tasks"]["history"]["checkoutBranch"].is_null());
        assert_eq!(
            product["tasks"]["selected"]["checkoutBranchSelection"],
            "dev"
        );
        assert!(product["tasks"]["selected"]["checkoutBranch"].is_null());
        product["tasks"]["history"]["acceptance"]["commitSource"] =
            json!({"head":"fixture-head","branch":"project-head"});
        store
            .read(|db| project_on(db, "project", &root, &mut product, &branches, None))
            .unwrap();
        assert_eq!(
            product["tasks"]["history"]["checkoutBranch"],
            "project-head"
        );

        let managed = base.join("managed");
        std::fs::create_dir(&managed).unwrap();
        let started = cortex_core::workspace::start_native_worktree(
            &store,
            "project",
            &crate::actor(),
            &json!({
                "protocol":{"major":1,"minor":8}, "operation":"tasks.start",
                "projectId":"project", "actorId":crate::actor(),
                "target":"selected", "requestId":"start-selected", "expectedVersion":"1",
                "ownerEpoch":null, "payload":{},
            }),
            &managed,
        )
        .unwrap();
        let runtime = started["task"].as_str().unwrap();
        let binding = store
            .read(|db| cortex_core::workspace::worktrees::owned_on(db, "project", "selected"))
            .unwrap()
            .unwrap();
        assert_eq!(binding.branch, "dev");
        store
            .write(|db| {
                db.execute(
                    "UPDATE runtime_tasks SET state='COMPLETED' WHERE task_id=?1",
                    [runtime],
                )?;
                Ok(())
            })
            .unwrap();
        git(
            &root,
            &["worktree", "remove", binding.path.to_str().unwrap()],
        );
        let branches = observe(&root, &mut Git::new()).await;
        store
            .read(|db| project_on(db, "project", &root, &mut product, &branches, None))
            .unwrap();
        assert_eq!(product["tasks"]["selected"]["checkoutBranch"], "dev");
        assert!(product["tasks"]["selected"]["checkoutBranchSelection"].is_null());
    }
}

//! In-process machine operations. Core validates all authoritative project-store access.
use super::{context, files, git, product as private_product, settings};
use serde_json::{json, Value};
use std::{
    io,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

pub const RESERVED: &[&str] = &[
    ".git",
    ".cortex",
    ".cortex-dev",
    ".cortex-dev-owner.json",
    ".cortex-workspace-dev.json",
    ".cortex-workspace.json",
];
pub const FRAME_BUDGET: usize = workspace_protocol::FRAME_BYTES - 65536;
#[derive(Debug)]
pub struct Refused {
    pub code: &'static str,
    pub message: String,
    /// Structured refusal details. The machine envelope publishes only the
    /// explicitly allowed holderTaskId for a Code lease refusal.
    pub detail: Option<Box<Value>>,
}
impl Refused {
    /// The same refusal with management-API details merged into its detail.
    pub fn with(mut self, detail: Value) -> Self {
        let mut merged = self.detail.map_or_else(|| json!({}), |d| *d);
        for (key, value) in detail.as_object().into_iter().flatten() {
            merged[key] = value.clone();
        }
        self.detail = Some(Box::new(merged));
        self
    }
}
pub type Result<T> = std::result::Result<T, Refused>;
impl From<io::Error> for Refused {
    fn from(error: io::Error) -> Self {
        // A folder the owner can fix is named with what is wrong, not hidden behind a generic failure.
        if let Some(folder) = crate::local::UnsafePrivateDirectory::of(&error) {
            return refuse("private_directory_unsafe", folder.owner_message());
        }
        refuse("machine_tool_failed", "Filesystem operation failed.")
    }
}
pub fn refuse(code: &'static str, message: impl Into<String>) -> Refused {
    Refused {
        code,
        message: message.into(),
        detail: None,
    }
}
/// Python truthiness of one JSON value.
pub fn python_truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::String(s) => !s.is_empty(),
        Value::Number(n) => n.as_f64() != Some(0.0),
        Value::Array(a) => !a.is_empty(),
        Value::Object(m) => !m.is_empty(),
    }
}
/// Private marker for the retained helper's uncaught `AttributeError`, which it
/// raised for `params.get` on truthy non-object params (`params or {}`). It
/// printed no JSON, so the socket answers the ordinary `machine_tool_failed` RPC error.
pub const UNCAUGHT_ATTRIBUTE_ERROR: &str = "UncaughtAttributeError";
pub fn object_params(p: &Value) -> Result<()> {
    if python_truthy(p) && !p.is_object() {
        return Err(refuse("machine_tool_failed", UNCAUGHT_ATTRIBUTE_ERROR));
    }
    Ok(())
}
/// Python `repr` of a scalar the JSON parser keeps exact: `None`, booleans,
/// integers and ASCII strings. Floats (whose literal form the parser loses) and
/// non-ASCII text (whose escaping needs Unicode printability) return `None`.
pub fn python_scalar_repr(v: &Value) -> Option<String> {
    match v {
        Value::Null => Some("None".into()),
        Value::Bool(true) => Some("True".into()),
        Value::Bool(false) => Some("False".into()),
        Value::Number(n) if n.is_i64() || n.is_u64() => Some(n.to_string()),
        Value::String(s) if s.is_ascii() => {
            let quote = if s.contains('\'') && !s.contains('"') {
                '"'
            } else {
                '\''
            };
            let mut out = String::from(quote);
            for c in s.chars() {
                match c {
                    '\\' => out.push_str("\\\\"),
                    '\t' => out.push_str("\\t"),
                    '\n' => out.push_str("\\n"),
                    '\r' => out.push_str("\\r"),
                    c if c == quote => {
                        out.push('\\');
                        out.push(c);
                    }
                    c if (c as u32) < 0x20 || c as u32 == 0x7f => {
                        out.push_str(&format!("\\x{:02x}", c as u32))
                    }
                    c => out.push(c),
                }
            }
            out.push(quote);
            Some(out)
        }
        _ => None,
    }
}
pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}
pub fn string<'a>(p: &'a Value, key: &str) -> Result<&'a str> {
    p[key]
        .as_str()
        .ok_or_else(|| refuse("invalid_request", "Required text is missing."))
}
pub fn relative(file: &str) -> Result<&str> {
    if file.is_empty()
        || file.len() > 4096
        || file.starts_with('/')
        || file.contains(['\0', '\\'])
        || file
            .split('/')
            .any(|p| p.is_empty() || p == "." || p == "..")
        || RESERVED.contains(&file.split('/').next().unwrap_or(""))
    {
        return Err(refuse(
            "invalid_path",
            "That path is not inside this checkout.",
        ));
    }
    Ok(file)
}
pub fn product_path(state: &Path, project: &str) -> Result<PathBuf> {
    if project.is_empty()
        || project.len() > 128
        || !project
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_:.-".contains(&b))
    {
        return Err(refuse("invalid_project", "Unknown project."));
    }
    Ok(state.join("product").join(format!("{project}.json")))
}
fn saved_product(state: &Path, project: &str) -> Result<Value> {
    let mut saved = settings::read_json(&product_path(state, project)?, json!({}))?;
    super::sprint_materialize::resolve_publication(project, &mut saved)?;
    Ok(saved)
}

pub fn product(state: &Path, project: &str) -> Result<Value> {
    normalize_product(state, project, saved_product(state, project)?)
}

pub(crate) mod board_snapshot {
    use super::*;
    use cortex_core::projections::FileCardFacts;
    use cortex_core::{lifecycle::release_qualification, CoreError, CoreResult, ProjectKey, Store};
    use std::{collections::BTreeMap, fs::File};

    type Sources = BTreeMap<String, (PathBuf, Option<String>)>;

    fn checkout(
        db: &rusqlite::Connection,
        key: &ProjectKey,
        project: &str,
        execution: &str,
    ) -> Option<PathBuf> {
        let binding = cortex_core::workspace::worktrees::desktop_checkout_on(
            db,
            key,
            project,
            None,
            Some(execution),
        )
        .ok()?;
        Some(
            binding
                .and_then(|checkout| checkout.worktree)
                .map_or_else(|| key.checkout_root().to_owned(), |worktree| worktree.path),
        )
    }

    /// The folder observation is presentation evidence. Gather it before the
    /// SQLite transaction and use it only if the checkout still binds to it.
    pub(crate) fn release_folders(
        store: &Store,
        project: &str,
    ) -> CoreResult<Vec<(String, PathBuf)>> {
        store.read(|db| {
            let rows = super::super::task_facts::release_board_rows(db, project)?;
            Ok(rows
                .into_iter()
                .filter_map(|(_, execution, _)| {
                    let folder = checkout(db, store.key(), project, &execution)?;
                    Some((execution, folder))
                })
                .collect())
        })
    }

    pub(crate) async fn observations(folders: Vec<(String, PathBuf)>) -> Sources {
        let mut digests: BTreeMap<PathBuf, Option<String>> = BTreeMap::new();
        let mut sources = BTreeMap::new();
        for (execution, folder) in folders {
            let digest = if let Some(value) = digests.get(&folder) {
                value
            } else {
                let value = super::super::task_facts::presented_observation(&folder).await;
                digests.entry(folder.clone()).or_insert(value)
            };
            sources.insert(execution, (folder, digest.clone()));
        }
        sources
    }

    fn event_payload(event: &Value) -> CoreResult<Value> {
        Ok(serde_json::from_str(
            event["payload_json"]
                .as_str()
                .ok_or(CoreError::Refused("unsupported_storage"))?,
        )?)
    }

    fn id(event: &Value) -> Option<i64> {
        event["id"].as_i64()
    }

    fn selected_event<'a>(
        facts: &'a FileCardFacts,
        task: &str,
        keys: &[&str],
    ) -> Option<&'a Value> {
        facts
            .rows("runtime_events", task)
            .filter(|row| row["type"].as_str().is_some_and(|kind| keys.contains(&kind)))
            .max_by_key(|event| id(event))
    }

    fn workspace_path<'a>(facts: &'a FileCardFacts, task: &str) -> Option<&'a Path> {
        facts
            .rows("task_workspaces", task)
            .next()
            .and_then(|row| row["workspace_root"].as_str())
            .map(Path::new)
    }

    fn worktree_plan(
        facts: &FileCardFacts,
        task: &str,
        start: &Value,
    ) -> CoreResult<Option<(Value, Value)>> {
        if start["state"] != "bound" || start["intent_version"] != 1 {
            return Ok(None);
        }
        let mut rework = None;
        for event in facts.rows("runtime_events", task).rev() {
            if event["type"] != "TASK_REOPENED" {
                continue;
            }
            let mut payload = event_payload(event)?;
            if payload["origin"] == "owner_rework" && payload["worktree"].is_object() {
                rework = Some((payload["worktree"].take(), payload["worktreeWitness"].take()));
                break;
            }
        }
        let (plan, witness) = match rework {
            Some(values) => values,
            None => {
                let parse = |field: &str| {
                    let raw = start[field]
                        .as_str()
                        .ok_or(CoreError::Refused("worktree_binding_invalid"))?;
                    Ok::<Value, CoreError>(serde_json::from_str(raw)?)
                };
                (parse("plan_json")?, parse("witness_json")?)
            }
        };
        if workspace_path(facts, task) != plan["path"].as_str().map(Path::new) {
            return Err(CoreError::Refused("worktree_binding_invalid"));
        }
        Ok(Some((plan, witness)))
    }

    fn file_owned_worktree(
        facts: &FileCardFacts,
        task: &str,
    ) -> Option<cortex_core::workspace::worktrees::Worktree> {
        let start = facts.rows("native_worktree_starts", task).next()?;
        let (plan, witness) = worktree_plan(facts, task, start).ok()??;
        cortex_core::workspace::worktrees::recorded_worktree_json(&plan, &witness).ok()
    }

    fn file_checkout(
        facts: &FileCardFacts,
        row: &Value,
        task: &str,
        root: &Path,
    ) -> Option<PathBuf> {
        if row["project_root"].as_str().map(Path::new) != Some(root)
            || row["owner_epoch"].as_i64().is_none()
            || row["owner_epoch"] != row["execution_epoch"]
            || facts.rows("pending_deletions", task).next().is_some()
        {
            return None;
        }
        let Some(start) = facts.rows("native_worktree_starts", task).next() else {
            return Some(root.to_owned());
        };
        let Some((plan, witness)) = worktree_plan(facts, task, start).ok()? else {
            return workspace_path(facts, task)
                .is_none_or(|workspace| workspace == root)
                .then(|| root.to_owned());
        };
        if !start["close_cleanup"].is_null() {
            let cleanup: Value = serde_json::from_str(start["close_cleanup"].as_str()?).ok()?;
            if cleanup["status"] != "retained" || cleanup["afterMerge"] != true {
                return None;
            }
        }
        cortex_core::workspace::worktrees::verify_recorded_json(root, &plan, &witness).ok()
    }

    fn file_release(
        row: &Value,
        facts: &FileCardFacts,
        record: &mut Value,
        source: Option<&str>,
    ) -> CoreResult<()> {
        let Some(task) = row["runtime_task_id"].as_str() else {
            if row["execution_id"].is_null() {
                if let Ok(policy) = serde_json::from_value::<release_qualification::Policy>(
                    row["draft_options"]["release"].clone(),
                ) {
                    record["releaseQualification"] = release_qualification::draft_status(policy);
                }
            }
            return Ok(());
        };
        let Some(event) = selected_event(facts, task, &["RELEASE_QUALIFICATION_REQUIRED"]) else {
            return Ok(());
        };
        let policy = serde_json::from_value(event_payload(event)?)?;
        let run = selected_event(facts, task, &["RELEASE_QUALIFICATION_OBSERVED"])
            .map(event_payload)
            .transpose()?;
        let context = selected_event(
            facts,
            task,
            &[
                "PLAN_ACCEPTED",
                "TASK_REOPENED",
                "TASK_OWNER_REACQUIRED",
                "OWNER_TASK_RESOLVED",
                "USER_FORCE_FINISHED",
            ],
        )
        .and_then(id)
        .unwrap_or_default();
        let revision = row["revision"]
            .as_i64()
            .ok_or(CoreError::Refused("unsupported_storage"))?;
        record["releaseQualification"] = json!(release_qualification::status_from_facts(
            Some(policy),
            run,
            selected_event(facts, task, &["RELEASE_QUALIFICATION_STARTED"]).and_then(id),
            revision,
            row["owner_epoch"].as_i64(),
            context,
            source,
        )?);
        Ok(())
    }

    pub(crate) struct SavedProduct {
        path: PathBuf,
        file: Option<File>,
        value: Value,
    }

    impl SavedProduct {
        pub(crate) fn read(state: &Path, project: &str) -> CoreResult<Self> {
            let path = product_path(state, project).map_err(|e| CoreError::Refused(e.code))?;
            let (value, file) = settings::read_json_snapshot(&path, json!({}))
                .map_err(|e| CoreError::Refused(e.code))?;
            Ok(Self { path, file, value })
        }

        pub(crate) fn check_current(&self) -> CoreResult<()> {
            if settings::json_snapshot_is_current(&self.path, self.file.as_ref())
                .map_err(|e| CoreError::Refused(e.code))?
            {
                Ok(())
            } else {
                Err(CoreError::Refused("snapshot_expired"))
            }
        }

        pub(crate) fn file(
            mut self,
            rows: &[Value],
            pending: &[cortex_core::projections::PendingBoardDraft],
            facts: &FileCardFacts,
            root: &Path,
            state: &Path,
            project: &str,
            branches: &super::super::task_branches::Branches,
        ) -> CoreResult<Option<Value>> {
            use super::super::{sprint_materialize, task_branches, task_rework};
            let root_text = root
                .to_str()
                .ok_or(CoreError::Refused("invalid_project"))?;
            if !self.value.is_object() {
                return Err(CoreError::Refused("state_unreadable"));
            }
            sprint_materialize::resolve_file_publication(
                root_text,
                &crate::actor(),
                &mut self.value,
                || facts.rows("workspace_requests", project).collect(),
                |task| facts.task_project(task),
                |task| {
                    rows.iter()
                        .find(|row| row["task_id"] == task)
                        .and_then(|row| row["version"].as_i64())
                },
                project,
            )?;
            let mut product = normalize_product_with_migration(state, project, self.value, false)
                .map_err(|e| CoreError::Refused(e.code))?;
            if !product["tasks"].is_object() || !product["sprints"].is_array() {
                return Err(CoreError::Refused("state_unreadable"));
            }
            task_rework::project_file_board(
                rows,
                facts,
                root_text,
                project,
                &mut product,
                |task| file_owned_worktree(facts, task),
            )?;
            crate::native_owner_controls::project_board_owner_fields_file(rows, facts, &mut product)?;
            let mut folders = Vec::new();
            for row in rows {
                let task = row["task_id"]
                    .as_str()
                    .ok_or(CoreError::Refused("unsupported_storage"))?;
                let runtime = row["runtime_task_id"].as_str();
                let record = &mut product["tasks"][task];
                let options = &row["draft_options"];
                if options["ambiguous"] == true
                    || (!options["checkout"]["kind"].is_null()
                        && !options["checkout"]["kind"].is_string())
                    || (!options["checkout"]["existingBranch"].is_null()
                        && !options["checkout"]["existingBranch"].is_string())
                {
                    return Err(CoreError::Refused("unsupported_storage"));
                }
                task_branches::project_file_card(
                    row,
                    record,
                    branches,
                    root,
                    runtime.and_then(|task| workspace_path(facts, task)),
                    || file_owned_worktree(facts, runtime?),
                );
                if let Some((execution, runtime)) = row["execution_id"].as_str().zip(runtime) {
                    if selected_event(facts, runtime, &["RELEASE_QUALIFICATION_REQUIRED"]).is_some() {
                        if let Some(folder) = file_checkout(facts, row, runtime, root) {
                            folders.push((execution.to_owned(), folder));
                        }
                    }
                }
            }
            let sources = if folders.is_empty() {
                Sources::new()
            } else {
                tokio::runtime::Handle::current().block_on(observations(folders))
            };
            for row in rows {
                let task = row["task_id"]
                    .as_str()
                    .ok_or(CoreError::Refused("unsupported_storage"))?;
                let source = row["execution_id"]
                    .as_str()
                    .and_then(|execution| sources.get(execution))
                    .and_then(|(folder, digest)| {
                        let runtime = row["runtime_task_id"].as_str()?;
                        (file_checkout(facts, row, runtime, root).as_ref() == Some(folder))
                            .then_some(digest.as_deref())
                            .flatten()
                    });
                if let Some(record) = product["tasks"].get_mut(task) {
                    file_release(row, facts, record, source)?;
                }
            }
            super::project_pending_drafts(&mut product, pending, branches, root);
            Ok(Some(board_product(product)))
        }

        pub(crate) fn drafts(
            self,
            rows: &[Value],
            pending: &[cortex_core::projections::PendingBoardDraft],
            root: &Path,
            state: &Path,
            project: &str,
            branches: &super::super::task_branches::Branches,
        ) -> CoreResult<Option<Value>> {
            if !self.value.is_object() || self.value.get("sprintMaterializationInFlight").is_some()
            {
                return Ok(None);
            }
            if !settings::json_snapshot_is_current(&self.path, self.file.as_ref())
                .map_err(|e| CoreError::Refused(e.code))?
            {
                return Err(CoreError::Refused("snapshot_expired"));
            }
            let mut product = normalize_product(state, project, self.value)
                .map_err(|e| CoreError::Refused(e.code))?;
            if !product["tasks"].is_object() || !product["sprints"].is_array() {
                return Ok(None);
            }
            for row in rows {
                let task = row["task_id"]
                    .as_str()
                    .ok_or(CoreError::Refused("unsupported_storage"))?;
                let record = &mut product["tasks"][task];
                let options = &row["draft_options"];
                if (!record.is_null() && !record.is_object())
                    || record["archive"].is_object()
                    || !record["reworkEvent"].is_null()
                    || matches!(
                        record["status"].as_str(),
                        Some("done" | "closed_unverified")
                    )
                    || options["ambiguous"] == true
                    || (!options["title"].is_null() && !options["title"].is_string())
                    || (!options["checkout"]["kind"].is_null()
                        && !options["checkout"]["kind"].is_string())
                    || (!options["checkout"]["existingBranch"].is_null()
                        && !options["checkout"]["existingBranch"].is_string())
                {
                    return Ok(None);
                }
                if record.is_null() {
                    *record = json!({});
                }
                if options["settingsPresent"] == true {
                    record["settings"] = options["settings"].clone();
                }
                if options["settingsPresent"] == true || options["title"].is_string() {
                    if let Some(settings) = record["settings"].as_object_mut() {
                        settings.entry("model").or_insert_with(|| json!(""));
                        settings.entry("effort").or_insert_with(|| json!(""));
                    }
                }
                if let Some(title) = options["title"].as_str() {
                    record["title"] = json!(title);
                    record["titleState"] = json!("user");
                }
                super::super::task_branches::project_draft(
                    record,
                    branches,
                    root,
                    &options["checkout"],
                );
                if let Ok(policy) = serde_json::from_value::<release_qualification::Policy>(
                    options["release"].clone(),
                ) {
                    record["releaseQualification"] = release_qualification::draft_status(policy);
                }
            }
            super::project_pending_drafts(&mut product, pending, branches, root);
            Ok(Some(board_product(product)))
        }

        pub(crate) fn project(
            mut self,
            db: &rusqlite::Connection,
            store: &Store,
            state: &Path,
            project: &str,
            sources: &Sources,
            branches: &super::super::task_branches::Branches,
            pending: &[cortex_core::projections::PendingBoardDraft],
        ) -> CoreResult<Value> {
            use super::super::{sprint_materialize, task_facts, task_rework};
            if !settings::json_snapshot_is_current(&self.path, self.file.as_ref())
                .map_err(|e| CoreError::Refused(e.code))?
            {
                return Err(CoreError::Refused("snapshot_expired"));
            }
            sprint_materialize::resolve_publication_on(db, project, &mut self.value)?;
            if !self.value.is_object() {
                return Err(CoreError::Refused("state_unreadable"));
            }
            let mut product = normalize_product(state, project, self.value)
                .map_err(|e| CoreError::Refused(e.code))?;
            if !product["tasks"].is_object() || !product["sprints"].is_array() {
                return Err(CoreError::Refused("state_unreadable"));
            }
            let root = store.key().checkout_root().to_string_lossy();
            task_rework::project_on(db, project, &root, &mut product, true)?;
            crate::native_owner_controls::project_board_owner_fields_on(
                db,
                project,
                &root,
                &mut product,
            )?;
            super::super::task_branches::project_on(
                db,
                project,
                store.key().checkout_root(),
                &mut product,
                branches,
                None,
            )?;
            task_facts::release_drafts_on(db, project, &mut product)?;
            for (task, execution, runtime) in task_facts::release_board_rows(db, project)? {
                if let Some(record) = product["tasks"].get_mut(&task) {
                    let source = sources.get(&execution).and_then(|(folder, digest)| {
                        (checkout(db, store.key(), project, &execution).as_ref() == Some(folder))
                            .then_some(digest.as_deref())
                            .flatten()
                    });
                    record["releaseQualification"] =
                        json!(release_qualification::status(db, &runtime, source)?);
                }
            }
            super::project_pending_drafts(
                &mut product,
                pending,
                branches,
                store.key().checkout_root(),
            );
            Ok(board_product(product))
        }
    }
}

fn project_pending_drafts(
    product: &mut Value,
    pending: &[cortex_core::projections::PendingBoardDraft],
    branches: &super::task_branches::Branches,
    root: &Path,
) {
    for draft in pending {
        let payload = draft.payload();
        let record = &mut product["tasks"][draft.id()];
        if !record.is_object() {
            *record = json!({});
        }
        // Only the pinned command is visible in this snapshot. The next
        // board built from a materialized task omits the pending marker.
        record["draftPending"] = json!(true);
        if let Some(title) = payload["draftTitle"].as_str() {
            record["title"] = json!(title.trim());
            record["titleState"] = json!("user");
        }
        if let Some(mut settings) = payload["settings"].as_object().cloned() {
            settings.entry("model").or_insert_with(|| json!(""));
            settings.entry("effort").or_insert_with(|| json!(""));
            record["settings"] = Value::Object(settings);
        }
        super::task_branches::project_draft(record, branches, root, &payload["checkout"]);
    }
}

fn board_product(mut product: Value) -> Value {
    json!({"hasGit":product["hasGit"].take(),"tasks":product["tasks"].take(),"sprints":product["sprints"].take(),"messages":[],"comments":{},"drafts":{}})
}

pub(super) fn normalize_product(state: &Path, project: &str, saved: Value) -> Result<Value> {
    normalize_product_with_migration(state, project, saved, true)
}

pub(super) fn normalize_product_with_migration(
    state: &Path,
    project: &str,
    mut saved: Value,
    migrate_attachments: bool,
) -> Result<Value> {
    // Unmarked files predate Hybrid: their "automatic" meant queueing and
    // acceptance, never automatic integration. The next product write persists
    // the migrated values and marker together in the same atomic replacement.
    let mut value = json!({"tasks":{},"sprints":[],"drafts":{},"messages":[],"comments":{}});
    // Inline bodies saved by an earlier version move to private files once.
    if migrate_attachments {
        super::attachment_files::migrate(state, project, &mut saved)?;
    }
    if saved.get("sprintRunModeVersion").is_none() {
        let mut migrated = false;
        for sprint in saved
            .get_mut("sprints")
            .and_then(Value::as_array_mut)
            .into_iter()
            .flatten()
        {
            if sprint["runMode"] == "automatic" {
                sprint["runMode"] = json!("hybrid");
                migrated = true;
            }
        }
        // Products that have never used the ambiguous spelling need no marker.
        if migrated {
            saved["sprintRunModeVersion"] = json!(1);
        }
    }
    if let Value::Object(map) = saved {
        for (key, entry) in map {
            value[key] = entry;
        }
    }
    Ok(value)
}
/// Both queued modes share conservative result acceptance; only Automatic
/// may subsequently finish in the same branch without confirmation.
pub(crate) fn queue_driven_mode(sprint: &Value) -> bool {
    matches!(sprint["runMode"].as_str(), Some("hybrid" | "automatic"))
        && sprint["archivedAt"].is_null()
}

pub fn supported(op: &str) -> bool {
    matches!(
        op,
        "product.integrate"
            | "config.read"
            | "config.save"
            | super::settings_assistant::OP
            | "config.mcp.discover"
            | "config.mcp.marketplace.search"
            | "config.mcp.marketplace.card"
            | workspace_protocol::mcp_marketplace::PROBE
            | "config.mcp.marketplace.install"
            | "project.config.read"
            | "project.config.save"
            | "project.paste_file"
            | "cleanup.run"
            | "workers"
            | "command.output"
            | "edit.diff"
            | "maintenance"
            | "workflow.describe"
            | "product.board"
            | "repo.context"
            | "repo.snapshot"
            | "task.diff"
            | "repo.locate"
            | "repo.list"
            | "repo.skills"
            | "git"
            | "git_init"
            | "logs.folder"
            | "machine.update"
            | "overview"
            | "diagnostics.run"
            | "product.message"
            | "product.comment"
            | "product.sprint"
            | "product.attachment"
    )
}
/// Fresh saved sprint fields for a command that needs its planning or checkout
/// binding. Task and repository projections do not participate in this read.
pub(super) fn sprint_board(state: &Path, project: &str, params: &Value) -> Result<Value> {
    let sprint_id = params["sprintId"]
        .as_str()
        .filter(|id| workspace_protocol::core::identity(id).is_ok())
        .ok_or_else(|| refuse("invalid_sprint", "Unknown sprint."))?;
    let saved =
        normalize_product_with_migration(state, project, saved_product(state, project)?, false)?;
    let sprints = saved["sprints"]
        .as_array()
        .ok_or_else(|| refuse("state_unreadable", "Could not read the saved sprints."))?;
    let sprint: Vec<_> = sprints
        .iter()
        .find(|sprint| sprint["id"] == sprint_id)
        .map(|sprint| {
            json!({
                "id": sprint["id"],
                "archivedAt": sprint["archivedAt"],
                "checkout": sprint["checkout"],
                "planning": sprint["planning"],
                "planningTaskId": sprint["planningTaskId"],
                "planningFailure": sprint["planningFailure"],
            })
        })
        .into_iter()
        .collect();
    Ok(json!({"tasks":{},"sprints":sprint,"messages":[]}))
}

pub(super) async fn board(
    root: Option<&Path>,
    project: &str,
    state: &Path,
    config: &crate::Config,
    reader: Option<std::sync::Arc<cortex_core::Store>>,
) -> Result<Value> {
    let mut saved = product(state, project)?;
    if let Some(root) = root {
        saved["hasGit"] = json!(git::Git::for_service(config).is_repo(root).await?);
        if let Some(store) = context::screen_store(root, reader)? {
            super::task_rework::project(&store, project, &mut saved, true)?;
            let branches = super::task_branches::observe_for_service(root, config).await;
            let pin = cortex_core::store::owner_commands::pin(&store).map_err(context::core)?;
            store
                .read(|db| {
                    let checkout = store.key().checkout_root();
                    let checkout_string = checkout.to_string_lossy();
                    crate::native_owner_controls::project_board_owner_fields_on(
                        db,
                        project,
                        &checkout_string,
                        &mut saved,
                    )?;
                    super::task_branches::project_on(
                        db, project, checkout, &mut saved, &branches, None,
                    )?;
                    match cortex_core::projections::pending_board_drafts(
                        db,
                        project,
                        &crate::actor(),
                        &checkout_string,
                    ) {
                        Ok(pending) => {
                            project_pending_drafts(&mut saved, &pending, &branches, checkout)
                        }
                        Err(error)
                            if matches!(error.code(), "project_inactive" | "unauthorized") =>
                        {
                            ()
                        }
                        Err(error) => return Err(error),
                    }
                    Ok(())
                })
                .map_err(context::core)?;
            drop(pin);
            super::task_facts::release_board(&store, root, project, &mut saved).await?;
        }
    }
    Ok(board_product(saved))
}

pub async fn run(
    op: &str,
    root: Option<&Path>,
    project: &str,
    state: &Path,
    params: &Value,
    projects: &Value,
    config: &crate::Config,
    repository_context: Option<&Value>,
    deadline: std::time::Instant,
) -> Result<Value> {
    match op {
        "config.action" => super::config_action::action(config, params, deadline),
        "engine.connection" if params["action"] == "recheck" => {
            super::engine_connection::recheck(config, params).await
        }
        "engine.connection" => super::engine_connection::action(config, params),
        "config.read" => super::config_read::read(config),
        "config.save" => super::config_save::save(config, params),
        super::settings_assistant::OP => super::settings_assistant::run(config, params),
        "config.mcp.marketplace.search" => super::mcp_marketplace::search(params, deadline).await,
        "config.mcp.marketplace.card" => super::mcp_marketplace::card(params, deadline).await,
        "config.mcp.discover" => Ok(match root {
            Some(root) => {
                super::mcp_discovery::discover_in_project(&params["server"], config, root).await
            }
            None => super::mcp_discovery::discover(&params["server"], config).await,
        }),
        "cleanup.run" => {
            super::retention::cleanup(state, projects, &mut git::Git::for_service(config)).await
        }
        "maintenance" => super::maintenance::action(state, params, projects).await,
        "workflow.describe" => super::workflow::describe(params),
        "product.board" => board(root, project, state, config, None).await,
        "logs.folder" => Ok(json!({"folder":settings::log_folder(state)?})),
        "machine.update" => settings::update(state, params, projects).await,
        "overview" => settings::overview(state, projects),
        "diagnostics.run" => settings::diagnostics(state, projects),
        "product.attachment" => super::attachment_files::action(state, params),
        "product.message" | "product.comment" => {
            private_product::conversation(state, project, params, op == "product.comment")
        }
        "product.sprint"
            if matches!(
                params["action"].as_str(),
                Some("delete_prepare" | "delete_finish")
            ) =>
        {
            super::retention::delete_sprint(
                root.ok_or_else(|| refuse("project_required", "Unknown project."))?,
                project,
                state,
                params,
                &mut git::Git::for_service(config),
            )
            .await
        }
        // Create tasks from a plan: every task and the sprint's transition commit together.
        "product.sprint" if params["action"] == "materialize" => {
            let root = root.ok_or_else(|| refuse("project_required", "Unknown project."))?;
            // The profile's routes as they are now; unreadable settings leave
            // every task on the owner's default coordinator.
            let resolver = sprint_resolver(config, root, state, project, params)?;
            super::sprint_materialize::materialize_routed(root, project, state, params, &|c| {
                resolver.as_ref()?.sprint_route(c).ok().flatten()
            })
        }
        "product.sprint" if super::sprint_live::handles(params) => {
            let root = root.ok_or_else(|| refuse("project_required", "Unknown project."))?;
            // Revision-added tasks route by complexity like a created sprint's tasks.
            let resolver = sprint_resolver(config, root, state, project, params)?;
            super::sprint_live::owner_action(root, state, project, params, &|c| {
                resolver.as_ref()?.sprint_route(c).ok().flatten()
            })
        }
        "product.sprint" => {
            // A sprint's profile is pinned when it is chosen: its tasks and its planning
            // then route under the profile as it was, whatever the profile becomes.
            let mut stamped;
            let params = if matches!(params["action"].as_str(), Some("create" | "patch"))
                && (params["settings"].is_object() || params["patch"]["settings"].is_object())
            {
                stamped = params.clone();
                let env = super::config_read::environment(config)?;
                let default = (params["action"] == "create")
                    .then(|| private_product::project_profile(state, project))
                    .flatten();
                let settings = if params["action"] == "create" {
                    &mut stamped["settings"]
                } else {
                    &mut stamped["patch"]["settings"]
                };
                crate::native_routes::profile_scope::pin_settings(
                    &env,
                    settings,
                    default.as_deref(),
                )
                .map_err(|e| refuse(e.code(), "The chosen settings profile is not available."))?;
                &stamped
            } else {
                params
            };
            let mut reply = private_product::sprint(state, project, params, root)?;
            // A new sprint is named in the background by the cheapest light model.
            if params["action"] == "create" {
                if let (Some(root), Some(id)) =
                    (root, reply["sprintId"].as_str().map(str::to_owned))
                {
                    if let Ok(Some(job)) =
                        super::short_text::start_sprint_title(root, project, state, config, &id)
                    {
                        reply["titleJobId"] = json!(job);
                    }
                }
            }
            Ok(reply)
        }
        "automatic.queue" => private_product::automatic_queue(state, project, params, root),
        _ => {
            let root = root.ok_or_else(|| refuse("project_required", "Unknown project."))?;
            let git = git::Git::for_service(config);
            // An owner read waits for a slow repository instead of failing it.
            let mut git = if super::owner_read(op, params) {
                git.owner_read()
            } else {
                git
            };
            match op {
                "product.read" if params["attachments"] == true => {
                    context::attachments(root, state, project, string(params, "taskId")?)
                }
                "edit.diff" => {
                    let store = context::open(root, cortex_core::OpenMode::LiveReadOnly)?
                        .ok_or_else(|| {
                            refuse(
                                "edit_receipt_unavailable",
                                "The edit receipt is unavailable.",
                            )
                        })?;
                    crate::owner_edit_diff::read(&store, project, params).map_err(context::core)
                }
                "command.output" => {
                    use crate::owner_command_output::{self, ReadOutput};
                    let request = ReadOutput::parse(params).map_err(context::core)?;
                    let store = context::open(root, cortex_core::OpenMode::LiveReadOnly)?
                        .ok_or_else(|| {
                            refuse(
                                "command_receipt_not_found",
                                "The command receipt is unavailable.",
                            )
                        })?;
                    owner_command_output::read(&store, project, request).map_err(context::core)
                }
                "project.config.read" => super::project_config::read(root, config),
                "project.config.save" => super::project_config_save::save(root, config, params),
                "project.paste_file" => {
                    use super::{files, paste_file, settings::Lock};
                    let id = string(params, "uploadId")?;
                    let wanted = string(params, "checkoutId")?;
                    let task = params
                        .get("taskId")
                        .map(|value| {
                            value
                                .as_str()
                                .filter(|id| !id.is_empty() && id.len() <= 200)
                                .ok_or_else(|| refuse("invalid_request", "Select a valid task."))
                        })
                        .transpose()?;
                    if id.len() != 36
                        || !id.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-')
                        || wanted.is_empty()
                        || wanted.len() > 200
                    {
                        return Err(refuse(
                            "invalid_request",
                            "Select a valid checkout and upload.",
                        ));
                    }
                    let scope =
                        files::revision(json!([project, wanted, task, id]).to_string().as_bytes());
                    let _upload = Lock::new(state, "paste-uploads.lock")?;
                    let staging = crate::local::private_directory(&state.join("paste-uploads"))?;
                    let scoped = staging.join(&scope);
                    match params["action"].as_str() {
                        Some("stage") => {
                            paste_file::sweep(&staging);
                            paste_file::stage(&scoped, string(params, "chunk")?)
                        }
                        Some("cancel") => {
                            paste_file::clear(&scoped)?;
                            Ok(json!({}))
                        }
                        Some("save") if params["confirmed"] == true => {
                            let _repo = super::pull_handoff::lock(state, root)?;
                            // Starts also take this lock before admitting a writer.
                            let _machine = Lock::new(state, "machine.lock")?;
                            let checkout = context::paste_checkout(root, project, wanted, task)?;
                            if checkout == root
                                && super::pull_handoff::active(&super::pull_handoff::read(
                                    state, project, root,
                                )?)
                            {
                                return Err(super::pull_handoff::busy());
                            }
                            context::require_idle_checkout(root, project, &checkout)?;
                            paste_file::write(&scoped, &checkout, &params["chunks"])
                        }
                        _ => Err(refuse(
                            "confirmation_required",
                            "Confirm saving the pasted text to the selected checkout.",
                        )),
                    }
                }
                "automatic.finish" if params["sprintMerge"] == true => {
                    super::integration::automatic_sprint_merge(
                        root, project, state, params, &mut git,
                    )
                    .await
                }
                "automatic.finish" => {
                    super::integration::automatic(root, project, state, params, &mut git).await
                }
                "product.integrate" if params["method"] == "sprint_merge" => {
                    super::integration::sprint_merge(root, project, state, params, &mut git).await
                }
                "product.integrate" if params["method"] == "release_queued" => {
                    super::integration::beside::cancel(root, project, state, params)
                }
                "product.integrate" => {
                    super::integration::run(root, project, state, params, &mut git).await
                }
                // Short model texts never take machine.lock or wait for a model.
                "product.task" if super::short_text::handles(params) => {
                    super::short_text::run(root, project, state, params, config).await
                }
                // The side chat reads the task and answers off it; it never changes the task.
                "product.task" if super::side_chat::handles(params) => {
                    super::side_chat::run(root, project, state, params, config).await
                }
                "product.task" if params["action"] == "result_text" => {
                    // Historical result expansion is a bounded read and must not
                    // acquire the mutable task lane or run Git/worktree checks.
                    super::task_actions::result_text(root, project, params)
                }
                "product.task" => {
                    // A draft edited to another settings profile is pinned to it now.
                    let mut stamped;
                    let params = if matches!(params["action"].as_str(), Some("edit" | "settings"))
                        && (params["settings"].is_object()
                            || params["payload"]["settings"].is_object())
                    {
                        stamped = params.clone();
                        let env = super::config_read::environment(config)?;
                        let settings = if stamped["settings"].is_object() {
                            &mut stamped["settings"]
                        } else {
                            &mut stamped["payload"]["settings"]
                        };
                        crate::native_routes::profile_scope::pin_settings(&env, settings, None)
                            .map_err(|e| {
                                refuse(e.code(), "The chosen settings profile is not available.")
                            })?;
                        &stamped
                    } else {
                        params
                    };
                    let mut reply =
                        super::task_actions::run(root, project, state, params, &mut git).await?;
                    // An Automatic task closed as is is committed like the owner would by
                    // hand, after the close released the machine lock.
                    if params["action"] == "close"
                        && params["choice"] == "as_is"
                        && params["preflight"] != true
                        && reply["done"] == true
                    {
                        if let Some(task) = params["taskId"].as_str() {
                            if let Some(outcome) =
                                super::close_commit::commit(root, project, state, task, &mut git)
                                    .await
                            {
                                reply["asIsCommit"] = outcome;
                            }
                        }
                    }
                    Ok(reply)
                }
                "product.read" => super::task_facts::read(root, state, project, &mut git).await,
                "workers" => super::workers::read(root, project, params),
                "product.facts" => {
                    let product = super::task_facts::read(root, state, project, &mut git).await?;
                    let workers = if params["taskIds"].is_null()
                        || params["taskIds"].as_array().is_some_and(Vec::is_empty)
                    {
                        json!([])
                    } else {
                        // Bundle requests never apply the detail-only worker/cursor filters.
                        super::workers::read(root, project, &json!({"taskIds":params["taskIds"]}))?
                    };
                    Ok(json!({"product":product,"workers":workers}))
                }
                "repo.context" => context::product(root, state, project, &mut git).await,
                "repo.snapshot" if params.get("branch").is_some() => tokio::time::timeout(
                    std::time::Duration::from_secs(60),
                    git.branch_preview(root, params),
                )
                .await
                .map_err(|_| refuse("git_timeout", "Git took too long to read this branch."))?,
                "repo.snapshot" => {
                    // Keep the owner-read lane and let normal large checkouts finish, but
                    // a stuck Git inspection must not leave the Git tab pending forever.
                    tokio::time::timeout(std::time::Duration::from_secs(60), async {
                        let context = match repository_context {
                            Some(value) => value.clone(),
                            None => context::product(root, state, project, &mut git).await?,
                        };
                        git.snapshot(root, project, state, Some(&context)).await
                    })
                    .await
                    .map_err(|_| {
                        refuse("git_timeout", "Git took too long to read this checkout.")
                    })?
                }
                "task.diff" => {
                    let task_id = string(params, "taskId")?;
                    let path = string(params, "path")?;
                    if task_id.is_empty()
                        || task_id.len() > 200
                        || path.is_empty()
                        || path.len() > 4096
                        || path.starts_with('/')
                        || path
                            .split('/')
                            .any(|part| part.is_empty() || part == "." || part == "..")
                        || path.contains(['\\', '\0', '\n', '\r'])
                    {
                        return Err(refuse("invalid_path", "Invalid task diff path."));
                    }
                    let full = match repository_context {
                        Some(value) => value.clone(),
                        None => context::product(root, state, project, &mut git).await?,
                    };
                    let task = full["tasks"]
                        .get(&task_id)
                        .cloned()
                        .ok_or_else(|| refuse("unknown_task", "Unknown task."))?;
                    let result = tokio::time::timeout(
                        std::time::Duration::from_secs(60),
                        git.task_diff_file(root, &task, &path),
                    )
                    .await
                    .map_err(|_| {
                        refuse("git_timeout", "Git took too long to read this task diff.")
                    })??;
                    Ok(
                        json!({"taskId":task_id,"path":path,"file":result["file"].clone(),"reason":result["reason"].clone(),"source":result["source"].clone()}),
                    )
                }
                "git" | "git_init" => {
                    let p = if op == "git_init" {
                        json!({"action":"git_init"})
                    } else {
                        params.clone()
                    };
                    git.action(root, project, state, &p).await
                }
                // The recorded pull request address of a task, for the desktop's opener.
                "repo.locate" if params.get("pullRequest").is_some() => {
                    super::integration::pull_request_address(root, project, state, params, &mut git)
                        .await
                }
                "repo.locate" => {
                    let wanted = params["checkoutId"]
                        .as_str()
                        .map(str::to_owned)
                        .unwrap_or_else(|| format!("{project}:main"));
                    let path = git.resolve(root, project, &wanted).await?;
                    files::locate(&path, params)
                }
                "repo.skills" => {
                    let wanted = params["checkoutId"]
                        .as_str()
                        .map(str::to_owned)
                        .unwrap_or_else(|| format!("{project}:main"));
                    let path = git.resolve(root, project, &wanted).await?;
                    super::project_skills::list(&path)
                }
                "repo.list" => {
                    let wanted = params["checkoutId"]
                        .as_str()
                        .map(str::to_owned)
                        .unwrap_or_else(|| format!("{project}:main"));
                    let path = git.resolve(root, project, &wanted).await?;
                    git::listing::list(&path, params, &mut git).await
                }
                _ => Err(refuse(
                    "unsupported_operation",
                    "Unsupported machine operation.",
                )),
            }
        }
    }
}
pub fn envelope(result: Result<Value>) -> Value {
    match result {
        Ok(value) => json!({"ok":true,"result":value}),
        Err(e) if e.code == "task_file_lease_held" && e.detail.is_some() => {
            json!({"ok":false,"code":e.code,"message":e.message,"holderTaskId":e.detail.unwrap()["holderTaskId"]})
        }
        Err(e) if e.code == "lsp_unavailable" && e.detail.is_some() => {
            json!({"ok":false,"code":e.code,"message":e.message,"reason":e.detail.unwrap()["reason"]})
        }
        Err(e) => json!({"ok":false,"code":e.code,"message":e.message}),
    }
}
/// The routes a sprint's tasks are chosen from: the machine's files, or the sprint's pinned
/// settings profile when it has one. Unreadable machine settings leave every task on the
/// owner's default coordinator; an unreadable profile snapshot refuses, because a task
/// must never run under other settings than the ones the sprint was given.
fn sprint_resolver(
    config: &crate::Config,
    root: &Path,
    state: &Path,
    project: &str,
    params: &Value,
) -> Result<Option<crate::native_routes::RouteResolver>> {
    let Ok(env) = super::config_read::environment(config) else {
        return Ok(None);
    };
    let reference = params["sprintId"].as_str().map_or(Value::Null, |id| {
        private_product::sprint_profile(state, project, id)
    });
    let snapshot = if reference.is_object() {
        Some(
            crate::native_routes::profile_scope::load(&env, &reference).map_err(|e| {
                refuse(
                    e.code(),
                    "The sprint's settings profile snapshot is not available.",
                )
            })?,
        )
    } else {
        None
    };
    let Ok(directory) = super::context::directory(root) else {
        return Ok(None);
    };
    Ok(crate::native_routes::RouteResolver::load_in_profile(
        root,
        &directory,
        env,
        snapshot.as_ref(),
    )
    .ok())
}

#[cfg(test)]
mod tests {
    use super::*;
    /// A private folder the owner can fix is reported by name, not as a generic failure.
    #[test]
    fn unsafe_private_folder_is_named_in_the_refusal() {
        let folder = PathBuf::from("/fixture/config/cortex-workspace-dev");
        let error = io::Error::new(
            io::ErrorKind::PermissionDenied,
            crate::local::UnsafePrivateDirectory {
                path: folder.clone(),
                problem: "writable by every account on this machine",
            },
        );
        let reply = envelope(Err(error.into()));
        assert_eq!(reply["code"], "private_directory_unsafe");
        let message = reply["message"].as_str().unwrap();
        assert!(
            message.contains("/fixture/config/cortex-workspace-dev"),
            "{message}"
        );
        assert!(message.contains("unsafe permissions"), "{message}");
        let other: Refused = io::Error::from(io::ErrorKind::NotFound).into();
        assert_eq!(
            (other.code, other.message.as_str()),
            ("machine_tool_failed", "Filesystem operation failed.")
        );
    }
}

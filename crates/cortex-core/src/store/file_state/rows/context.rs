//! Committed worker context reads from format-13 records.
use super::{column, scan::GenerationScan, scan_generation, Cell, Change, Record};
use crate::{
    lifecycle::plan,
    ownership::{self, OwnerEpoch},
    scheduler::policy,
    store::{
        fact_memory::Fact,
        file_state::{generation, log},
    },
    strategy::memory,
    visual_evidence, CoreError, CoreResult, Store,
};
use rusqlite::OptionalExtension;
use serde_json::Value;
use std::collections::BTreeMap;

const INVALID: CoreError = CoreError::Refused("unsupported_storage");
const CODE_INDEX: &str = "NATIVE_CODE_INDEX";
const GRANT: &str = "ACCESS_GRANTED";
const ASSIGNED: &str = "ASSIGNMENT_CREATED";
const PROPOSALS: &str = policy::SHARED_FILE_PROPOSAL_SCOPE;
const INTERRUPTED: CoreError = CoreError::Refused("native_task_interrupted");

type VisualSelection = (i64, Vec<String>, Vec<String>);

fn visual_paths(node: &str, stage: &str, raw_plan: Option<&str>) -> CoreResult<Vec<String>> {
    let Some(raw_plan) = raw_plan.filter(|_| stage == "execution") else {
        return Ok(Vec::new());
    };
    let plan = serde_json::from_str(raw_plan)?;
    let node = plan::node_routing(&plan, node);
    let paths = visual_evidence::paths(&node)?;
    if !paths.is_empty() && node["read_only"] != true {
        return Err(CoreError::Refused("invalid_visual_evidence"));
    }
    Ok(paths)
}

impl Store {
    fn scan_native_context(
        &self,
        visit: impl FnMut(Change<'_>) -> CoreResult<()>,
    ) -> CoreResult<bool> {
        let Some(state) = &self.file_state else {
            return Ok(false);
        };
        let _access = self.access()?;
        let id = generation(
            &state
                .replica
                .lock()
                .map_err(|_| CoreError::Refused("storage_unavailable"))?
                .selector,
        )?;
        let root = self
            .key
            .root()
            .to_str()
            .ok_or(CoreError::Refused("invalid_project"))?;
        scan_generation(&self.key.directory(), &id, root, visit)?;
        Ok(true)
    }

    /// Select visual evidence for the current running assignment and its
    /// effective work scope in a single committed view.
    pub fn worker_visual_selection(
        &self,
        task: &str,
        owner: &OwnerEpoch,
        assignment: &str,
    ) -> CoreResult<Option<VisualSelection>> {
        if let Some(state) = &self.file_state {
            let _access = self.access()?;
            let id = generation(
                &state
                    .replica
                    .lock()
                    .map_err(|_| CoreError::Refused("storage_unavailable"))?
                    .selector,
            )?;
            let checkout = self
                .key
                .root()
                .to_str()
                .ok_or(CoreError::Refused("invalid_project"))?;
            let cursor = log::Cursor::default();
            let mut committed = GenerationScan::new(&self.key.directory(), &id, checkout, &cursor)?;
            let mut owners = Table::new("task_owners", "rowid");
            let mut tasks = Table::new("runtime_tasks", "rowid");
            let mut nodes = Table::new("runtime_nodes", "rowid");
            committed.scan(|change| {
                owners.apply(&change, |row| {
                    if row.text("task_id")? != task {
                        return Ok(None);
                    }
                    Ok(Some(OwnerEpoch {
                        owner: row.text("owner_ref")?.to_owned(),
                        epoch: row.number("epoch")?,
                    }))
                })?;
                tasks.apply(&change, |row| {
                    if row.text("task_id")? != task {
                        return Ok(None);
                    }
                    Ok(Some((
                        row.number("revision")?,
                        row.header("plan_json")?.map(str::to_owned),
                    )))
                })?;
                nodes.apply(&change, |row| {
                    if row.text("task_id")? != task
                        || row.header("assignment_ref")? != Some(assignment)
                        || row.text("status")? != "running"
                        || !matches!(row.cell("result_json")?, Cell::Null)
                    {
                        return Ok(None);
                    }
                    Ok(Some((
                        row.number("revision")?,
                        row.text("node_id")?.to_owned(),
                        row.text("stage")?.to_owned(),
                        row.text("scope_json")?.to_owned(),
                    )))
                })
            })?;
            if owners.rows.len() != 1 || owners.rows.values().next() != Some(owner) {
                return Err(CoreError::Refused("stale_owner"));
            }
            let (revision, raw_plan) = tasks.rows.values().next().ok_or(INTERRUPTED)?;
            let (_, node, stage, scope) = nodes
                .rows
                .values()
                .find(|(node_revision, _, _, _)| node_revision == revision)
                .ok_or(INTERRUPTED)?;
            let paths = visual_paths(node, stage, raw_plan.as_deref())?;
            if paths.is_empty() {
                return Ok(None);
            }
            let mut rows = WorkerRows::new();
            committed.scan(|change| rows.apply(&change, task, assignment))?;
            return Ok(Some((*revision, rows.scope_at(*revision, scope)?, paths)));
        }

        self.read(|db| {
            ownership::check_tx(db, task, owner)?;
            let (revision, node, stage, scope, raw_plan): (
                i64,
                String,
                String,
                String,
                Option<String>,
            ) = db
                .query_row(
                    "SELECT n.revision,n.node_id,n.stage,n.scope_json,t.plan_json
                     FROM runtime_nodes n JOIN runtime_tasks t USING(task_id)
                     WHERE n.task_id=? AND n.assignment_ref=? AND n.revision=t.revision
                       AND n.status='running' AND n.result_json IS NULL",
                    (task, assignment),
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
                )
                .optional()?
                .ok_or(INTERRUPTED)?;
            let paths = visual_paths(&node, &stage, raw_plan.as_deref())?;
            if paths.is_empty() {
                return Ok(None);
            }
            let scope = policy::effective_scope_tx(db, task, Some(assignment), &scope)?;
            Ok(Some((revision, scope, paths)))
        })
    }

    /// The latest code index for the authenticated task and channel.
    pub fn latest_code_index(&self, task: &str, channel: &str) -> CoreResult<Option<Value>> {
        let mut events = Table::new("runtime_events", "id");
        let from_files = self.scan_native_context(|change| {
            events.apply(&change, |row| {
                if row.text("task_id")? != task || row.text("type")? != CODE_INDEX {
                    return Ok(None);
                }
                let index: Value = serde_json::from_str(row.text("payload_json")?)?;
                Ok((index["channel_id"] == channel).then_some(index))
            })
        })?;
        if from_files {
            return Ok(events.rows.pop_last().map(|(_, index)| index));
        }
        let raw: Option<String> = self.read(|db| {
            Ok(db.query_row(
                "SELECT payload_json FROM runtime_events WHERE task_id=? AND type='NATIVE_CODE_INDEX'
                 AND json_extract(payload_json,'$.channel_id')=? ORDER BY id DESC LIMIT 1",
                (task, channel),
                |r| r.get(0),
            ).optional()?)
        })?;
        Ok(raw.and_then(|raw| serde_json::from_str(&raw).ok()))
    }

    /// Select facts within the assignment's effective scope at one committed
    /// position. Freshness is checked in the receiving checkout.
    pub fn worker_fact_memory(
        &self,
        task: &str,
        assignment: &str,
        current_sha256: impl FnMut(&str) -> Option<String>,
    ) -> CoreResult<Option<Value>> {
        if let Some(state) = &self.file_state {
            let _access = self.access()?;
            let id = generation(
                &state
                    .replica
                    .lock()
                    .map_err(|_| CoreError::Refused("storage_unavailable"))?
                    .selector,
            )?;
            let root = self
                .key
                .root()
                .to_str()
                .ok_or(CoreError::Refused("invalid_project"))?;
            let cursor = log::Cursor::default();
            let mut committed = GenerationScan::new(&self.key.directory(), &id, root, &cursor)?;
            let mut rows = WorkerRows::new();
            committed.scan(|change| rows.apply(&change, task, assignment))?;
            let scope = rows.scope()?;
            if scope.is_empty() {
                return Ok(None);
            }
            let filters = scope
                .iter()
                .take(memory::MAX_SCOPES)
                .map(|scope| {
                    let (exact, pattern) = memory::query_pattern(scope);
                    fact_filter(exact, &pattern)
                })
                .collect::<CoreResult<Vec<_>>>()?;
            let mut facts = Table::new("fact_memory", "sequence");
            committed.scan(|change| {
                facts.apply(&change, |row| {
                    let path = row.text("path")?;
                    if !filters
                        .iter()
                        .any(|(exact, prefix)| matches_path(path, *exact, prefix))
                    {
                        return Ok(None);
                    }
                    Ok(Some(FactRow {
                        path: path.to_owned(),
                        values: FACT_COLUMNS
                            .iter()
                            .map(|name| row.cell(name).cloned())
                            .collect::<CoreResult<_>>()?,
                    }))
                })
            })?;
            return memory::select_with(
                task,
                &scope,
                policy::scope_covers,
                current_sha256,
                memory::BRIEF_BYTES,
                |exact, pattern, limit| {
                    let (exact, prefix) = fact_filter(exact, pattern)?;
                    facts
                        .rows
                        .values()
                        .rev()
                        .filter(|fact| matches_path(&fact.path, exact, &prefix))
                        .take(limit as usize)
                        .map(FactRow::decode)
                        .collect()
                },
            );
        }
        self.read(|db| {
            let scope: String = db.query_row(
                "SELECT scope_json FROM runtime_nodes WHERE task_id=? AND assignment_ref=?",
                (task, assignment),
                |r| r.get(0),
            )?;
            let scope = policy::effective_scope_tx(db, task, Some(assignment), &scope)?;
            memory::select(
                db,
                task,
                &scope,
                policy::scope_covers,
                current_sha256,
                memory::BRIEF_BYTES,
            )
        })
    }
}

struct Row<'a>(&'a [String], &'a [Cell]);

impl Row<'_> {
    fn cell(&self, name: &str) -> CoreResult<&Cell> {
        column(self.0, name)
            .and_then(|i| self.1.get(i))
            .ok_or(INVALID)
    }

    fn header(&self, name: &str) -> CoreResult<Option<&str>> {
        match self.cell(name)? {
            Cell::Text(text) => Ok(Some(text)),
            Cell::Null => Ok(None),
            _ => Err(INVALID),
        }
    }

    fn text(&self, name: &str) -> CoreResult<&str> {
        self.header(name)?.ok_or(INVALID)
    }

    fn number(&self, name: &str) -> CoreResult<i64> {
        match self.cell(name)? {
            Cell::Integer(value) => Ok(*value),
            _ => Err(INVALID),
        }
    }
}

struct Table<T> {
    name: &'static str,
    key: &'static str,
    rows: BTreeMap<i64, T>,
}

impl<T> Table<T> {
    fn new(name: &'static str, key: &'static str) -> Self {
        Self {
            name,
            key,
            rows: BTreeMap::new(),
        }
    }

    fn apply(
        &mut self,
        change: &Change<'_>,
        mut select: impl FnMut(Row<'_>) -> CoreResult<Option<T>>,
    ) -> CoreResult<()> {
        let mut insert = |rows: &mut BTreeMap<i64, T>, columns: &[String], cells: &[Cell]| {
            let row = Row(columns, cells);
            let key = row.number(self.key)?;
            if let Some(value) = select(row)? {
                if rows.insert(key, value).is_some() {
                    return Err(INVALID);
                }
            }
            Ok(())
        };
        match change {
            Change::Reset => self.rows.clear(),
            Change::Row {
                table,
                columns,
                row,
            } if *table == self.name => {
                insert(&mut self.rows, columns, row)?;
            }
            Change::Delta {
                table,
                columns,
                touched,
                rows,
            } if *table == self.name => {
                for key in *touched {
                    let [Cell::Integer(key)] = key.as_slice() else {
                        return Err(INVALID);
                    };
                    self.rows.remove(key);
                }
                for row in *rows {
                    insert(&mut self.rows, columns, row)?;
                }
            }
            _ => {}
        }
        Ok(())
    }
}

fn fact_filter<'a>(exact: Option<&'a str>, pattern: &str) -> CoreResult<(Option<&'a str>, String)> {
    let prefix = pattern
        .strip_suffix('*')
        .ok_or(INVALID)?
        .replace("[[]", "[");
    Ok((exact, prefix))
}

fn matches_path(path: &str, exact: Option<&str>, prefix: &str) -> bool {
    exact == Some(path) || path.starts_with(prefix)
}

struct FactRow {
    path: String,
    values: Record,
}

const FACT_COLUMNS: &[&str] = &[
    "sequence",
    "task_id",
    "report_id",
    "revision",
    "assignment_ref",
    "attempt_ref",
    "path",
    "sha256",
    "observation",
    "failure",
    "failed_check",
];

impl FactRow {
    fn decode(&self) -> CoreResult<Fact> {
        let [Cell::Integer(sequence), Cell::Text(task_id), Cell::Text(report_id), Cell::Integer(revision), Cell::Text(assignment_ref), Cell::Text(attempt_ref), Cell::Text(_), Cell::Text(sha256), Cell::Text(observation), failure, failed_check] =
            self.values.as_slice()
        else {
            return Err(INVALID);
        };
        let failure = match failure {
            Cell::Null => None,
            Cell::Text(text) => Some(text.clone()),
            _ => return Err(INVALID),
        };
        let failed_check = match failed_check {
            Cell::Null => None,
            Cell::Text(text) => Some(serde_json::from_str(text)?),
            _ => return Err(INVALID),
        };
        Ok(Fact {
            sequence: *sequence,
            task_id: task_id.clone(),
            report_id: report_id.clone(),
            revision: *revision,
            assignment_ref: assignment_ref.clone(),
            attempt_ref: attempt_ref.clone(),
            path: self.path.clone(),
            sha256: sha256.clone(),
            observation: observation.clone(),
            failure,
            failed_check,
        })
    }
}

struct WorkerRows {
    tasks: Table<i64>,
    nodes: Table<(i64, String)>,
    grants: Table<String>,
    proposals: Table<(Value, Option<Value>)>,
}

impl WorkerRows {
    fn new() -> Self {
        Self {
            tasks: Table::new("runtime_tasks", "rowid"),
            nodes: Table::new("runtime_nodes", "rowid"),
            grants: Table::new("runtime_events", "id"),
            proposals: Table::new("runtime_events", "id"),
        }
    }

    fn apply(&mut self, change: &Change<'_>, task: &str, assignment: &str) -> CoreResult<()> {
        self.tasks.apply(change, |row| {
            if row.text("task_id")? == task {
                Ok(Some(row.number("revision")?))
            } else {
                Ok(None)
            }
        })?;
        self.nodes.apply(change, |row| {
            if row.text("task_id")? == task && row.header("assignment_ref")? == Some(assignment) {
                Ok(Some((
                    row.number("revision")?,
                    row.text("scope_json")?.to_owned(),
                )))
            } else {
                Ok(None)
            }
        })?;
        self.grants.apply(change, |row| {
            if row.text("task_id")? != task || row.text("type")? != GRANT {
                return Ok(None);
            }
            let raw = row.text("payload_json")?;
            let payload: Value = serde_json::from_str(raw)?;
            Ok((payload["assignment_ref"] == assignment).then(|| raw.to_owned()))
        })?;
        self.proposals.apply(change, |row| {
            if row.text("task_id")? != task || row.text("actor")? != "runtime" {
                return Ok(None);
            }
            let event_type = row.text("type")?;
            if !matches!(event_type, PROPOSALS | ASSIGNED) {
                return Ok(None);
            }
            let mut payload: Value = serde_json::from_str(row.text("payload_json")?)?;
            let files = if event_type == PROPOSALS {
                payload
                    .get_mut("files")
                    .filter(|value| !value.is_null())
                    .map(Value::take)
            } else {
                None
            };
            Ok((payload["assignment_ref"] == assignment)
                .then(|| (payload["revision"].take(), files)))
        })?;
        Ok(())
    }

    fn scope(&self) -> CoreResult<Vec<String>> {
        let (revision, scope) = self
            .nodes
            .rows
            .first_key_value()
            .map(|(_, node)| node)
            .ok_or(CoreError::Sql(rusqlite::Error::QueryReturnedNoRows))?;
        self.scope_at(*revision, scope)
    }

    fn scope_at(&self, revision: i64, scope: &str) -> CoreResult<Vec<String>> {
        let proposals = if self
            .tasks
            .rows
            .values()
            .any(|task_revision| *task_revision == revision)
        {
            self.proposals
                .rows
                .values()
                .rev()
                .find(|(value, _)| {
                    value.as_i64().or_else(|| value.as_str()?.parse().ok()) == Some(revision)
                })
                .and_then(|(_, files)| files.clone())
        } else {
            None
        };
        let proposals: Vec<policy::SharedProposalFile> = proposals
            .map(serde_json::from_value)
            .transpose()?
            .unwrap_or_default();
        let grants = self.grants.rows.values().cloned().collect::<Vec<_>>();
        policy::effective_scope(scope, &grants, &proposals)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{store::journal::tests::Scratch, OpenMode, ProjectKey, StoreChannel};
    use serde_json::json;
    use std::time::Duration;

    #[test]
    fn native_context_matches_sql_after_cutover_and_filters_committed_changes() -> CoreResult<()> {
        let project = Scratch::new();
        let key = ProjectKey::new(project.0.canonicalize()?, StoreChannel::Dev)?;
        let checkout = key.root().to_str().unwrap();
        let hash = crate::digest(b"source");
        let legacy = Store::open(key.clone(), OpenMode::Initialize)?;
        legacy.write(|tx| {
            tx.execute("INSERT INTO tasks(id,project_root,created_at) VALUES ('target',?,'now'),('source',?,'now')", (checkout,checkout))?;
            tx.execute_batch(
                r#"INSERT INTO runtime_tasks(task_id,state,revision,goal,created_at,updated_at)
                   VALUES ('target','EXECUTING',2,'test','now','now');
                   INSERT INTO runtime_nodes(task_id,revision,node_id,role,objective,dependencies_json,scope_json,stage,status,assignment_ref)
                   VALUES ('target',2,'worker','worker','test','[]','["src"]','execution','running','a');
                   INSERT INTO task_owners VALUES ('target','owner',1,'now');
                   UPDATE runtime_tasks SET plan_json='{"tasks":[{"id":"worker","read_only":true,"visual_evidence":["tests/screen.png"]}]}' WHERE task_id='target';
                   INSERT INTO reports(id,task_id,kind,filename,created_at) VALUES ('r','source','report','r.md','now');
                   INSERT INTO runtime_events(task_id,type,actor,payload_json,created_at) VALUES
                   ('target','ACCESS_GRANTED','runtime','{"assignment_ref":"a","added_paths":["tests"]}','now'),
                   ('target','SHARED_FILE_PROPOSAL_SCOPE','runtime','{"assignment_ref":"a","revision":2,"files":[{"path":"src/lib.rs","holder_assignment":"holder"}]}','now'),
                   ('target','NATIVE_CODE_INDEX','runtime','{"channel_id":"a","state":"fresh"}','now'),
                   ('target','NATIVE_CODE_INDEX','runtime','{"channel_id":"other","state":"unavailable"}','now');"#,
            )?;
            for path in ["src/lib.rs", "tests/check.rs", "outside/other.rs"] {
                tx.execute(
                    "INSERT INTO fact_memory(task_id,report_id,revision,assignment_ref,attempt_ref,path,sha256,observation)
                     VALUES ('source','r',1,'origin','attempt',?,?,'read')",
                    (path, &hash),
                )?;
            }
            Ok(())
        })?;
        let current = |_: &str| Some(hash.clone());
        let sql_memory = legacy.worker_fact_memory("target", "a", current)?.unwrap();
        assert_eq!(sql_memory["facts"].as_array().unwrap().len(), 1);
        assert_eq!(
            sql_memory["facts"][0]["provenance"]["path"],
            "tests/check.rs"
        );
        let index = legacy.latest_code_index("target", "a")?;
        let owner = OwnerEpoch {
            owner: "owner".into(),
            epoch: 1,
        };
        let visual = legacy.worker_visual_selection("target", &owner, "a")?;
        assert_eq!(
            visual,
            Some((
                2,
                vec!["tests".to_owned()],
                vec!["tests/screen.png".to_owned()]
            ))
        );
        drop(legacy);

        let store = Store::open_checked(
            key,
            OpenMode::Initialize,
            Duration::from_secs(2),
            Duration::from_secs(15),
            None,
            true,
        )?
        .unwrap();
        assert_eq!(store.latest_code_index("target", "a")?, index);
        assert_eq!(
            store.worker_visual_selection("target", &owner, "a")?,
            visual
        );
        assert_eq!(
            store.worker_fact_memory("target", "a", current)?,
            Some(sql_memory)
        );
        store.write(|tx| {
            tx.execute_batch(
                r#"DELETE FROM fact_memory WHERE path='tests/check.rs';
                   UPDATE runtime_events SET payload_json='{"channel_id":"a","state":"stale"}'
                   WHERE type='NATIVE_CODE_INDEX' AND json_extract(payload_json,'$.channel_id')='a';"#,
            )?;
            Ok(())
        })?;
        assert!(store.worker_fact_memory("target", "a", current)?.is_none());
        assert_eq!(
            store.latest_code_index("target", "a")?,
            Some(json!({"channel_id":"a","state":"stale"}))
        );
        Ok(())
    }
}

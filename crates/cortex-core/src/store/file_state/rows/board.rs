//! Join task-card fields from a pinned format-13 generation.
use super::{
    binding::Binding, board_activity::BoardActivityRows, column, scan::scan_generation_through,
    scan_changes, Cell, Change, Record,
};
use crate::store::{
    file_state::{generation, log},
    owner_commands::{self, DraftDisplay, CARD_BYTES, PREVIEW_BYTES},
    Store,
};
use crate::{CoreError, CoreResult};
use serde::{de::IgnoredAny, Deserialize};
use serde_json::{Map, Value};
use std::collections::{HashMap, HashSet};
use std::path::Path;

const INVALID: CoreError = CoreError::Refused("unsupported_storage");
const DRAFT_CACHE_BYTES: usize = 8 * 1024 * 1024;
const DRAFT_CACHE_FIELD_BYTES: usize = 8 * 1024;

pub(crate) struct FileBoardRows {
    pub(super) generation: String,
    pub(super) cursor: log::Cursor,
    pub facts: crate::projections::FileCardFacts,
    pub notifications: Vec<super::notifications::Notification>,
    pub version: i64,
    pub high_watermark: i64,
    pub rows: Vec<Value>,
    pub sequences: Vec<i64>,
    pub pending: Vec<DraftDisplay>,
    #[cfg(test)]
    pub activity: HashMap<String, (bool, &'static str)>,
}

type Anchor = (i64, String, i64, Option<String>);
type Row = Map<String, Value>;

fn get<'a>(row: &'a Row, field: &str) -> &'a Value {
    row.get(field).unwrap_or(&Value::Null)
}

fn cell<'a>(columns: &[String], row: &'a [Cell], name: &str) -> CoreResult<&'a Cell> {
    column(columns, name)
        .and_then(|index| row.get(index))
        .ok_or(INVALID)
}

pub(super) fn json_cell(cell: &Cell) -> Value {
    match cell {
        Cell::Null | Cell::Blob(_) => Value::Null,
        Cell::Integer(value) => (*value).into(),
        Cell::Real(bits) => f64::from_bits(*bits).into(),
        Cell::Text(value) => value.clone().into(),
        Cell::RawText(value) => String::from_utf8_lossy(value).into_owned().into(),
    }
}

fn planning_sprint(options: &Cell, selected: &mut Row) -> CoreResult<Value> {
    let Cell::Text(options) = options else {
        return Err(INVALID);
    };
    if !options.trim_start().starts_with('{') {
        serde_json::from_str::<IgnoredAny>(options)?;
        return Ok(Value::Null);
    }
    #[derive(Deserialize)]
    struct Options {
        #[serde(rename = "planningSprintId", default)]
        planning_sprint_id: Value,
        #[serde(default, deserialize_with = "present")]
        settings: Option<Value>,
        #[serde(rename = "sprintMemberDefaults", default, deserialize_with = "present")]
        defaults: Option<Value>,
        #[serde(rename = "draftTitle", default)]
        title: Option<Value>,
        #[serde(default)]
        checkout: Option<Value>,
        #[serde(rename = "releaseQualification", default)]
        release: Option<Value>,
    }
    fn present<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<Value>, D::Error> {
        Value::deserialize(d).map(Some)
    }
    let Ok(options) = serde_json::from_str::<Options>(options) else {
        #[derive(Deserialize)]
        struct Planning {
            #[serde(rename = "planningSprintId", default)]
            value: Value,
        }
        let planning = serde_json::from_str::<Planning>(options)?;
        selected.insert("ambiguous_options".into(), true.into());
        return planning_value(planning.value);
    };
    let settings = options.settings.or(options.defaults);
    selected.insert(
        "draft_options".into(),
        serde_json::json!({
            "settingsPresent": settings.is_some(),
            "settings": settings,
            "title": options.title,
            "checkout": options.checkout,
            "release": options.release,
        }),
    );
    planning_value(options.planning_sprint_id)
}

fn planning_value(value: Value) -> CoreResult<Value> {
    Ok(match value {
        Value::Bool(value) => i64::from(value).into(),
        Value::Object(_) | Value::Array(_) => serde_json::to_string(&value)?.into(),
        value => value,
    })
}

struct Selection<'a> {
    table: &'static str,
    capture_key: &'static str,
    identity: &'static str,
    wanted: HashSet<&'a str>,
    fields: &'static [(&'static str, &'static str)],
    data: Captured,
}

#[derive(Default)]
struct Captured {
    rows: HashMap<String, Row>,
    keys: HashMap<i64, String>,
}

impl Captured {
    fn retain(&mut self, tasks: &HashSet<&str>) {
        self.rows.retain(|task, _| tasks.contains(task.as_str()));
        self.keys.retain(|_, task| tasks.contains(task.as_str()));
    }
}

impl<'a> Selection<'a> {
    fn new(
        table: &'static str,
        identity: &'static str,
        wanted: impl IntoIterator<Item = &'a str>,
        fields: &'static [(&'static str, &'static str)],
    ) -> Self {
        Self {
            table,
            capture_key: if table == "workspace_tasks" {
                "sequence"
            } else {
                "rowid"
            },
            identity,
            wanted: wanted.into_iter().collect(),
            fields,
            data: Captured::default(),
        }
    }

    fn observe(&mut self, columns: &[String], row: &[Cell]) -> CoreResult<()> {
        let field = |name| cell(columns, row, name);
        let id = match field(self.identity)? {
            Cell::Text(id) => id.as_str(),
            Cell::Null => return Ok(()),
            _ => return Err(INVALID),
        };
        if !self.wanted.contains(id) {
            return Ok(());
        }
        let Cell::Integer(key) = field(self.capture_key)? else {
            return Err(INVALID);
        };
        let mut selected = Row::new();
        for &(name, alias) in self.fields {
            let value = match name {
                "description" if alias == "full_description" => {
                    let Cell::Text(text) = field(name)? else {
                        return Err(INVALID);
                    };
                    Value::String(text.clone())
                }
                "description" => {
                    let source = field(name)?;
                    let description = match source {
                        Cell::Text(text) => std::borrow::Cow::Borrowed(text.as_str()),
                        Cell::RawText(raw) => String::from_utf8_lossy(raw),
                        _ => return Err(INVALID),
                    };
                    if description.len() > CARD_BYTES {
                        let mut end = PREVIEW_BYTES;
                        while !description.is_char_boundary(end) {
                            end -= 1;
                        }
                        selected.insert("file_description_truncated".into(), Value::Bool(true));
                        Value::String(description[..end].to_owned())
                    } else {
                        Value::String(description.into_owned())
                    }
                }
                "options_json" => match planning_sprint(field(name)?, &mut selected) {
                    Ok(value) => value,
                    Err(_) => {
                        // The SQL join chooses hot options before evaluating
                        // their contents. An obsolete cold row is irrelevant.
                        selected.insert("invalid_options".into(), Value::Bool(true));
                        Value::Null
                    }
                },
                _ => json_cell(field(name)?),
            };
            selected.insert(alias.into(), value);
        }
        if self.data.keys.insert(*key, id.to_owned()).is_some()
            || self.data.rows.insert(id.to_owned(), selected).is_some()
        {
            return Err(INVALID);
        }
        Ok(())
    }

    fn remove(&mut self, touched: &[Record]) -> CoreResult<()> {
        for key in touched {
            let [Cell::Integer(key)] = key.as_slice() else {
                return Err(INVALID);
            };
            if let Some(id) = self.data.keys.remove(key) {
                self.data.rows.remove(&id);
            }
        }
        Ok(())
    }

    fn row(&self, id: &str) -> Option<&Row> {
        self.data.rows.get(id)
    }
}

fn collect(selections: &mut [Selection<'_>], change: Change<'_>) -> CoreResult<()> {
    match change {
        Change::Reset => {
            for selection in selections {
                selection.data = Captured::default();
            }
        }
        Change::Row {
            table,
            columns,
            row,
        } => {
            if let Some(selection) = selections.iter_mut().find(|item| item.table == table) {
                selection.observe(columns, row)?;
            }
        }
        Change::Delta {
            table,
            columns,
            touched,
            rows,
        } => {
            if let Some(selection) = selections.iter_mut().find(|item| item.table == table) {
                selection.remove(touched)?;
                for row in rows {
                    selection.observe(columns, row)?;
                }
            }
        }
        Change::Sequences(_) | Change::Activity(_) => {}
    }
    Ok(())
}

fn task_selections(anchors: &[Anchor]) -> [Selection<'_>; 3] {
    let tasks = anchors.iter().map(|(_, task, _, _)| task.as_str());
    [
        Selection::new(
            "workspace_tasks",
            "task_id",
            tasks.clone(),
            &[
                ("sequence", "sequence"),
                ("project_id", "project_id"),
                ("task_id", "task_id"),
                ("description", "description"),
                ("created_at", "created_at"),
                ("execution_id", "execution_id"),
            ],
        ),
        Selection::new(
            "workspace_task_options",
            "task_id",
            tasks.clone(),
            &[("options_json", "planning_sprint_id")],
        ),
        Selection::new(
            "workspace_task_options_hot",
            "task_id",
            tasks,
            &[("options_json", "planning_sprint_id")],
        ),
    ]
}

fn anchored_card(
    tasks: &Captured,
    options: &Captured,
    hot: &Captured,
    project: &str,
    (sequence, task, version, execution): &Anchor,
) -> CoreResult<Row> {
    let mut card = tasks.rows.get(task).cloned().ok_or(INVALID)?;
    if card.remove("sequence") != Some((*sequence).into())
        || card.remove("project_id").as_ref().and_then(Value::as_str) != Some(project)
        || get(&card, "execution_id").as_str() != execution.as_deref()
    {
        return Err(INVALID);
    }
    card.insert("version".into(), (*version).into());
    let planning = hot.rows.get(task).or_else(|| options.rows.get(task));
    if planning.is_some_and(|row| get(row, "invalid_options") == &Value::Bool(true)) {
        return Err(INVALID);
    }
    card.insert(
        "planning_sprint_id".into(),
        planning.map_or(Value::Null, |row| get(row, "planning_sprint_id").clone()),
    );
    let owner = planning.and_then(|row| row.get("draft_options"));
    let cold = options.rows.get(task);
    let branches = cold.and_then(|row| row.get("draft_options"));
    card.insert(
        "draft_options".into(),
        serde_json::json!({
            "settings": owner.map(|o| &o["settings"]),
            "settingsPresent": owner.is_some_and(|o| o["settingsPresent"] == true),
            "title": owner.map(|o| &o["title"]),
            "checkout": branches.map(|o| &o["checkout"]),
            "release": branches.map(|o| &o["release"]),
            "ambiguous": cold.is_some_and(|row| row.contains_key("invalid_options") || row.contains_key("ambiguous_options")) || planning.is_some_and(|row| row.contains_key("ambiguous_options")),
        }),
    );
    Ok(card)
}

fn joined_rows(
    root: &Path,
    generation: &str,
    logical_root: &str,
    tip: &log::Cursor,
    project: &str,
    anchors: &[Anchor],
) -> CoreResult<(Vec<Value>, HashMap<String, (bool, &'static str)>)> {
    if anchors.is_empty() {
        return Ok((Vec::new(), HashMap::new()));
    }
    let [tasks, options, hot] = task_selections(anchors);
    let executions = anchors
        .iter()
        .filter_map(|(_, _, _, execution)| execution.as_deref());
    let mut listings = [
        tasks,
        options,
        hot,
        Selection::new(
            "workspace_executions",
            "execution_id",
            executions.clone(),
            &[
                ("task_id", "workspace_task_id"),
                ("runtime_task_id", "runtime_task_id"),
                ("acp_session_id", "acp_session_id"),
                ("owner_epoch", "execution_epoch"),
            ],
        ),
        Selection::new(
            "workspace_starts",
            "execution_id",
            executions,
            &[("state", "start_state")],
        ),
    ];
    scan_generation_through(root, generation, logical_root, tip, |change| {
        collect(&mut listings, change)
    })?;
    let [tasks, options, hot, executions, starts] = listings;
    let mut cards = Vec::with_capacity(anchors.len());
    for anchor @ (_, task, _, execution) in anchors {
        let mut card = anchored_card(&tasks.data, &options.data, &hot.data, project, anchor)?;
        let mut start = Value::Null;
        let binding = execution.as_deref().and_then(|id| {
            let runtime = executions.row(id)?;
            (get(runtime, "workspace_task_id").as_str() == Some(task.as_str()))
                .then_some((id, runtime))
        });
        if let Some((id, runtime)) = binding {
            for field in ["runtime_task_id", "acp_session_id", "execution_epoch"] {
                card.insert(field.into(), get(runtime, field).clone());
            }
            if let Some(row) = starts.row(id) {
                start = get(row, "start_state").clone();
            }
        }
        for field in ["runtime_task_id", "acp_session_id", "execution_epoch"] {
            card.entry(field).or_insert(Value::Null);
        }
        card.insert("start_state".into(), start);
        cards.push(card);
    }

    let runtime = cards
        .iter()
        .filter_map(|card| get(card, "runtime_task_id").as_str());
    let sessions = cards
        .iter()
        .filter_map(|card| get(card, "acp_session_id").as_str());
    let mut details = [
        Selection::new(
            "acp_host_sessions",
            "session_id",
            sessions,
            &[
                ("task_id", "session_task"),
                ("project_root", "session_root"),
            ],
        ),
        Selection::new(
            "task_owners",
            "task_id",
            runtime.clone(),
            &[("epoch", "owner_epoch")],
        ),
        Selection::new(
            "tasks",
            "id",
            runtime.clone(),
            &[("project_root", "project_root")],
        ),
        Selection::new(
            "runtime_tasks",
            "task_id",
            runtime.clone(),
            &[
                ("task_id", "runtime_row"),
                ("state", "state"),
                ("revision", "revision"),
                ("blocker", "blocker"),
                ("updated_at", "updated_at"),
            ],
        ),
        Selection::new(
            "task_orchestration",
            "task_id",
            runtime,
            &[("wait_reason", "wait_reason")],
        ),
    ];
    let mut activity = BoardActivityRows::default();
    if details.iter().any(|selection| !selection.wanted.is_empty()) {
        let wanted = cards
            .iter()
            .filter_map(|card| get(card, "runtime_task_id").as_str())
            .collect::<HashSet<_>>();
        scan_generation_through(root, generation, logical_root, tip, |change| {
            activity.observe_selected(&change, &wanted)?;
            collect(&mut details, change)
        })?;
    }
    let [sessions, owners, base, runtime, orchestration] =
        details.map(|selection| (selection.fields, selection.data.rows));
    let mut rows = Vec::with_capacity(cards.len());
    let now = crate::now();
    let mut activity_by_task = HashMap::new();
    for mut card in cards {
        let runtime_id = get(&card, "runtime_task_id").as_str();
        let base_row = runtime_id.and_then(|id| base.1.get(id));
        let runtime_row = base_row.and(runtime_id).and_then(|id| runtime.1.get(id));
        let owner_row = runtime_id.and_then(|id| owners.1.get(id));
        if let Some((task, runtime_row)) = runtime_id.zip(runtime_row) {
            if let Some(state @ ("EXECUTING" | "REVIEWING")) = get(runtime_row, "state").as_str() {
                let revision = get(runtime_row, "revision").as_i64().unwrap_or_default();
                let epoch = owner_row
                    .and_then(|row| get(row, "owner_epoch").as_i64())
                    .unwrap_or_default();
                let current = activity.get(task, state, revision, epoch, &now);
                activity_by_task.insert(task.to_owned(), (current.confirmed, current.waiter));
            }
        }
        let joins = [
            (
                sessions.0,
                get(&card, "acp_session_id")
                    .as_str()
                    .and_then(|id| sessions.1.get(id)),
            ),
            (owners.0, owner_row),
            (base.0, base_row),
            (runtime.0, runtime_row),
            (
                orchestration.0,
                runtime_row
                    .and(runtime_id)
                    .and_then(|id| orchestration.1.get(id)),
            ),
        ];
        let joined = joins
            .into_iter()
            .flat_map(|(fields, row)| {
                fields.iter().map(move |&(_, alias)| {
                    (
                        alias.to_owned(),
                        row.map_or(Value::Null, |row| get(row, alias).clone()),
                    )
                })
            })
            .collect::<Row>();
        card.extend(joined);
        if let Some((confirmed, waiter)) = get(&card, "runtime_task_id")
            .as_str()
            .and_then(|task| activity_by_task.get(task))
            .copied()
        {
            card.insert("file_activity_confirmed".into(), confirmed.into());
            card.insert("file_activity_waiter".into(), waiter.into());
        }
        rows.push(Value::Object(card));
    }
    Ok((rows, activity_by_task))
}

/// One checkout-authorized project with up to the board limit of draft cards.
/// The byte cap keeps unusually large editable descriptions out of the cache.
#[derive(Default)]
pub(in crate::store::file_state) struct DraftBoardReader {
    generation: String,
    project: String,
    cursor: Option<log::Cursor>,
    data: [Captured; 3],
}

impl DraftBoardReader {
    fn read(
        &mut self,
        root: &Path,
        generation: &str,
        logical_root: &str,
        tip: &log::Cursor,
        project: &str,
        anchors: &[Anchor],
    ) -> CoreResult<Vec<Value>> {
        if self.project != project || self.generation != generation {
            *self = Self {
                generation: generation.to_owned(),
                project: project.to_owned(),
                ..Self::default()
            };
        }
        let previous = self.cursor.take();
        let mut selections = task_selections(anchors);
        let wanted = selections[0].wanted.clone();
        let added = wanted
            .iter()
            .copied()
            .filter(|task| !self.data[0].rows.contains_key(*task))
            .collect::<Vec<_>>();
        for (selection, mut data) in selections.iter_mut().zip(std::mem::take(&mut self.data)) {
            data.retain(&wanted);
            selection.data = data;
        }
        if !anchors.is_empty() {
            let mut reset = false;
            let incremental = match previous.as_ref() {
                Some(cursor) if cursor == tip => added.is_empty(),
                Some(cursor) if cursor.position().0 < tip.position().0 => {
                    // The notification reader already validated project binding
                    // through tip. Only use these deltas if their cursor is
                    // exactly that verified head, including activity slots.
                    let mut delta_binding = Binding::default();
                    let next =
                        scan_changes(root, generation, cursor, &mut delta_binding, |change| {
                            reset |= matches!(change, Change::Reset);
                            collect(&mut selections, change)
                        })?;
                    next.as_ref() == Some(tip)
                        && (reset
                            || added.iter().all(|task| {
                                selections
                                    .iter()
                                    .all(|selection| selection.data.rows.contains_key(*task))
                            }))
                }
                _ => false,
            };
            if !incremental {
                // A new task's options may predate the observed prefix, for
                // example after an imported row moves into this project.
                scan_generation_through(root, generation, logical_root, tip, |change| {
                    collect(&mut selections, change)
                })?;
            }
        }
        let data = selections.map(|selection| selection.data);
        let [tasks, options, hot] = &data;
        let rows = anchors
            .iter()
            .map(|anchor| {
                let mut card = anchored_card(tasks, options, hot, project, anchor)?;
                for field in [
                    "runtime_task_id",
                    "acp_session_id",
                    "execution_epoch",
                    "start_state",
                    "session_task",
                    "session_root",
                    "owner_epoch",
                    "project_root",
                    "runtime_row",
                    "state",
                    "revision",
                    "blocker",
                    "updated_at",
                    "wait_reason",
                ] {
                    card.insert(field.into(), Value::Null);
                }
                Ok(Value::Object(card))
            })
            .collect::<CoreResult<Vec<_>>>()?;

        if cacheable(&data) {
            self.cursor = Some(tip.clone());
            self.data = data;
        }
        Ok(rows)
    }
}

fn cacheable(data: &[Captured; 3]) -> bool {
    let mut total = 0;
    for (task, row) in data.iter().flat_map(|table| &table.rows) {
        // The two maps each retain a copy of the task identity.
        total += 2 * task.len();
        for (key, value) in row {
            let size = if value.is_object() || value.is_array() {
                value.to_string().len()
            } else {
                value.as_str().map_or(16, str::len)
            };
            if size > DRAFT_CACHE_FIELD_BYTES {
                return false;
            }
            total += size + key.len();
        }
        if total > DRAFT_CACHE_BYTES {
            return false;
        }
    }
    true
}

#[derive(Clone, Copy)]
enum BoardScope<'a> {
    All(bool),
    Product(&'a dyn Fn() -> CoreResult<()>),
    Detail(&'a str),
    Page(i64, usize),
    Delta,
    Drafts(Option<&'a str>),
    Description(&'a str),
}

impl Store {
    /// Fetch compact board joins and activity at one committed format-13 head.
    /// None selects the authoritative legacy SQL read.
    #[cfg(test)]
    pub(crate) fn file_board_rows(
        &self,
        project: &str,
        actor: &str,
    ) -> CoreResult<Option<FileBoardRows>> {
        self.board_rows_at_head(project, actor, BoardScope::All(false), None, false)
    }

    pub(crate) fn file_product_board_rows(
        &self,
        project: &str,
        actor: &str,
        commands_pinned: bool,
        pinned: &dyn Fn() -> CoreResult<()>,
    ) -> CoreResult<Option<FileBoardRows>> {
        self.board_rows_at_head(
            project,
            actor,
            BoardScope::Product(pinned),
            None,
            commands_pinned,
        )
    }

    pub(crate) fn file_board_with_notifications(
        &self,
        project: &str,
        actor: &str,
        after: i64,
        commands_pinned: bool,
        project_metadata: bool,
    ) -> CoreResult<Option<FileBoardRows>> {
        self.board_rows_at_head(
            project,
            actor,
            BoardScope::All(project_metadata),
            Some(after),
            commands_pinned,
        )
    }

    pub(crate) fn file_project_task_page(
        &self,
        project: &str,
        actor: &str,
        after: i64,
        limit: usize,
        commands_pinned: bool,
    ) -> CoreResult<Option<FileBoardRows>> {
        self.board_rows_at_head(
            project,
            actor,
            BoardScope::Page(after, limit),
            None,
            commands_pinned,
        )
    }

    pub(crate) fn file_task_detail_rows(
        &self,
        project: &str,
        actor: &str,
        task: &str,
        commands_pinned: bool,
    ) -> CoreResult<Option<FileBoardRows>> {
        self.board_rows_at_head(
            project,
            actor,
            BoardScope::Detail(task),
            None,
            commands_pinned,
        )
    }

    /// Fetch the draft-only board directly when no task has an execution.
    /// The caller holds the owner command retirement pin, if present.
    pub(crate) fn file_draft_board_rows(
        &self,
        project: &str,
        actor: &str,
        commands_pinned: bool,
    ) -> CoreResult<Option<FileBoardRows>> {
        self.board_rows_at_head(
            project,
            actor,
            BoardScope::Drafts(None),
            None,
            commands_pinned,
        )
    }

    #[cfg(test)]
    pub(crate) fn file_draft_detail(
        &self,
        project: &str,
        actor: &str,
        task: &str,
        commands_pinned: bool,
    ) -> CoreResult<Option<FileBoardRows>> {
        self.board_rows_at_head(
            project,
            actor,
            BoardScope::Drafts(Some(task)),
            None,
            commands_pinned,
        )
    }

    pub(crate) fn file_task_description(
        &self,
        project: &str,
        actor: &str,
        task: &str,
        commands_pinned: bool,
    ) -> CoreResult<Option<(i64, i64, i64, String)>> {
        let Some(mut board) = self.board_rows_at_head(
            project,
            actor,
            BoardScope::Description(task),
            None,
            commands_pinned,
        )?
        else {
            return Ok(None);
        };
        let (version, description) = match (board.rows.as_mut_slice(), board.pending.as_slice()) {
            ([row], []) => {
                let Value::String(text) = row["full_description"].take() else {
                    return Err(INVALID);
                };
                (row["version"].as_i64().ok_or(INVALID)?, text)
            }
            ([], [draft]) => (1, draft.full_description()?),
            ([], []) => return Err(CoreError::Refused("not_found")),
            _ => return Err(INVALID),
        };
        Ok(Some((
            board.version,
            board.high_watermark,
            version,
            description,
        )))
    }

    pub(crate) fn file_board_delta(
        &self,
        project: &str,
        actor: &str,
        after: i64,
    ) -> CoreResult<Option<FileBoardRows>> {
        self.board_rows_at_head(project, actor, BoardScope::Delta, Some(after), false)
    }

    fn board_rows_at_head(
        &self,
        project: &str,
        actor: &str,
        scope: BoardScope<'_>,
        after: Option<i64>,
        commands_pinned: bool,
    ) -> CoreResult<Option<FileBoardRows>> {
        let drafts_only = matches!(scope, BoardScope::Drafts(_));
        let only = match scope {
            BoardScope::All(_)
            | BoardScope::Product(_)
            | BoardScope::Page(..)
            | BoardScope::Delta => None,
            BoardScope::Drafts(task) => task,
            BoardScope::Detail(task) | BoardScope::Description(task) => Some(task),
        };
        let Some(state) = &self.file_state else {
            return Ok(None);
        };
        let _access = self.access()?;
        let root = self.key.directory();
        let logical_root = self
            .key
            .root()
            .to_str()
            .ok_or(CoreError::Refused("invalid_project"))?;
        let checkout = self.key.checkout_root().to_string_lossy();
        let (shared, id) = {
            let replica = state
                .replica
                .lock()
                .map_err(|_| CoreError::Refused("storage_unavailable"))?;
            (replica.shared.clone(), generation(&replica.selector)?)
        };
        let headers = if commands_pinned {
            owner_commands::draft_headers(&root, project, actor, self.key.checkout_root())?
        } else {
            Vec::new()
        };
        let mut reader = shared
            .lock()
            .map_err(|_| CoreError::Refused("storage_unavailable"))?
            .as_mut()
            .and_then(|position| position.notifications.take())
            .unwrap_or_default();
        reader.refresh(&root, &id, logical_root)?;
        let notifications = after
            .map(|from| reader.board_window(project, actor, &checkout, from))
            .transpose()?
            .map(|(_, rows)| rows)
            .unwrap_or_default();
        let changed = matches!(scope, BoardScope::Delta).then(|| {
            notifications
                .iter()
                .filter(|(_, _, kind)| kind == "task")
                .map(|(_, id, _)| id.as_str())
                .collect::<HashSet<_>>()
        });
        let page = match scope {
            BoardScope::Page(after, limit) => Some((after, limit)),
            _ => None,
        };
        let anchor = reader.board_anchor(project, actor, &checkout, only, page, changed.as_ref());
        let mut pending = Vec::new();
        if anchor.is_ok() {
            for draft in headers {
                if only.is_some_and(|target| target != draft.id) {
                    continue;
                }
                match reader.task_project(&draft.id) {
                    Some(owner) if owner == project => (),
                    Some(_) => return Err(CoreError::Refused("unauthorized")),
                    None => pending.push(draft),
                }
            }
        }
        let mut facts = crate::projections::FileCardFacts::default();
        let project_metadata = matches!(scope, BoardScope::All(true) | BoardScope::Product(_));
        if project_metadata {
            for (task, owner) in reader.task_projects() {
                facts.add_project(task, owner);
            }
        }
        for (runtime, task) in reader.board_task_bindings(project) {
            facts.add_binding(runtime, task);
        }
        let tip = reader.cursor().clone();
        if let Some(position) = shared
            .lock()
            .map_err(|_| CoreError::Refused("storage_unavailable"))?
            .as_mut()
            .filter(|position| position.id == id && position.notifications.is_none())
        {
            position.notifications = Some(reader);
        }
        let (version, high_watermark, anchors) = anchor?;
        if let BoardScope::Product(pinned) = scope {
            pinned()?;
        }
        if drafts_only
            && anchors
                .iter()
                .any(|(_, _, _, execution)| execution.is_some())
        {
            return Ok(None);
        }
        let pending = super::lookup::unsettled_drafts(
            &root,
            &id,
            logical_root,
            &tip,
            project,
            actor,
            pending,
        )?;
        let (rows, _activity) = if let BoardScope::Description(task) = scope {
            // Only hydrate the requested body. Never put it in the card cache.
            let mut rows = Vec::new();
            if let [(sequence, _, version, _)] = anchors.as_slice() {
                let mut selected = [Selection::new(
                    "workspace_tasks",
                    "task_id",
                    [task],
                    &[
                        ("project_id", "project_id"),
                        ("sequence", "sequence"),
                        ("description", "full_description"),
                    ],
                )];
                scan_generation_through(&root, &id, logical_root, &tip, |change| {
                    collect(&mut selected, change)
                })?;
                let mut row = selected[0].data.rows.remove(task).ok_or(INVALID)?;
                if row["sequence"] != *sequence || row["project_id"] != project {
                    return Err(INVALID);
                }
                row.insert("version".into(), (*version).into());
                rows.push(Value::Object(row));
            }
            (rows, HashMap::new())
        } else if anchors
            .iter()
            .all(|(_, _, _, execution)| execution.is_none())
        {
            let cache = shared
                .lock()
                .map_err(|_| CoreError::Refused("storage_unavailable"))?
                .as_ref()
                .filter(|position| position.id == id)
                .map(|position| position.draft_board.clone())
                .unwrap_or_default();
            let rows = cache
                .lock()
                .map_err(|_| CoreError::Refused("storage_unavailable"))?
                .read(&root, &id, logical_root, &tip, project, &anchors)?;
            (rows, HashMap::new())
        } else {
            joined_rows(&root, &id, logical_root, &tip, project, &anchors)?
        };
        if !matches!(scope, BoardScope::Description(_) | BoardScope::Drafts(_)) {
            super::board_facts::collect(
                &root,
                &id,
                logical_root,
                &tip,
                project,
                &rows,
                &mut facts,
                project_metadata,
            )?;
        }
        Ok(Some(FileBoardRows {
            generation: id,
            cursor: tip,
            facts,
            notifications,
            version,
            high_watermark,
            rows,
            sequences: anchors
                .into_iter()
                .map(|(sequence, _, _, _)| sequence)
                .collect(),
            pending,
            #[cfg(test)]
            activity: _activity,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{
        file_state::rows::{Batch, TableRows},
        journal::tests::Scratch,
    };

    #[test]
    fn compact_draft_options_keep_owner_fields_and_exclude_attachment_bodies() -> CoreResult<()> {
        let options = Cell::Text(
            serde_json::json!({
                "planningSprintId":"sprint",
                "draftTitle":"Board title",
                "sprintMemberDefaults":{"mode":"review"},
                "checkout":{"kind":"main","existingBranch":"stable"},
                "releaseQualification":{"enabled":true},
                "attachments":[{"body":"private attachment"}]
            })
            .to_string(),
        );
        let mut selected = Row::new();
        assert_eq!(planning_sprint(&options, &mut selected)?, "sprint");
        assert_eq!(selected["draft_options"]["settings"]["mode"], "review");
        assert_eq!(
            selected["draft_options"]["checkout"]["existingBranch"],
            "stable"
        );
        assert_eq!(selected["draft_options"]["title"], "Board title");
        assert!(selected["draft_options"].get("attachments").is_none());
        let ambiguous = Cell::Text(r#"{"settings":null,"sprintMemberDefaults":{}}"#.into());
        planning_sprint(&ambiguous, &mut selected)?;
        assert_eq!(selected["draft_options"]["settingsPresent"], true);
        assert!(selected["draft_options"]["settings"].is_null());
        Ok(())
    }

    #[test]
    fn draft_cache_replays_commits_through_the_anchor_and_drops_long_text() -> CoreResult<()> {
        let scratch = Scratch::new();
        let id = uuid::Uuid::new_v4().simple().to_string();
        let root = &scratch.0;
        let snapshot = br#"{"snapshot":true,"tables":[],"sequences":null}"#;
        let create = br#"{"snapshot":false,"tables":[{"name":"workspace_task_options","columns":["rowid","task_id","options_json"],"touched":[[{"integer":1}]],"rows":[[{"integer":1},{"text":"draft"},{"text":"{}"}]]},{"name":"workspace_task_options_hot","columns":["rowid","task_id","options_json"],"touched":[[{"integer":1}]],"rows":[[{"integer":1},{"text":"draft"},{"text":"{}"}]]},{"name":"workspace_tasks","columns":["sequence","task_id","project_id","description","created_at","execution_id"],"touched":[[{"integer":1}]],"rows":[[{"integer":1},{"text":"draft"},{"text":"p"},{"text":"created"},{"text":"now"},"null"]]}],"sequences":null}"#;
        let long = "x".repeat(DRAFT_CACHE_FIELD_BYTES + 1);
        let update = serde_json::json!({
            "snapshot": false,
            "tables": [{
                "name": "workspace_tasks",
                "columns": ["sequence", "task_id", "project_id", "description", "created_at", "execution_id"],
                "touched": [[{"integer": 1}]],
                "rows": [[{"integer": 1}, {"text": "draft"}, {"text": "p"}, {"text": long}, {"text": "now"}, "null"]],
            }],
            "sequences": null,
        });
        let mut cursor = log::create(root, &id, snapshot)?;
        let mut reader = DraftBoardReader::default();
        assert!(reader
            .read(root, &id, "/project", &cursor, "p", &[])?
            .is_empty());

        log::append(root, &id, &mut cursor, create)?;
        let created = cursor.clone();
        let first = [(1, "draft".into(), 1, None)];
        assert_eq!(
            reader.read(root, &id, "/project", &created, "p", &first)?[0]["description"],
            "created"
        );
        assert_eq!(reader.cursor.as_ref(), Some(&created));

        log::append(root, &id, &mut cursor, &serde_json::to_vec(&update)?)?;
        assert_eq!(
            reader.read(root, &id, "/project", &created, "p", &first)?[0]["description"],
            "created"
        );
        let later = [(1, "draft".into(), 2, None)];
        let rows = reader.read(root, &id, "/project", &cursor, "p", &later)?;
        assert_eq!(rows[0]["description"], long);
        assert_eq!(rows[0]["version"], 2);
        assert!(reader.cursor.is_none());
        assert!(reader.data.iter().all(|table| table.rows.is_empty()));
        Ok(())
    }

    #[test]
    fn board_retains_the_anchored_rows_and_clips_large_descriptions() -> CoreResult<()> {
        let scratch = Scratch::new();
        let id = uuid::Uuid::new_v4().simple().to_string();
        let text = |value: &str| Cell::Text(value.to_owned());
        let table = |name: &str, columns: &[&str], rows| TableRows {
            name: name.into(),
            columns: columns.iter().map(|column| (*column).into()).collect(),
            touched: Vec::new(),
            rows,
        };
        let large = "é".repeat(CARD_BYTES / 2 + 1);
        let snapshot = Batch {
            snapshot: true,
            tables: vec![
                table(
                    "workspace_task_options",
                    &["rowid", "task_id", "options_json"],
                    vec![vec![Cell::Integer(1), text("draft"), text("invalid JSON")]],
                ),
                table(
                    "workspace_task_options_hot",
                    &["rowid", "task_id", "options_json"],
                    vec![vec![
                        Cell::Integer(1),
                        text("draft"),
                        text(r#"{"planningSprintId":"sprint"}"#),
                    ]],
                ),
                table(
                    "workspace_tasks",
                    &[
                        "sequence",
                        "task_id",
                        "project_id",
                        "description",
                        "created_at",
                        "execution_id",
                    ],
                    vec![
                        vec![
                            Cell::Integer(1),
                            text("draft"),
                            text("p"),
                            text(&large),
                            text("now"),
                            Cell::Null,
                        ],
                        vec![
                            Cell::Integer(2),
                            text("other"),
                            text("other-project"),
                            text("private"),
                            text("now"),
                            Cell::Null,
                        ],
                    ],
                ),
            ],
            sequences: None,
        };
        let cursor = log::create(&scratch.0, &id, &serde_json::to_vec(&snapshot)?)?;
        let (rows, activity) = joined_rows(
            &scratch.0,
            &id,
            "/project",
            &cursor,
            "p",
            &[(1, "draft".into(), 9, None)],
        )?;
        let [row] = rows.as_slice() else {
            panic!("expected the anchored draft");
        };
        assert_eq!(row["task_id"], "draft");
        assert_eq!(row["version"], 9);
        assert_eq!(row["planning_sprint_id"], "sprint");
        assert_eq!(row["file_description_truncated"], true);
        assert_eq!(
            row["description"].as_str().unwrap(),
            &large[..PREVIEW_BYTES]
        );
        assert!(row["runtime_row"].is_null());
        assert!(activity.is_empty());
        Ok(())
    }
}

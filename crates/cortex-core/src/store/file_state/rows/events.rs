//! Runtime event reads from a pinned, committed file generation.
use super::{binding::Binding, scan_changes, scan_generation, Cell, Change, Record};
use crate::{
    observability::{derived, finish_timings, TaskTimings, Timing},
    store::file_state::{generation, log, VERSION},
    CoreError, CoreResult, OpenMode, ProjectKey, Store,
};
use rusqlite::OptionalExtension;
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
    time::Duration,
};

const INVALID: CoreError = CoreError::Refused("unsupported_storage");

#[derive(Clone, Copy)]
pub enum RuntimeRouteEvent {
    Settings,
    CoordinatorRoute,
}

impl RuntimeRouteEvent {
    fn kind(self) -> &'static str {
        match self {
            Self::Settings => "NATIVE_TASK_SETTINGS",
            Self::CoordinatorRoute => "NATIVE_COORDINATOR_ROUTE",
        }
    }
}

#[derive(Default)]
pub(in crate::store::file_state) struct EventReader {
    generation: String,
    binding: Binding,
    cursor: log::Cursor,
    ids: BTreeSet<i64>,
    routes: BTreeMap<i64, (String, &'static str)>,
    by_task: BTreeMap<String, BTreeMap<&'static str, BTreeMap<i64, String>>>,
}

impl EventReader {
    fn insert(&mut self, columns: &[String], row: &[Cell]) -> CoreResult<()> {
        let field = |name| {
            super::column(columns, name)
                .and_then(|index| row.get(index))
                .ok_or(INVALID)
        };
        let id = integer(field("id")?)?;
        if !self.ids.insert(id) {
            return Err(INVALID);
        }
        let kind = match string(field("type")?)? {
            "NATIVE_TASK_SETTINGS" => RuntimeRouteEvent::Settings.kind(),
            "NATIVE_COORDINATOR_ROUTE" => RuntimeRouteEvent::CoordinatorRoute.kind(),
            _ => return Ok(()),
        };
        let task = string(field("task_id")?)?.to_owned();
        let payload = string(field("payload_json")?)?.to_owned();
        self.routes.insert(id, (task.clone(), kind));
        self.by_task
            .entry(task)
            .or_default()
            .entry(kind)
            .or_default()
            .insert(id, payload);
        Ok(())
    }

    fn remove(&mut self, id: i64) {
        self.ids.remove(&id);
        if let Some((task, kind)) = self.routes.remove(&id) {
            if let Some(types) = self.by_task.get_mut(&task) {
                if let Some(events) = types.get_mut(kind) {
                    events.remove(&id);
                    if events.is_empty() {
                        types.remove(kind);
                    }
                }
                if types.is_empty() {
                    self.by_task.remove(&task);
                }
            }
        }
    }

    fn refresh(&mut self, root: &Path, id: &str, project: &str) -> CoreResult<()> {
        if self.generation != id {
            *self = Self::default();
            self.generation = id.to_owned();
        }
        let mut binding = std::mem::take(&mut self.binding);
        let cursor = std::mem::take(&mut self.cursor);
        let mut binding_changed = false;
        if let Some(next) = scan_changes(root, id, &cursor, &mut binding, |change| {
            match change {
                Change::Reset => {
                    self.ids.clear();
                    self.routes.clear();
                    self.by_task.clear();
                    binding_changed = true;
                }
                Change::Row {
                    table: "runtime_events",
                    columns,
                    row,
                } => self.insert(columns, row)?,
                Change::Delta {
                    table: "runtime_events",
                    columns,
                    touched,
                    rows,
                } => {
                    for row in touched {
                        let [Cell::Integer(id)] = row.as_slice() else {
                            return Err(INVALID);
                        };
                        self.remove(*id);
                    }
                    for row in rows {
                        self.insert(columns, row)?;
                    }
                }
                Change::Delta {
                    table: "tasks" | "workspace_checkout_roots",
                    touched,
                    rows,
                    ..
                } => {
                    binding_changed |= !touched.is_empty() || !rows.is_empty();
                }
                _ => {}
            }
            Ok(())
        })? {
            if binding_changed {
                binding.validate(project)?;
            }
            self.cursor = cursor;
            self.cursor.advance(next);
        } else {
            if cursor.position().0 == 0 {
                return Err(CoreError::Refused("file_state_log_corrupt"));
            }
            self.cursor = cursor;
        }
        self.binding = binding;
        Ok(())
    }
}

impl Store {
    fn read_events<T>(&self, read: impl FnOnce(&EventReader) -> T) -> CoreResult<T> {
        let state = self.file_state.as_ref().ok_or(INVALID)?;
        let _access = self.access()?;
        let project = self
            .key
            .root()
            .to_str()
            .ok_or(CoreError::Refused("invalid_project"))?;
        let (shared, id) = {
            let replica = state
                .replica
                .lock()
                .map_err(|_| CoreError::Refused("storage_unavailable"))?;
            (replica.shared.clone(), generation(&replica.selector)?)
        };
        let mut reader = shared
            .lock()
            .map_err(|_| CoreError::Refused("storage_unavailable"))?
            .as_mut()
            .filter(|pos| pos.id == id)
            .and_then(|pos| pos.events.take())
            .unwrap_or_default();
        reader.refresh(&self.key.directory(), &id, project)?;
        let value = read(&reader);
        if let Some(pos) = shared
            .lock()
            .map_err(|_| CoreError::Refused("storage_unavailable"))?
            .as_mut()
            .filter(|pos| pos.id == id && pos.events.is_none())
        {
            pos.events = Some(reader);
        }
        Ok(value)
    }

    /// The latest surviving runtime event ID at a committed position.
    pub fn runtime_event_cursor(&self) -> CoreResult<i64> {
        if self.file_state.is_some() {
            return self.read_events(|events| events.ids.last().copied().unwrap_or(0));
        }
        self.read(|db| {
            Ok(db.query_row(
                "SELECT coalesce(max(id),0) FROM runtime_events",
                [],
                |row| row.get(0),
            )?)
        })
    }

    /// The newest route settings or coordinator pin for the given task.
    pub fn latest_runtime_route_event(
        &self,
        task: &str,
        kind: RuntimeRouteEvent,
    ) -> CoreResult<Option<(i64, String)>> {
        let kind = kind.kind();
        if self.file_state.is_some() {
            return self.read_events(|events| {
                let (id, payload) = events.by_task.get(task)?.get(kind)?.last_key_value()?;
                Some((*id, payload.clone()))
            });
        }
        self.read(|db| {
            Ok(db.query_row(
                "SELECT id,payload_json FROM runtime_events WHERE task_id=? AND type=? ORDER BY id DESC LIMIT 1",
                (task, kind),
                |row| Ok((row.get(0)?, row.get(1)?)),
            ).optional()?)
        })
    }
}

struct Event {
    id: i64,
    kind: String,
    actor: String,
    at: String,
    payload: CoreResult<Value>,
}

struct Observation {
    id: String,
    category: String,
    outcome: String,
    basis: String,
    assignment: Option<String>,
    attempt: Option<String>,
    detail: String,
    at: String,
}

struct RouteAudit {
    id: String,
    attempt: String,
    at: String,
    decision: String,
}

#[derive(Default)]
struct TimingRows {
    states: BTreeMap<i64, String>,
    events: BTreeMap<i64, Event>,
    observations: BTreeMap<i64, Observation>,
    dependencies: BTreeMap<i64, (i64, String, String)>,
    routes: BTreeMap<i64, RouteAudit>,
}

fn relevant(table: &str) -> bool {
    matches!(
        table,
        "runtime_tasks"
            | "runtime_events"
            | "observability_events"
            | "runtime_nodes"
            | "attempt_route_audit"
    )
}

fn integer(cell: &Cell) -> CoreResult<i64> {
    match cell {
        Cell::Integer(value) => Ok(*value),
        _ => Err(INVALID),
    }
}

fn string(cell: &Cell) -> CoreResult<&str> {
    match cell {
        Cell::Text(value) => Ok(value),
        _ => Err(INVALID),
    }
}

// Worker results can include substantial detail. Keep only the fields used
// in timing proofs and defer parse errors until the surviving version is read.
fn timing_payload(raw: &str) -> CoreResult<Value> {
    let mut payload: Value = serde_json::from_str(raw)?;
    if let Some(fields) = payload.as_object_mut() {
        fields.retain(|name, _| {
            matches!(
                name.as_str(),
                "assignment_ref"
                    | "attempt_id"
                    | "attempt"
                    | "first"
                    | "node"
                    | "revision"
                    | "risk"
                    | "previous"
                    | "state"
                    | "route_event"
                    | "delivered_at"
                    | "kind"
                    | "wait_id"
                    | "status"
                    | "decision"
                    | "producer_result"
                    | "resumed_assignment"
            )
        });
        if let Some(result) = fields
            .get_mut("producer_result")
            .and_then(Value::as_object_mut)
        {
            result.retain(|name, _| name == "event_id");
        }
    }
    Ok(payload)
}

impl TimingRows {
    fn insert(
        &mut self,
        task: &str,
        table: &str,
        columns: &[String],
        row: &[Cell],
    ) -> CoreResult<()> {
        let field = |name| {
            super::column(columns, name)
                .and_then(|i| row.get(i))
                .ok_or(INVALID)
        };
        if string(field("task_id")?)? != task {
            return Ok(());
        }
        let text = |name| string(field(name)?).map(str::to_owned);
        let optional = |name| match field(name)? {
            Cell::Null => Ok(None),
            cell => string(cell).map(|value| Some(value.to_owned())),
        };
        let key = integer(field(if table == "runtime_events" {
            "id"
        } else {
            "rowid"
        })?)?;
        let duplicate = match table {
            "runtime_tasks" => self.states.insert(key, text("state")?).is_some(),
            "runtime_events" => {
                let kind = text("type")?;
                if !matches!(
                    kind.as_str(),
                    "ASSIGNMENT_CREATED"
                        | "TASK_STATE_CHANGED"
                        | "NATIVE_ATTEMPT_DELIVERY"
                        | "WORKER_COMPLETED"
                        | "WORKER_FAILED"
                        | "REVIEW_STARTED"
                        | "NATIVE_WORKER_CAPACITY_WAITING"
                        | "NATIVE_WORKER_CAPACITY_WAIT_ENDED"
                        | "NATIVE_ROUTE_SELECTED"
                        | "WORKER_WAIT_CHANGED"
                ) {
                    return Ok(());
                }
                self.events
                    .insert(
                        key,
                        Event {
                            id: key,
                            kind,
                            actor: text("actor")?,
                            at: text("created_at")?,
                            payload: timing_payload(string(field("payload_json")?)?),
                        },
                    )
                    .is_some()
            }
            "observability_events" => self
                .observations
                .insert(
                    key,
                    Observation {
                        id: text("id")?,
                        category: text("category")?,
                        outcome: text("outcome")?,
                        basis: text("basis")?,
                        assignment: optional("assignment_ref")?,
                        attempt: optional("attempt_id")?,
                        detail: text("detail_json")?,
                        at: text("created_at")?,
                    },
                )
                .is_some(),
            "runtime_nodes" => self
                .dependencies
                .insert(
                    key,
                    (
                        integer(field("revision")?)?,
                        text("node_id")?,
                        text("dependencies_json")?,
                    ),
                )
                .is_some(),
            "attempt_route_audit" => self
                .routes
                .insert(
                    key,
                    RouteAudit {
                        id: text("id")?,
                        attempt: text("attempt_id")?,
                        at: text("recorded_at")?,
                        decision: text("decision_detail_json")?,
                    },
                )
                .is_some(),
            _ => return Err(INVALID),
        };
        if duplicate {
            return Err(INVALID);
        }
        Ok(())
    }

    fn remove(&mut self, table: &str, touched: &[Record]) -> CoreResult<()> {
        for row in touched {
            let [Cell::Integer(key)] = row.as_slice() else {
                return Err(INVALID);
            };
            match table {
                "runtime_tasks" => {
                    self.states.remove(key);
                }
                "runtime_events" => {
                    self.events.remove(key);
                }
                "observability_events" => {
                    self.observations.remove(key);
                }
                "runtime_nodes" => {
                    self.dependencies.remove(key);
                }
                "attempt_route_audit" => {
                    self.routes.remove(key);
                }
                _ => return Err(INVALID),
            }
        }
        Ok(())
    }
}

fn timing_rows(root: &Path, id: &str, project: &str, task: &str) -> CoreResult<TimingRows> {
    let mut result = TimingRows::default();
    scan_generation(root, id, project, |change| {
        match change {
            Change::Reset => result = TimingRows::default(),
            Change::Row {
                table,
                columns,
                row,
            } if relevant(table) => result.insert(task, table, columns, row)?,
            Change::Delta {
                table,
                columns,
                touched,
                rows,
            } if relevant(table) => {
                result.remove(table, touched)?;
                for row in rows {
                    result.insert(task, table, columns, row)?;
                }
            }
            _ => {}
        }
        Ok(())
    })?;
    Ok(result)
}

impl Store {
    /// Read timings without building a cold format-13 SQL projection.
    /// A legacy selector returns None so the caller can use its normal reader.
    pub fn materialized_task_timings(
        key: ProjectKey,
        task: &str,
    ) -> CoreResult<Option<TaskTimings>> {
        let selector = Self::open_selector(
            key,
            OpenMode::LiveReadOnly,
            crate::store::READ_ACCESS_WAIT,
            Duration::from_secs(15),
        )?;
        if selector.version != VERSION {
            return Ok(None);
        }
        let project = selector
            .key
            .root()
            .to_str()
            .ok_or(CoreError::Refused("invalid_project"))?;
        let id = generation(&selector.db)?;
        file_timings(
            task,
            timing_rows(&selector.key.directory(), &id, project, task)?,
        )
        .map(Some)
    }
}

struct TimedEvent {
    id: i64,
    kind: String,
    actor: String,
    at: String,
    data: Value,
}

impl TimedEvent {
    fn boundary(&self) -> (String, String) {
        (self.at.clone(), format!("runtime:{}", self.id))
    }

    fn text(&self, field: &str) -> Option<&str> {
        self.data[field].as_str()
    }

    fn assignment(&self) -> Option<&str> {
        self.text("assignment_ref")
    }

    fn attempt_pair(&self, field: &str) -> Option<(&str, &str)> {
        Some((self.assignment()?, self.text(field)?))
    }

    fn first_delivery(&self) -> bool {
        self.kind == "NATIVE_ATTEMPT_DELIVERY"
            && (self.data["first"] == true || self.data["first"].as_f64() == Some(1.0))
    }
}

fn add(
    intervals: &mut Vec<Timing>,
    category: &str,
    outcome: &str,
    begin: &TimedEvent,
    end: &TimedEvent,
    binding: (Option<&str>, Option<&str>),
) {
    if let Some(mut item) = derived(category, outcome, begin.boundary(), end.boundary()) {
        item.assignment_ref = binding.0.map(str::to_owned);
        item.attempt_id = binding.1.map(str::to_owned);
        intervals.push(item);
    }
}

fn file_timings(task: &str, rows: TimingRows) -> CoreResult<TaskTimings> {
    let mut states = rows.states.into_values();
    let state = states
        .next()
        .ok_or(CoreError::Refused("timing_task_missing"))?;
    if states.next().is_some() {
        return Err(INVALID);
    }
    let mut intervals = Vec::new();
    for row in rows.observations.into_values() {
        if row.basis != "observed"
            || !matches!(
                row.category.as_str(),
                "engine_launch"
                    | "capacity_wait"
                    | "handoff_preparation"
                    | "planning_turn"
                    | "worker_turn"
                    | "review_turn"
                    | "reconciliation_turn"
                    | "verification_run"
            )
            || !matches!(row.outcome.as_str(), "returned" | "error" | "waiting")
        {
            continue;
        }
        let Some(duration_ms) = serde_json::from_str::<Value>(&row.detail)
            .ok()
            .and_then(|value| value["duration_ms"].as_u64())
        else {
            continue;
        };
        intervals.push(Timing {
            category: row.category,
            outcome: row.outcome,
            ended_at: row.at,
            assignment_ref: row.assignment,
            attempt_id: row.attempt,
            source: vec![format!("observation:{}", row.id)],
            basis: "observed",
            duration_ms,
            node_id: None,
            revision: None,
        });
    }

    let events = rows
        .events
        .into_iter()
        .map(|(id, row)| {
            Ok((
                id,
                TimedEvent {
                    id: row.id,
                    kind: row.kind,
                    actor: row.actor,
                    at: row.at,
                    data: row.payload?,
                },
            ))
        })
        .collect::<CoreResult<BTreeMap<_, _>>>()?;
    let mut claims = BTreeMap::new();
    let mut graph_claims = BTreeMap::<_, Vec<_>>::new();
    let mut reviews_by_assignment = BTreeMap::new();
    let mut prior = None::<(&str, &TimedEvent)>;
    for event in events.values() {
        match event.kind.as_str() {
            "ASSIGNMENT_CREATED" => {
                if let (Some(assignment), Some(node), Some(revision)) = (
                    event.assignment(),
                    event.text("node"),
                    event.data["revision"].as_i64(),
                ) {
                    let claim = Some((node.to_owned(), revision));
                    claims
                        .entry(assignment.to_owned())
                        .and_modify(|previous| {
                            if *previous != claim {
                                *previous = None;
                            }
                        })
                        .or_insert(claim);
                    graph_claims
                        .entry((revision, node))
                        .or_default()
                        .push(event);
                }
            }
            "REVIEW_STARTED" => {
                if let Some(assignment) = event.assignment() {
                    reviews_by_assignment.entry(assignment).or_insert(event);
                }
            }
            "TASK_STATE_CHANGED" => {
                let from = event.text("previous");
                let to = event.text("state");
                if from.is_some() && from == to {
                    continue;
                }
                if let (Some((state, begin)), Some(outcome)) =
                    (prior.filter(|(state, _)| Some(*state) == from), to)
                {
                    let category = match state {
                        "PLANNING" => Some("planning"),
                        "EXECUTING" => Some("execution"),
                        "REVIEWING" => Some("reviewing"),
                        "VERIFYING" => Some("verification"),
                        "RECONCILING" => Some("reconciliation"),
                        _ => None,
                    };
                    if let Some(category) = category {
                        add(
                            &mut intervals,
                            category,
                            outcome,
                            begin,
                            event,
                            (None, None),
                        );
                    }
                }
                prior = to.map(|state| (state, event));
            }
            _ => {}
        }
    }

    let mut cycles = BTreeMap::<_, &TimedEvent>::new();
    for (assignment, event) in reviews_by_assignment {
        let key = match (event.data["revision"].as_i64(), event.text("node")) {
            (Some(revision), Some(node)) => (Some(revision), node),
            _ => (None, assignment),
        };
        cycles
            .entry(key)
            .and_modify(|first| {
                if event.id < first.id {
                    *first = event;
                }
            })
            .or_insert(event);
    }
    let mut risks = BTreeMap::new();
    for event in cycles.into_values() {
        let risk = match event.text("risk") {
            Some(known @ ("low" | "standard" | "high")) => known,
            _ => "unobserved",
        };
        *risks.entry(risk.to_owned()).or_default() += 1;
    }

    let mut deliveries = BTreeMap::<_, Vec<_>>::new();
    let mut deliveries_by_assignment = BTreeMap::<_, Vec<_>>::new();
    let mut reviewed = BTreeMap::new();
    let mut slot_waits = BTreeMap::new();
    let mut seen_ends = BTreeMap::new();
    let mut exact_workers = BTreeMap::<_, Option<(&TimedEvent, &TimedEvent)>>::new();
    let mut completed_by_assignment = BTreeMap::<_, Vec<_>>::new();
    let mut waits = BTreeMap::<_, &TimedEvent>::new();
    for event in events.values() {
        let kind = event.kind.as_str();
        if kind == "WORKER_WAIT_CHANGED"
            && event.actor == "runtime"
            && event.text("kind") == Some("dependency")
        {
            if let Some(wait) = event.text("wait_id") {
                if let Some(status) = event.text("status") {
                    waits.entry((wait, status)).or_insert(event);
                }
                if event.text("decision") == Some("linked") {
                    waits.entry((wait, "$linked")).or_insert(event);
                }
            }
        }
        let Some(assignment) = event.assignment() else {
            continue;
        };
        if event.first_delivery() {
            deliveries_by_assignment
                .entry(assignment)
                .or_default()
                .push(event);
            if let Some(pair) = event.attempt_pair("attempt") {
                deliveries.entry(pair).or_default().push(event);
            }
        }
        let (begin, category) = match kind {
            "REVIEW_STARTED" => {
                reviewed.insert(assignment, event);
                continue;
            }
            "NATIVE_WORKER_CAPACITY_WAITING" => {
                slot_waits.insert(assignment, event);
                continue;
            }
            "WORKER_COMPLETED" | "WORKER_FAILED" => {
                let matching = event
                    .attempt_pair("attempt_id")
                    .and_then(|pair| deliveries.get(&pair));
                // The first result of this type after the review start is the
                // only candidate, even if it has no matching prior delivery.
                if let Some(begin) = reviewed.get(assignment) {
                    seen_ends.entry((begin.id, kind)).or_insert(event.id);
                }
                let Some(matching) = matching else {
                    continue;
                };
                let attempt = event.text("attempt_id").ok_or(INVALID)?;
                let exact = match matching.as_slice() {
                    [start] => Some((*start, event)),
                    _ => None,
                };
                exact_workers
                    .entry(attempt)
                    .and_modify(|prior| *prior = None)
                    .or_insert(exact);
                if kind == "WORKER_COMPLETED" {
                    completed_by_assignment
                        .entry(assignment)
                        .or_default()
                        .push(event);
                }
                (reviewed.get(assignment), "review_cycle")
            }
            "NATIVE_WORKER_CAPACITY_WAIT_ENDED" => (slot_waits.get(assignment), "slot_wait"),
            _ => continue,
        };
        if let Some(begin) =
            begin.filter(|begin| *seen_ends.entry((begin.id, kind)).or_insert(event.id) == event.id)
        {
            add(
                &mut intervals,
                category,
                kind,
                begin,
                event,
                (Some(assignment), event.text("attempt_id")),
            );
        }
    }
    for (begin, end) in exact_workers.into_values().flatten() {
        add(
            &mut intervals,
            "worker",
            &end.kind,
            begin,
            end,
            (end.assignment(), end.text("attempt_id")),
        );
    }

    for audit in rows.routes.into_values() {
        let decision: Value = serde_json::from_str(&audit.decision)?;
        if decision["source"] != "NATIVE_ROUTE_SELECTED" {
            continue;
        }
        let Some(route) = decision["route_event"]
            .as_i64()
            .and_then(|id| events.get(&id))
            .filter(|event| event.kind == "NATIVE_ROUTE_SELECTED")
        else {
            continue;
        };
        let Some(matching) = route
            .assignment()
            .and_then(|assignment| deliveries.get(&(assignment, audit.attempt.as_str())))
        else {
            continue;
        };
        for delivery in matching.iter().filter(|d| {
            d.id > route.id
                && d.data["route_event"].as_i64() == Some(route.id)
                && d.text("delivered_at") == Some(audit.at.as_str())
        }) {
            if let Some(mut timing) = derived(
                "dispatch_to_delivery",
                "recorded",
                route.boundary(),
                (audit.at.clone(), format!("route_audit:{}", audit.id)),
            ) {
                timing.assignment_ref = delivery.assignment().map(str::to_owned);
                timing.attempt_id = Some(audit.attempt.clone());
                intervals.push(timing);
            }
        }
    }

    for (_, (revision, node, raw)) in rows.dependencies {
        let Some(consumer_claims) = graph_claims.get(&(revision, node.as_str())) else {
            continue;
        };
        let dependencies: Value = serde_json::from_str(&raw)?;
        let dependency_rows: Vec<_> = match &dependencies {
            Value::Array(values) => values.iter().collect(),
            Value::Object(values) => values.values().collect(),
            value => vec![value],
        };
        for claim in consumer_claims {
            let Some(deliveries) = claim
                .assignment()
                .and_then(|a| deliveries_by_assignment.get(a))
            else {
                continue;
            };
            for dependency in dependency_rows.iter().filter_map(|value| value.as_str()) {
                let Some(producer_claims) = graph_claims.get(&(revision, dependency)) else {
                    continue;
                };
                let result = producer_claims
                    .iter()
                    .filter_map(|producer| {
                        let results = completed_by_assignment.get(producer.assignment()?)?;
                        let end = results.partition_point(|event| event.id < claim.id);
                        end.checked_sub(1)
                            .map(|pos| results[pos])
                            .filter(|result| result.id > producer.id)
                    })
                    .max_by_key(|event| event.id);
                if let Some(result) = result {
                    for &delivery in deliveries.iter().filter(|event| event.id > claim.id) {
                        add(
                            &mut intervals,
                            "dependency_handoff",
                            "recorded",
                            result,
                            delivery,
                            (claim.assignment(), delivery.text("attempt")),
                        );
                    }
                }
            }
        }
    }

    for (&(wait, status), &event) in &waits {
        match status {
            "$linked" => {
                if let Some(&signal) = waits.get(&(wait, "signalled")).filter(|s| s.id < event.id) {
                    add(
                        &mut intervals,
                        "dependency_decision",
                        "recorded",
                        signal,
                        event,
                        (signal.assignment(), signal.text("attempt_id")),
                    );
                }
            }
            "parked" => {
                if let Some(&first) = waits.get(&(wait, "checkpoint")) {
                    add(
                        &mut intervals,
                        "dependency_checkpoint",
                        "recorded",
                        first,
                        event,
                        (event.assignment(), event.text("attempt_id")),
                    );
                }
            }
            "continued" | "resumed" => {
                let Some(producer) = event.data["producer_result"]["event_id"]
                    .as_i64()
                    .and_then(|id| events.get(&id))
                    .filter(|e| e.kind == "WORKER_COMPLETED")
                else {
                    continue;
                };
                if status == "resumed" {
                    if producer.id < event.id {
                        add(
                            &mut intervals,
                            "dependency_handoff",
                            "recorded",
                            producer,
                            event,
                            (event.assignment(), event.text("attempt_id")),
                        );
                    }
                } else if let Some(deliveries) = event
                    .text("resumed_assignment")
                    .and_then(|a| deliveries_by_assignment.get(a))
                {
                    for &delivery in deliveries
                        .iter()
                        .filter(|d| d.actor == "runtime" && d.id > event.id.max(producer.id))
                    {
                        add(
                            &mut intervals,
                            "dependency_handoff",
                            "recorded",
                            producer,
                            delivery,
                            (delivery.assignment(), delivery.text("attempt")),
                        );
                    }
                }
            }
            _ => {}
        }
    }
    Ok(finish_timings(task, state, claims, risks, intervals))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{lifecycle::TaskMachine, store::journal::tests::Scratch, StoreChannel};

    #[test]
    fn event_readers_follow_committed_replacements_and_deletions() -> CoreResult<()> {
        let scratch = Scratch::new();
        let key = ProjectKey::new(&scratch.0, StoreChannel::Dev)?;
        let store = Store::open_checked(
            key,
            OpenMode::Initialize,
            Duration::ZERO,
            Duration::ZERO,
            None,
            true,
        )?
        .expect("workspace activation returns a store");
        for task in ["target", "other"] {
            TaskMachine::new(&store).create(task, "goal", "owner")?;
        }
        let insert = |task, kind, value: &str| {
            store.write(|db| {
                db.execute(
                    "INSERT INTO runtime_events(task_id,type,actor,payload_json,created_at)
                     VALUES (?,?,'runtime',?,'2026-11-20T10:00:00+00:00')",
                    (task, kind, value),
                )?;
                Ok(db.last_insert_rowid())
            })
        };
        let first = insert("target", "NATIVE_TASK_SETTINGS", r#"{"version":1}"#)?;
        let second = insert("target", "NATIVE_TASK_SETTINGS", r#"{"version":2}"#)?;
        let other = insert("other", "NATIVE_TASK_SETTINGS", r#"{"version":3}"#)?;
        let latest = || store.latest_runtime_route_event("target", RuntimeRouteEvent::Settings);
        assert_eq!(store.runtime_event_cursor()?, other);
        assert_eq!(latest()?, Some((second, r#"{"version":2}"#.into())));

        store.write(|db| {
            db.execute(
                "DELETE FROM runtime_events WHERE id IN (?,?)",
                (second, other),
            )?;
            db.execute(
                "UPDATE runtime_events SET payload_json=? WHERE id=?",
                (r#"{"version":4}"#, first),
            )?;
            Ok(())
        })?;
        assert_eq!(store.runtime_event_cursor()?, first);
        assert_eq!(latest()?, Some((first, r#"{"version":4}"#.into())));
        Ok(())
    }

}

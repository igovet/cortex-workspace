//! Task-scoped runtime facts used to interpret retained conversation rows.
use super::{column, Cell, Change};
use crate::{CoreError, CoreResult};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, HashMap};

const INVALID: CoreError = CoreError::Refused("unsupported_storage");

struct TaskRows<V> {
    tasks: HashMap<String, BTreeMap<i64, V>>,
    owners: HashMap<i64, String>,
}

impl<V> Default for TaskRows<V> {
    fn default() -> Self {
        Self {
            tasks: HashMap::new(),
            owners: HashMap::new(),
        }
    }
}

impl<V> TaskRows<V> {
    fn remove(&mut self, key: &i64) {
        if let Some(task) = self.owners.remove(key) {
            if let Some(rows) = self.tasks.get_mut(&task) {
                rows.remove(key);
                if rows.is_empty() {
                    self.tasks.remove(&task);
                }
            }
        }
    }

    fn insert(&mut self, task: &str, key: i64, value: V) {
        if let Some(previous) = self.owners.get(&key) {
            if previous != task {
                self.remove(&key);
            }
        }
        self.owners.insert(key, task.to_owned());
        self.tasks
            .entry(task.to_owned())
            .or_default()
            .insert(key, value);
    }

    fn values(&self, task: &str) -> impl DoubleEndedIterator<Item = &V> {
        self.tasks.get(task).into_iter().flat_map(BTreeMap::values)
    }
}

#[derive(Default)]
pub(crate) struct HistoryMetadata {
    events: TaskRows<DisplayEvent>,
    provisions: TaskRows<DisplayChannel>,
    channels: TaskRows<DisplayChannel>,
    requests: TaskRows<(String, String)>,
    answers: TaskRows<(String, String)>,
}

pub(crate) struct DisplayEvent {
    pub(crate) id: i64,
    pub(crate) kind: &'static str,
    pub(crate) at: String,
    pub(crate) runtime: bool,
    pub(crate) runtime_or_legacy: bool,
    pub(crate) data: Value,
    pub(crate) publication_digest: Option<String>,
}

pub(crate) struct DisplayChannel {
    pub(crate) channel: Option<String>,
    pub(crate) attempt: Option<String>,
    pub(crate) assignment: Option<String>,
    pub(crate) role: String,
}

struct Fields<'a>(&'a [String], &'a [Cell]);

impl<'a> Fields<'a> {
    fn get(&self, name: &str) -> CoreResult<&'a Cell> {
        column(self.0, name)
            .and_then(|i| self.1.get(i))
            .ok_or(INVALID)
    }

    fn optional_text(&self, name: &str) -> CoreResult<Option<&'a str>> {
        match self.get(name)? {
            Cell::Text(text) => Ok(Some(text)),
            Cell::Null => Ok(None),
            _ => Err(INVALID),
        }
    }

    fn text(&self, name: &str) -> CoreResult<&'a str> {
        self.optional_text(name)?.ok_or(INVALID)
    }

    fn integer(&self, name: &str) -> CoreResult<i64> {
        match self.get(name)? {
            Cell::Integer(value) => Ok(*value),
            _ => Err(INVALID),
        }
    }
}

// Keep only the fields the display reads. In particular, delivery events can
// contain full prompts, and synthesis events can contain full report bodies.
fn event_fields(kind: &str) -> Option<(&'static str, &'static [&'static str])> {
    Some(match kind {
        "ANSWER_SUBMITTED" => ("ANSWER_SUBMITTED", &[]),
        "SYNTHESIS_RUNTIME_COMPOSED" => ("SYNTHESIS_RUNTIME_COMPOSED", &[]),
        "SYNTHESIS_SUBMITTED" => ("SYNTHESIS_SUBMITTED", &[]),
        "TASK_REOPENED" => ("TASK_REOPENED", &[]),
        "TASK_STATE_CHANGED" => ("TASK_STATE_CHANGED", &["state", "previous"]),
        "USER_QUESTION_REQUESTED" => (
            "USER_QUESTION_REQUESTED",
            &[
                "channel_id",
                "question_id",
                "workspace_conversation_anchor",
                "questions",
            ],
        ),
        "USER_ANSWER_RECEIVED" => ("USER_ANSWER_RECEIVED", &["question_id"]),
        "NATIVE_TURN_SETTLED" => ("NATIVE_TURN_SETTLED", &["channel_id", "stop_reason"]),
        "NATIVE_SESSION_CONFIGURED" => (
            "NATIVE_SESSION_CONFIGURED",
            &[
                "channel_id",
                "engine",
                "model",
                "model_label",
                "parameters",
                "engine_session_ref",
            ],
        ),
        "NATIVE_ATTEMPT_DELIVERY" => (
            "NATIVE_ATTEMPT_DELIVERY",
            &[
                "attempt",
                "assignment_ref",
                "role",
                "profile",
                "competency_modules",
            ],
        ),
        "WORKER_FAILED" => (
            "WORKER_FAILED",
            &["attempt_id", "assignment_ref", "failure_class"],
        ),
        "WORKER_COMPLETED" => ("WORKER_COMPLETED", &["attempt_id", "assignment_ref"]),
        "ATTEMPT_ENDED" => (
            "ATTEMPT_ENDED",
            &[
                "attempt",
                "assignment_ref",
                "failure_class",
                "cause",
                "ending",
            ],
        ),
        "NATIVE_COMMAND_STARTED" => ("NATIVE_COMMAND_STARTED", &["channel_id", "ref", "argv"]),
        "NATIVE_COMMAND_FINISHED" => ("NATIVE_COMMAND_FINISHED", &["receipt"]),
        "REPORT_PAGE_READ" => ("REPORT_PAGE_READ", &["channel_id", "report_id"]),
        "NATIVE_PROJECT_WRITTEN" => (
            "NATIVE_PROJECT_WRITTEN",
            &["channel_id", "operation", "path"],
        ),
        _ => return None,
    })
}

fn compact_field(key: &str, value: Value) -> Value {
    match key {
        "questions" | "competency_modules" => {
            let item_key = if key == "questions" {
                "question_id"
            } else {
                "id"
            };
            let Value::Array(items) = value else {
                return Value::Null;
            };
            Value::Array(
                items
                    .into_iter()
                    .filter(Value::is_object)
                    .map(|item| Value::Object(select_fields(item, &[item_key])))
                    .collect(),
            )
        }
        "receipt" => Value::Object(select_fields(value, &["tool_call_ref", "argv"])),
        "ending" => Value::Object(select_fields(value, &["last_refusal"])),
        "parameters" => Value::Object(select_fields(
            value,
            &["thought_level", "effort", "reasoning_effort"],
        )),
        "workspace_conversation_anchor" => {
            Value::Object(select_fields(value, &["session", "sequence"]))
        }
        _ => value,
    }
}

fn select_fields(mut value: Value, keys: &[&str]) -> Map<String, Value> {
    let Some(object) = value.as_object_mut() else {
        return Map::new();
    };
    keys.iter()
        .filter_map(|&key| {
            object
                .remove(key)
                .map(|value| (key.to_owned(), compact_field(key, value)))
        })
        .collect()
}

impl HistoryMetadata {
    pub(super) fn observe(&mut self, change: &Change<'_>) -> CoreResult<()> {
        match change {
            Change::Reset => *self = Self::default(),
            Change::Row {
                table,
                columns,
                row,
            } => self.insert(table, Fields(columns, row))?,
            Change::Delta {
                table,
                columns,
                touched,
                rows,
            } => {
                for key in *touched {
                    match (*table, key.as_slice()) {
                        ("runtime_events", [Cell::Integer(id)]) => self.events.remove(id),
                        ("trusted_channels", [Cell::Integer(id)]) => self.channels.remove(id),
                        ("delegation_provisioning", [Cell::Integer(id)]) => {
                            self.provisions.remove(id)
                        }
                        ("pending_questions", [Cell::Integer(id)]) => self.answers.remove(id),
                        ("runtime_requests", [Cell::Integer(id)]) => self.requests.remove(id),
                        (
                            "runtime_events"
                            | "trusted_channels"
                            | "delegation_provisioning"
                            | "pending_questions"
                            | "runtime_requests",
                            _,
                        ) => return Err(INVALID),
                        _ => break,
                    }
                }
                for row in *rows {
                    self.insert(table, Fields(columns, row))?;
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn insert(&mut self, table: &str, row: Fields<'_>) -> CoreResult<()> {
        match table {
            "runtime_events" => {
                let Some((kind, keys)) = event_fields(row.text("type")?) else {
                    return Ok(());
                };
                let task = row.text("task_id")?;
                let id = row.integer("id")?;
                let actor = row.optional_text("actor")?;
                let Ok(value) = serde_json::from_str::<Value>(row.text("payload_json")?) else {
                    return Ok(());
                };
                let publication_digest = match kind {
                    "ANSWER_SUBMITTED" | "SYNTHESIS_RUNTIME_COMPOSED" | "SYNTHESIS_SUBMITTED" => {
                        value["text"]
                            .as_str()
                            .map(|text| crate::digest(text.as_bytes()))
                    }
                    _ => None,
                };
                self.events.insert(
                    task,
                    id,
                    DisplayEvent {
                        id,
                        kind,
                        at: row.text("created_at")?.to_owned(),
                        runtime: actor == Some("runtime"),
                        runtime_or_legacy: matches!(actor, Some("runtime") | None),
                        data: Value::Object(select_fields(value, keys)),
                        publication_digest,
                    },
                );
            }
            "trusted_channels" | "delegation_provisioning" => {
                let (index, role) = if table == "trusted_channels" {
                    (&mut self.channels, "role")
                } else {
                    (&mut self.provisions, "role_id")
                };
                index.insert(
                    row.text("task_id")?,
                    row.integer("rowid")?,
                    DisplayChannel {
                        channel: row.optional_text("channel_id")?.map(str::to_owned),
                        attempt: row.optional_text("attempt_id")?.map(str::to_owned),
                        assignment: row.optional_text("assignment_id")?.map(str::to_owned),
                        role: row.text(role)?.to_owned(),
                    },
                );
            }
            "runtime_requests" if row.text("operation")? == "user_question_request" => {
                let task = row.text("task_id")?;
                let actor = row.text("actor")?;
                let Ok(value) = serde_json::from_str::<Value>(row.text("result_json")?) else {
                    return Ok(());
                };
                if let Some(question) = value["question_id"].as_str() {
                    self.requests.insert(
                        task,
                        row.integer("rowid")?,
                        (actor.to_owned(), question.to_owned()),
                    );
                }
            }
            "pending_questions" => {
                if let Some(at) = row.optional_text("answered_at")? {
                    let id = row.text("id")?;
                    self.answers.insert(
                        row.text("task_id")?,
                        row.integer("rowid")?,
                        (id.to_owned(), at.to_owned()),
                    );
                }
            }
            _ => {}
        }
        Ok(())
    }

    pub(crate) fn events(&self, task: &str) -> impl DoubleEndedIterator<Item = &DisplayEvent> {
        self.events.values(task)
    }

    pub(crate) fn provisions(&self, task: &str) -> impl Iterator<Item = &DisplayChannel> {
        self.provisions.values(task)
    }

    pub(crate) fn channels(&self, task: &str) -> impl Iterator<Item = &DisplayChannel> {
        self.channels.values(task)
    }

    pub(crate) fn question_request(&self, task: &str, channel: &str, question: &str) -> bool {
        self.requests
            .values(task)
            .any(|(actor, id)| actor == channel && id == question)
    }

    pub(crate) fn answered_by(&self, task: &str, question: &str, until: &str) -> bool {
        self.answers
            .values(task)
            .any(|(id, at)| id == question && at.as_str() <= until)
    }
}

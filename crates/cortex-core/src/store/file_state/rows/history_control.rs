//! Decision cards and their conversation positions from the pinned history generation.

use super::{column, Cell, Change, Record};
use crate::{
    lifecycle::{domain, waits},
    permission_decisions as permission,
    workspace::control::{decision_revision, history_follow_page},
    CoreError, CoreResult,
};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use workspace_protocol::core::Version;

const INVALID: CoreError = CoreError::Refused("unsupported_storage");
mod facts;

#[derive(Default)]
pub(crate) struct HistoryControl {
    tables: HashMap<String, Table>,
}

#[derive(Default)]
struct Table {
    columns: Vec<String>,
    task_rows: HashMap<String, BTreeMap<i64, Record>>,
    tasks: HashMap<i64, String>,
}

struct Row<'a> {
    id: i64,
    columns: &'a [String],
    cells: &'a [Cell],
}

impl Row<'_> {
    fn field(&self, name: &str) -> CoreResult<&Cell> {
        column(self.columns, name)
            .and_then(|index| self.cells.get(index))
            .ok_or(INVALID)
    }

    fn optional(&self, name: &str) -> CoreResult<Option<&str>> {
        match self.field(name)? {
            Cell::Text(text) => Ok(Some(text)),
            Cell::Null => Ok(None),
            _ => Err(INVALID),
        }
    }

    fn text(&self, name: &str) -> CoreResult<&str> {
        self.optional(name)?.ok_or(INVALID)
    }

    fn integer(&self, name: &str) -> CoreResult<i64> {
        match self.field(name)? {
            Cell::Integer(value) => Ok(*value),
            _ => Err(INVALID),
        }
    }
}

impl Table {
    fn remove(&mut self, id: i64) {
        if let Some(task) = self.tasks.remove(&id) {
            if let Some(rows) = self.task_rows.get_mut(&task) {
                rows.remove(&id);
                if rows.is_empty() {
                    self.task_rows.remove(&task);
                }
            }
        }
    }

    fn insert(&mut self, table: &str, columns: &[String], cells: &[Cell]) -> CoreResult<()> {
        let row = Row {
            id: 0,
            columns,
            cells,
        };
        if table == "runtime_events" && !retained_event(row.text("type")?) {
            return Ok(());
        }
        let id = row.integer(if table == "runtime_events" {
            "id"
        } else {
            "rowid"
        })?;
        let task = row.text("task_id")?;
        let retained = retained_columns(table);
        if self.columns.is_empty() {
            self.columns = retained.iter().map(|name| (*name).to_owned()).collect();
        }
        let cells = retained
            .iter()
            .map(|&name| {
                let field = row.field(name)?;
                if table == "runtime_nodes" && name == "result_json" && *field != Cell::Null {
                    return Ok(Cell::Text(String::new()));
                }
                if table == "runtime_events" && name == "payload_json" {
                    let kind = row.text("type")?;
                    if matches!(kind, "WORKER_FAILED" | "WORKER_COMPLETED" | "ASSIGNMENT_CREATED") {
                        let p: Value = serde_json::from_str(row.text(name)?)?;
                        let retained = match kind {
                            "ASSIGNMENT_CREATED" => json!({"revision":p["revision"],"node":p["node"],"assignment_ref":p["assignment_ref"]}),
                            _ => json!({"assignment_ref":p["assignment_ref"],"result":if p["result"].is_object(){json!({})}else{Value::Null}}),
                        };
                        return Ok(Cell::Text(retained.to_string()));
                    }
                }
                Ok(field.clone())
            })
            .collect::<CoreResult<_>>()?;
        if self.tasks.contains_key(&id) {
            return Err(INVALID);
        }
        self.tasks.insert(id, task.to_owned());
        self.task_rows
            .entry(task.to_owned())
            .or_default()
            .insert(id, cells);
        Ok(())
    }
}

fn retained_event(kind: &str) -> bool {
    matches!(
        kind,
        "TASK_CREATED"
            | "NATIVE_TASK_ADOPTED"
            | "NATIVE_TASK_SETTINGS"
            | "NATIVE_START_ADMITTED"
            | "OWNER_TASK_PAUSED"
            | "USER_QUESTION_REQUESTED"
            | "RUNTIME_DELIVERY_INPUT_REQUESTED"
            | "NATIVE_PERMISSION_DECISION_OPENED"
            | "NATIVE_PERMISSION_DECISION_WITHDRAWN"
            | "WORKER_WAIT_CHANGED"
            | "USER_ANSWER_ATTACHMENTS"
            | "NATIVE_QUESTION_ANSWERED"
            | "ASSIGNMENT_CREATED"
            | "WORKER_FAILED"
            | "WORKER_COMPLETED"
            | "PLAN_ACCEPTED"
            | "PLAN_AMENDED"
            | "TASK_REOPENED"
            | "REVIEW_OUTCOMES_OUTSIDE_PLAN"
            | "SPRINT_PLANNING_BOUND"
            | "OWNER_DECISION_REQUIRED"
            | "WORKER_QUESTION_MEDIATION_FAILED"
            | "WORKER_QUESTION_SOURCE_RECORDED"
            | "OWNER_QUESTION_SCOPE_RECORDED"
    )
}

fn retained_columns(table: &str) -> &'static [&'static str] {
    match table {
        "runtime_events" => &["type", "payload_json", "created_at", "actor"],
        "runtime_tasks" => &["state", "revision"],
        "runtime_nodes" => &[
            "assignment_ref",
            "node_id",
            "revision",
            "status",
            "role",
            "stage",
            "result_json",
        ],
        "trusted_channels" => &[
            "channel_id",
            "owner_epoch",
            "role",
            "expires_at",
            "revoked_at",
            "attempt_id",
            "assignment_id",
        ],
        "task_stopped" => &["task_id"],
        "capacity_reservations" => &["state"],
        "task_language" => &["language"],
        "task_orchestration" => &["requirement_revision"],
        "delegation_provisioning" => &[
            "idempotency_key",
            "role_id",
            "attempt_id",
            "engine_session_ref",
            "channel_id",
            "owner_epoch",
            "step",
            "status",
        ],
        "pending_questions" => &[
            "id",
            "text",
            "dedup_key",
            "status",
            "options_json",
            "assignment_ref",
            "created_at",
            "answered_at",
            "answer_text",
        ],
        _ => &[],
    }
}

fn retained_table(table: &str) -> bool {
    !retained_columns(table).is_empty()
}

struct Event {
    id: i64,
    kind: String,
    payload: Value,
    at: String,
    actor: String,
}

impl HistoryControl {
    pub(in crate::store::file_state) fn observe(&mut self, change: &Change<'_>) -> CoreResult<()> {
        match change {
            Change::Reset => self.tables.clear(),
            Change::Row {
                table,
                columns,
                row,
            } if retained_table(table) => {
                self.tables
                    .entry((*table).to_owned())
                    .or_default()
                    .insert(table, columns, row)?;
            }
            Change::Delta {
                table,
                columns,
                touched,
                rows,
            } if retained_table(table) => {
                let tracking = self.tables.entry((*table).to_owned()).or_default();
                for key in *touched {
                    let [Cell::Integer(id)] = key.as_slice() else {
                        return Err(INVALID);
                    };
                    tracking.remove(*id);
                }
                for row in *rows {
                    tracking.insert(table, columns, row)?;
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn rows<'a>(&'a self, table: &str, task: &'a str) -> impl DoubleEndedIterator<Item = Row<'a>> {
        self.tables.get(table).into_iter().flat_map(move |table| {
            table.task_rows.get(task).into_iter().flat_map(move |rows| {
                rows.iter().map(|(&id, cells)| Row {
                    id,
                    columns: &table.columns,
                    cells,
                })
            })
        })
    }

    fn channels(&self, id: &str) -> CoreResult<Option<(&str, Row<'_>)>> {
        let Some(table) = self.tables.get("trusted_channels") else {
            return Ok(None);
        };
        for (task, rows) in &table.task_rows {
            for (&rowid, cells) in rows {
                let row = Row {
                    id: rowid,
                    columns: &table.columns,
                    cells,
                };
                if row.text("channel_id")? == id {
                    return Ok(Some((task, row)));
                }
            }
        }
        Ok(None)
    }

    pub(crate) fn questions_empty(&self, runtime: &str) -> bool {
        self.rows("pending_questions", runtime).next().is_none()
    }

    pub(crate) fn has_runtime_task(&self, runtime: &str) -> bool {
        self.rows("runtime_tasks", runtime).next().is_some()
    }

    pub(crate) fn view(
        &self,
        task: &str,
        project: &str,
        execution: &str,
        session: &str,
        execution_version: i64,
        owner_epoch: i64,
        legacy_position: impl Fn(&str) -> CoreResult<i64>,
    ) -> CoreResult<(Option<String>, Vec<i64>)> {
        let items = self.items(
            task,
            execution,
            session,
            execution_version,
            owner_epoch,
            &legacy_position,
        )?;
        let revision = decision_revision(project, execution, session, &items)?;
        let mut breaks: Vec<i64> = items
            .iter()
            .filter_map(|item| item["conversationSequence"].as_str()?.parse().ok())
            .collect();
        breaks.sort_unstable();
        Ok((Some(revision), breaks))
    }

    pub(crate) fn follow(
        &self,
        task: &str,
        project: &str,
        execution: &str,
        session: &str,
        execution_version: i64,
        owner_epoch: i64,
        high: Version,
        previous: Option<&str>,
        legacy_position: impl Fn(&str) -> CoreResult<i64>,
    ) -> CoreResult<(String, Option<Value>)> {
        let items = self.items(
            task,
            execution,
            session,
            execution_version,
            owner_epoch,
            &legacy_position,
        )?;
        let revision = decision_revision(project, execution, session, &items)?;
        history_follow_page(items, revision, high, previous)
    }

    fn items(
        &self,
        task: &str,
        execution: &str,
        session: &str,
        execution_version: i64,
        owner_epoch: i64,
        legacy_position: &dyn Fn(&str) -> CoreResult<i64>,
    ) -> CoreResult<Vec<Value>> {
        let rows: Vec<_> = self.rows("pending_questions", task).take(1001).collect();
        if rows.len() > 1000 {
            return Err(CoreError::Refused("native_decision_history_limit"));
        }
        if rows.is_empty() {
            return Ok(Vec::new());
        }
        let events: Vec<_> = self
            .rows("runtime_events", task)
            .map(|row| {
                Ok(Event {
                    id: row.id,
                    kind: row.text("type")?.to_owned(),
                    payload: serde_json::from_str(row.text("payload_json")?)?,
                    at: row.text("created_at")?.to_owned(),
                    actor: row.text("actor")?.to_owned(),
                })
            })
            .collect::<CoreResult<_>>()?;
        let state = self.rows("runtime_tasks", task).next().ok_or(INVALID)?;
        let requirement = self
            .rows("task_orchestration", task)
            .next()
            .map(|row| row.integer("requirement_revision"))
            .transpose()?
            .unwrap_or(0);
        let role = |key: &str, prefix: bool| -> CoreResult<Option<String>> {
            for row in self.rows("delegation_provisioning", task) {
                if row.text("idempotency_key")? == key {
                    let name = row.text("role_id")?;
                    if (prefix && name.starts_with("worker-"))
                        || (!prefix && name != "orchestrator")
                    {
                        return Ok(Some(name.trim_start_matches("worker-").to_owned()));
                    }
                }
            }
            Ok(None)
        };
        let retained_language = self
            .rows("task_language", task)
            .next()
            .map(|row| Ok::<_, CoreError>(row.optional("language")?.map(str::to_owned)))
            .transpose()?
            .flatten();
        let native = events.iter().any(|e| {
            matches!(e.kind.as_str(), "TASK_CREATED" | "NATIVE_TASK_ADOPTED")
                && e.payload["execution_host"] == "rust"
        });
        let ctx = DecisionContext {
            source: self,
            task,
            revision: state.integer("revision")?,
            events: &events,
            state: state.text("state")?,
            requirement,
            execution_version,
            owner_epoch,
            session,
            execution,
            native,
            retained_language: retained_language.as_deref(),
            legacy_position,
        };
        rows.into_iter().map(|row| ctx.card(&row, &role)).collect()
    }
}

struct DecisionContext<'a> {
    source: &'a HistoryControl,
    task: &'a str,
    revision: i64,
    events: &'a [Event],
    state: &'a str,
    requirement: i64,
    execution_version: i64,
    owner_epoch: i64,
    session: &'a str,
    execution: &'a str,
    native: bool,
    retained_language: Option<&'a str>,
    legacy_position: &'a dyn Fn(&str) -> CoreResult<i64>,
}

fn question_ids(payload: &Value) -> impl Iterator<Item = &str> {
    payload["questions"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|q| q["question_id"].as_str())
        .chain(payload["question_id"].as_str())
}

impl DecisionContext<'_> {
    fn latest(&self, kind: &str, matches: impl Fn(&Value) -> bool) -> Option<&Event> {
        self.events
            .iter()
            .rev()
            .find(|e| e.kind == kind && matches(&e.payload))
    }

    fn language(&self) -> CoreResult<&'static str> {
        if let Some(settings) = self.latest("NATIVE_TASK_SETTINGS", |_| true) {
            match settings.payload["settings"]["language"].as_str() {
                Some("ru") => return Ok("ru"),
                Some("en") => return Ok("en"),
                _ => {}
            }
        }
        let Some(admission) = self
            .events
            .iter()
            .find(|e| e.kind == "NATIVE_START_ADMITTED")
        else {
            return Ok(if self.retained_language == Some("ru") {
                "ru"
            } else {
                "en"
            });
        };
        match admission.payload["options"]["sprintChatLanguage"].as_str() {
            Some("ru") => return Ok("ru"),
            Some("en") => return Ok("en"),
            _ => {}
        }
        let goal = admission.payload["goal"].as_str().unwrap_or_default();
        use crate::lifecycle::sprint_planning;
        if goal.starts_with(sprint_planning::PROMPT_PREFIX)
            && self.events.iter().any(|e| {
                e.kind == "SPRINT_PLANNING_BOUND"
                    && e.actor == "runtime"
                    && e.payload["policy"] == sprint_planning::POLICY
            })
        {
            if let Some(language) = sprint_planning::prompt_language(goal) {
                return Ok(language);
            }
        }
        Ok(domain::infer_language(goal))
    }

    fn position(&self, id: &str, created: &str) -> CoreResult<(String, String)> {
        let opening = self
            .events
            .iter()
            .filter(|e| {
                matches!(
                    e.kind.as_str(),
                    "USER_QUESTION_REQUESTED"
                        | "RUNTIME_DELIVERY_INPUT_REQUESTED"
                        | "NATIVE_PERMISSION_DECISION_OPENED"
                        | "WORKER_WAIT_CHANGED"
                )
            })
            .find_map(|e| {
                question_ids(&e.payload)
                    .position(|q| q == id)
                    .map(|i| (e, i))
            });
        if let Some((event, index)) = opening {
            let anchor = &event.payload["workspace_conversation_anchor"];
            if let Some(sequence) = anchor["sequence"]
                .as_i64()
                .filter(|n| *n >= 0 && anchor["session"] == self.session)
            {
                return Ok((
                    sequence.to_string(),
                    format!("1:{:019}:{index:03}:{id}", event.id),
                ));
            }
        }
        let sequence = (self.legacy_position)(created)?;
        Ok((sequence.to_string(), format!("0:{created}:{id}")))
    }

    fn card(
        &self,
        row: &Row<'_>,
        role: &impl Fn(&str, bool) -> CoreResult<Option<String>>,
    ) -> CoreResult<Value> {
        let id = row.text("id")?;
        let (position, tie) = self.position(id, row.text("created_at")?)?;
        let mut value = if row.text("dedup_key")?.starts_with(permission::DEDUP_PREFIX) {
            self.permission_card(row, id, role)?
        } else {
            self.question_card(row, id, role)?
        };
        value["conversationSequence"] = json!(position);
        value["conversationTieBreaker"] = json!(tie);
        value["executionId"] = json!(self.execution);
        if !self.native {
            value["allowedOperations"] = json!([]);
        }
        Ok(value)
    }

    fn permission_card(
        &self,
        row: &Row<'_>,
        id: &str,
        role: &impl Fn(&str, bool) -> CoreResult<Option<String>>,
    ) -> CoreResult<Value> {
        let opened = self.latest("NATIVE_PERMISSION_DECISION_OPENED", |v| {
            v["question_id"] == id
        });
        let details = opened.map_or(&Value::Null, |event| &event.payload);
        let version = opened.map_or(self.execution_version, |event| event.id);
        let status = row.text("status")?;
        let shown = match status {
            "answered" => "answered",
            "open" => "pending",
            _ => "superseded",
        };
        let option = |label: &str| {
            let hash = crate::digest(format!("{id}:{label}").as_bytes());
            let mut value = json!({"optionId":format!("wo_{}", &hash[..40]),"label":label});
            if label == permission::DENY {
                value["recommended"] = json!(true);
            }
            value
        };
        let assignment = row.optional("assignment_ref")?;
        let mut value = json!({"decisionId":format!("wd_{id}"),"questionId":id,"kind":"permission","batchId":null,
            "executionId":null,"acpSessionId":self.session,"scope":assignment.unwrap_or("task"),"prompt":row.text("text")?,
            "options":[option(permission::ALLOW),option(permission::DENY)],"version":version.to_string(),
            "ownerEpoch":self.owner_epoch.to_string(),"requirementRevision":self.requirement.to_string(),"status":shown,
            "allowedOperations":self.operations(shown),"createdAt":row.text("created_at")?,
            "answeredAt":row.optional("answered_at")?,"answerText":row.optional("answer_text")?,
            "permission":{"operation":details["operation"],"paths":details["paths"],"reason":details["reason"],
                "reasonText":details["reason_text"],"command":details["command"],"cwd":details["cwd"],
                "why":details["why"],"access":details["access"],"rule":details["rule"]}});
        let asked_by = assignment
            .map(|key| role(key, false))
            .transpose()?
            .flatten()
            .or_else(|| {
                details["role"]
                    .as_str()
                    .map(|r| r.strip_prefix("worker-").unwrap_or(r).to_owned())
            });
        if let Some(role) = asked_by {
            value["askedBy"] = json!(role);
        }
        if shown == "superseded" {
            let reason = self
                .latest("NATIVE_PERMISSION_DECISION_WITHDRAWN", |v| {
                    v["question_id"] == id
                })
                .and_then(|event| event.payload["reason"].as_str());
            value["headline"] = json!(permission::withdrawn_sentence(reason, status, false));
        }
        Ok(value)
    }

    fn operations(&self, shown: &str) -> &'static [&'static str] {
        if shown == "pending" && self.state != "PAUSED" {
            &["decisions.answer"]
        } else {
            &[]
        }
    }

    fn question_card(
        &self,
        row: &Row<'_>,
        id: &str,
        role: &impl Fn(&str, bool) -> CoreResult<Option<String>>,
    ) -> CoreResult<Value> {
        let mut seen_waits = std::collections::HashSet::new();
        let mut matched_wait = None;
        for event in self
            .events
            .iter()
            .rev()
            .filter(|e| e.kind == "WORKER_WAIT_CHANGED")
        {
            if seen_waits.insert(waits::field(&event.payload, "wait_id")?)
                && matched_wait.is_none()
                && question_ids(&event.payload).any(|q| q == id)
            {
                matched_wait = Some(event);
            }
        }
        let wait = matched_wait.map(|event| &event.payload);
        let dedup = row.text("dedup_key")?;
        let assignment = row.optional("assignment_ref")?;
        let raw_status = row.text("status")?;
        let disposition =
            dedup.starts_with(crate::workspace::worktrees::assignments::disposition::DEDUP_PREFIX);
        let node_question = dedup.starts_with("obstacle:") || disposition;
        let (resumable, restart) = match wait {
            Some(w) => (self.wait_valid(w)?, self.restart_decision(w)?),
            None => (false, facts::RestartDecision::NotRestart),
        };
        let interrupted = wait.is_some_and(|w| {
            w["reason"] == "native_session_lost"
                && matches!(w["status"].as_str(), Some("open" | "ready"))
                && w["continuation_required"] == true
        }) && !resumable;
        let paused_question = self.state == "PAUSED"
            && self
                .latest("OWNER_TASK_PAUSED", |_| true)
                .is_some_and(|event| {
                    event.payload["resumeState"] == "WAITING_USER"
                        && event.payload["questionIds"]
                            .as_array()
                            .is_some_and(|ids| ids.iter().any(|q| q == id))
                });
        let runtime_question = dedup
            .starts_with(crate::scheduler::retry::INFRASTRUCTURE_QUESTION_PREFIX)
            && assignment.is_none()
            && wait.is_none()
            && !matches!(self.state, "COMPLETED" | "CANCELLED" | "FAILED");
        let valid = if runtime_question {
            true
        } else if disposition {
            raw_status == "open" && self.disposition_current(id)
        } else if node_question {
            raw_status == "open" && self.obstacle_current(dedup, assignment)?
        } else {
            match wait {
                Some(_) if restart != facts::RestartDecision::NotRestart => restart.current(),
                Some(w) => w["status"] == "open" && (interrupted || resumable),
                None => assignment.is_none() && (self.state == "WAITING_USER" || paused_question),
            }
        };
        let status = match raw_status {
            "answered" => "answered",
            "open" if valid => "pending",
            _ => "superseded",
        };
        let legacy = if node_question && matches!(status, "pending" | "answered") {
            self.legacy_card(id, dedup, raw_status, assignment)?
        } else {
            None
        };
        let opening = wait
            .is_none()
            .then(|| {
                self.events.iter().rev().find(|e| {
                    matches!(
                        e.kind.as_str(),
                        "USER_QUESTION_REQUESTED" | "RUNTIME_DELIVERY_INPUT_REQUESTED"
                    ) && question_ids(&e.payload).any(|q| q == id)
                })
            })
            .flatten();
        let saved = opening.map_or(&Value::Null, |event| &event.payload);
        let source = wait.unwrap_or(saved);
        let batch = source.get("batch_id").unwrap_or(&saved["batch_id"]);
        let version = legacy
            .as_ref()
            .map(|card| card.version)
            .or_else(|| {
                matched_wait
                    .or_else(|| opening.filter(|_| assignment.is_none() || node_question))
                    .map(|event| event.id)
            })
            .unwrap_or(self.execution_version);
        let stored: Vec<Value> = match &legacy {
            Some(card) => card.form.options.clone(),
            None => serde_json::from_str(row.optional("options_json")?.unwrap_or("[]"))?,
        };
        let options: Vec<_> = stored
            .iter()
            .enumerate()
            .map(|(i, option)| {
                let label = waits::option_label(option)
                    .ok_or(CoreError::Refused("invalid_question_form"))?;
                let hash = crate::digest(format!("{id}:{i}:{label}").as_bytes());
                let mut wire = json!({"optionId":format!("wo_{}", &hash[..40]),"label":label});
                for field in ["detail", "action"] {
                    if let Some(text) = option[field].as_str() {
                        wire[field] = json!(text);
                    }
                }
                if option["after"] == "pause" {
                    wire["after"] = json!("pause");
                }
                if option["recommended"] == true {
                    wire["recommended"] = json!(true);
                }
                if option["destructive"] == true && option["discard"].is_object() {
                    wire["destructive"] = json!(true);
                    wire["discard"] = option["discard"].clone();
                }
                Ok(wire)
            })
            .collect::<CoreResult<_>>()?;
        let asked_by = match (
            assignment,
            legacy
                .as_ref()
                .map(|card| card.asked_by.as_str())
                .or_else(|| source["asked_by"].as_str()),
        ) {
            (_, Some(source)) => Some(source.trim_start_matches("worker-").to_owned()),
            (None, None) if saved["coordinator"] == true => Some("coordinator".into()),
            (None, None)
                if saved["runtime_stop"] == true
                    || saved["runtime_loop"].is_object()
                    || saved["runtime_infra"].is_object()
                    || saved["private_handoff_review"].is_object() =>
            {
                Some("runtime".into())
            }
            (Some(_), None) if node_question => None,
            (Some(key), None) => role(key, true)?,
            (None, None) => None,
        };
        let prompt = match &legacy {
            Some(card) => &card.form.question,
            None => row.text("text")?,
        };
        let mut value = json!({"decisionId":format!("wd_{id}"),"questionId":id,
            "kind":if batch.is_null(){"question"}else{"question_batch"},"batchId":batch,
            "executionId":null,"acpSessionId":self.session,"scope":assignment.unwrap_or("task"),
            "prompt":prompt,"language":self.language()?,"options":options,"version":version.to_string(),
            "ownerEpoch":self.owner_epoch.to_string(),"requirementRevision":self.requirement.to_string(),
            "status":status,"allowedOperations":if interrupted && !restart.current() { &[][..] } else { self.operations(status) },"createdAt":row.text("created_at")?,
            "answeredAt":row.optional("answered_at")?,"answerText":row.optional("answer_text")?});
        if let Some(role) = asked_by {
            value["askedBy"] = json!(role);
        }
        let description = self.events.iter().rev().find(|e| {
            let p = &e.payload;
            p["question_id"] == id
                && p["description"].is_string()
                && match e.kind.as_str() {
                    "OWNER_QUESTION_SCOPE_RECORDED" | "RUNTIME_DELIVERY_INPUT_REQUESTED" => true,
                    "USER_QUESTION_REQUESTED" => {
                        truth(&p["delivery_input"])
                            || truth(&p["node_question"])
                            || p.get("skill_proposal").is_some_and(|v| !v.is_null())
                    }
                    _ => false,
                }
        });
        let description = match &legacy {
            Some(card) => card.form.description.as_deref(),
            None => description.and_then(|event| event.payload["description"].as_str()),
        };
        if let Some(description) = description {
            value["description"] = json!(description);
        }
        if disposition {
            value["optionsOnly"] = json!(true);
        }
        if let Some(action) = saved["owner_action"].as_str() {
            value["ownerAction"] = json!(action);
            if let (Some(options), Some(details)) = (
                value["options"].as_array_mut(),
                saved["option_details"].as_array(),
            ) {
                for (option, detail) in options.iter_mut().zip(details) {
                    if option["label"] == detail["label"] {
                        if let Some(action) = detail["action"].as_str() {
                            option["action"] = json!(action);
                        }
                    }
                }
            }
        }
        if let Some(topic) = legacy
            .as_ref()
            .and_then(|card| card.topic.as_deref())
            .or_else(|| {
                source["questions"]
                    .as_array()
                    .and_then(|questions| questions.iter().find(|q| q["question_id"] == id))
                    .and_then(|q| q["topic"].as_str())
                    .or_else(|| saved["topic"].as_str())
            })
        {
            value["topic"] = json!(topic);
        }
        if !batch.is_null() {
            let questions = source["questions"].as_array().ok_or(INVALID)?;
            value["questionIds"] = json!(questions
                .iter()
                .map(|q| &q["question_id"])
                .collect::<Vec<_>>());
        }
        if wait.is_none() {
            self.add_question_details(&mut value, id);
        }
        if status == "answered" {
            let (files, legacy) = self.attachments(id);
            if !files.is_empty() && (!legacy || batch.is_null()) {
                value["answerAttachments"] = json!(files);
            }
        }
        if status == "superseded" {
            if let Some(by) = self
                .events
                .iter()
                .find(|e| {
                    e.kind == "USER_QUESTION_REQUESTED"
                        && e.payload["supersedes"]
                            .as_array()
                            .is_some_and(|ids| ids.iter().any(|q| q == id))
                })
                .and_then(|event| event.payload["question_id"].as_str())
            {
                value["replacedBy"] = json!(format!("wd_{by}"));
            }
        }
        Ok(value)
    }

    fn add_question_details(&self, value: &mut Value, id: &str) {
        if let Some(event) = self.latest("USER_QUESTION_REQUESTED", |v| {
            v["question_id"] == id && truth(&v["runtime_stop"])
        }) {
            let stop = &event.payload;
            value["runtimeStop"] = json!(true);
            if let (Some(options), Some(details)) = (
                value["options"].as_array_mut(),
                stop["option_details"].as_array(),
            ) {
                for (option, detail) in options.iter_mut().zip(details) {
                    if option["label"] == detail["label"] {
                        option["detail"] = detail["detail"].clone();
                        option["action"] = detail["action"].clone();
                    }
                }
            }
            if let Some(option) = stop["recommended"]
                .as_u64()
                .and_then(|i| value["options"].get_mut(i as usize))
            {
                option["recommended"] = json!(true);
            }
            for field in ["targets", "headline"] {
                if (field == "targets" && stop[field].is_array())
                    || (field == "headline" && stop[field].is_string())
                {
                    value[field] = stop[field].clone();
                }
            }
        }
        if let Some(blocker) = self
            .latest("USER_QUESTION_REQUESTED", |v| {
                v["question_id"] == id && v["asked_by"] == "runtime"
            })
            .and_then(|event| event.payload["blocker"].as_str())
        {
            value["blocker"] = json!(blocker);
        }
        let proposal = self
            .latest("USER_QUESTION_REQUESTED", |v| {
                v["question_id"] == id
                    && (!v["skill_proposal"].is_null() || !v["private_handoff_review"].is_null())
            })
            .is_some();
        if proposal || value["runtimeStop"] == true {
            value["optionsOnly"] = json!(true);
        }
    }

    fn attachments(&self, id: &str) -> (Vec<Value>, bool) {
        let mut files = Vec::new();
        let mut used_legacy = false;
        let mut previous_answer = None;
        for event in self.events {
            if event.kind == "NATIVE_QUESTION_ANSWERED" {
                previous_answer = Some(event);
            }
            if event.kind != "USER_ANSWER_ATTACHMENTS" {
                continue;
            }
            let Some(entries) = event.payload["attachments"].as_array() else {
                continue;
            };
            let owners = event.payload["question_ids"].as_array();
            if owners.is_some_and(|owners| owners.len() != entries.len()) {
                continue;
            }
            let legacy = owners.is_none()
                && previous_answer.is_some_and(|answer| {
                    let parse = |s: &str| chrono::DateTime::parse_from_rfc3339(s).ok();
                    answer.payload["question_id"] == id
                        && matches!((parse(&answer.at), parse(&event.at)), (Some(a), Some(b))
                        if (0..=2000).contains(&(b - a).num_milliseconds()))
                        && entries.iter().enumerate().all(|(index, file)| {
                            file["uri"].is_null()
                                && file["name"].is_string()
                                && file["source_ref"]
                                    .as_str()
                                    .and_then(|s| s.rsplit_once(':'))
                                    .is_some_and(|(_, n)| n == index.to_string())
                        })
                });
            for (index, file) in entries.iter().enumerate() {
                if legacy || owners.is_some_and(|owners| owners[index] == id) {
                    if let Some(reference) = attachment(file) {
                        files.push(reference);
                        used_legacy |= legacy;
                    }
                }
            }
        }
        (files, used_legacy)
    }
}

fn attachment(file: &Value) -> Option<Value> {
    (file["availability"] == "stored").then_some(())?;
    Some(
        json!({"name":file["name"].as_str()?,"mimeType":file["mime"].as_str()?,
        "size":file["size_bytes"].as_u64()?,"sha256":file["sha256"].as_str()?}),
    )
}

fn truth(value: &Value) -> bool {
    *value == true || value.as_i64() == Some(1)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(value: &str) -> Cell {
        Cell::Text(value.to_owned())
    }

    fn columns(names: &[&str]) -> Vec<String> {
        names.iter().map(|name| (*name).to_owned()).collect()
    }

    #[test]
    fn history_control_tracks_exact_opening_and_committed_answer() -> CoreResult<()> {
        let mut control = HistoryControl::default();
        for (table, columns, row) in [
            (
                "runtime_tasks",
                columns(&["rowid", "task_id", "state", "revision"]),
                vec![
                    Cell::Integer(1),
                    text("runtime"),
                    text("WAITING_USER"),
                    Cell::Integer(1),
                ],
            ),
            (
                "runtime_events",
                columns(&[
                    "id",
                    "task_id",
                    "type",
                    "payload_json",
                    "created_at",
                    "actor",
                ]),
                vec![
                    Cell::Integer(2),
                    text("runtime"),
                    text("TASK_CREATED"),
                    text(r#"{"execution_host":"rust"}"#),
                    text("2026-01-01T00:00:00Z"),
                    text("runtime"),
                ],
            ),
            (
                "runtime_events",
                columns(&[
                    "id",
                    "task_id",
                    "type",
                    "payload_json",
                    "created_at",
                    "actor",
                ]),
                vec![
                    Cell::Integer(3),
                    text("runtime"),
                    text("USER_QUESTION_REQUESTED"),
                    text(
                        r#"{"question_id":"question","coordinator":true,"workspace_conversation_anchor":{"sequence":9,"session":"session"}}"#,
                    ),
                    text("2026-01-01T00:00:00Z"),
                    text("runtime"),
                ],
            ),
        ] {
            control.observe(&Change::Row {
                table,
                columns: &columns,
                row: &row,
            })?;
        }
        let question_columns = columns(&[
            "rowid",
            "task_id",
            "id",
            "text",
            "dedup_key",
            "status",
            "options_json",
            "assignment_ref",
            "created_at",
            "answered_at",
            "answer_text",
        ]);
        let mut question = vec![
            Cell::Integer(8),
            text("runtime"),
            text("question"),
            text("Continue?"),
            text("coordinator:q"),
            text("open"),
            text(r#"["Yes","No"]"#),
            Cell::Null,
            text("2026-01-01T00:00:01Z"),
            Cell::Null,
            Cell::Null,
        ];
        control.observe(&Change::Row {
            table: "pending_questions",
            columns: &question_columns,
            row: &question,
        })?;
        let initial = control.items("runtime", "execution", "session", 99, 1, &|_| Err(INVALID))?;
        assert_eq!(initial[0]["version"], "3");
        assert_eq!(initial[0]["askedBy"], "coordinator");
        assert_eq!(initial[0]["conversationSequence"], "9");
        assert_eq!(initial[0]["allowedOperations"], json!(["decisions.answer"]));

        question[5] = text("answered");
        question[9] = text("2026-01-01T00:00:02Z");
        question[10] = text("Yes");
        control.observe(&Change::Delta {
            table: "pending_questions",
            columns: &question_columns,
            touched: &[vec![Cell::Integer(8)]],
            rows: &[question],
        })?;
        let (revision, breaks) =
            control.view("runtime", "project", "execution", "session", 100, 1, |_| {
                Err(INVALID)
            })?;
        assert_eq!(breaks, vec![9]);
        assert_ne!(
            revision,
            Some(decision_revision(
                "project",
                "execution",
                "session",
                &initial
            )?)
        );
        let answered =
            control.items("runtime", "execution", "session", 100, 1, &|_| Err(INVALID))?;
        assert_eq!(answered[0]["status"], "answered");
        assert_eq!(answered[0]["answerText"], "Yes");
        assert_eq!(answered[0]["allowedOperations"], json!([]));
        assert!(control.questions_empty("other"));
        Ok(())
    }
}

//! Conversation display metadata from the same committed prefix as the rows.
use super::{
    display_with, field, render_row, ver, DisplayFacts, HistoryRow, ResultSnapshot, WorkerDispatch,
    PARAGRAPH, PRIOR,
};
use crate::store::{FileHistory, HistoryMetadata, HistorySource};
use crate::{CoreError, CoreResult};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::ops::Bound::{Excluded, Included, Unbounded};

pub(super) struct FileDisplay<'a, 'file> {
    file: &'a FileHistory<'file>,
    session: &'a str,
    task: &'a str,
    workers: HashMap<String, bool>,
    closed: HashMap<String, bool>,
    questions: Option<(String, bool, Option<i64>)>,
    snapshots: HashMap<i64, bool>,
    has_questions: bool,
    publications: HashSet<String>,
}

impl<'a, 'file> FileDisplay<'a, 'file> {
    pub(super) fn new(file: &'a FileHistory<'file>, session: &'a str, task: &'a str) -> Self {
        let metadata = file.metadata();
        Self {
            file,
            session,
            task,
            workers: HashMap::new(),
            closed: HashMap::new(),
            questions: None,
            snapshots: HashMap::new(),
            has_questions: metadata
                .events(task)
                .any(|event| event.kind == "USER_QUESTION_REQUESTED"),
            publications: metadata
                .events(task)
                .filter_map(|event| event.publication_digest.clone())
                .collect(),
        }
    }

    pub(super) fn row(
        &mut self,
        source: &HistorySource,
        compact: bool,
        questions: bool,
    ) -> CoreResult<Option<HistoryRow>> {
        let (hidden, context) = if questions {
            self.question_metadata(source)?
        } else {
            (false, None)
        };
        if hidden {
            return Ok(None);
        }
        let session = self.session;
        let mut row = render_row(self, session, source, compact)?;
        if let Some(row) = &mut row {
            row.question_context_sequence = context.map(ver).transpose()?;
        }
        Ok(row)
    }

    fn metadata(&self) -> &HistoryMetadata {
        self.file.metadata()
    }

    fn question_metadata(&mut self, source: &HistorySource) -> CoreResult<(bool, Option<i64>)> {
        if !self.has_questions || source.1 != "agent_message" {
            return Ok((false, None));
        }
        let Some((id, (attempt, _))) = source
            .5
            .as_deref()
            .and_then(|id| id.split_once(':').map(|parts| (id, parts)))
        else {
            return Ok((false, None));
        };
        if let Some((previous, hidden, context)) = &self.questions {
            if previous == id {
                return Ok((*hidden, *context));
            }
        }
        let (mut first, mut last_at) = (None, String::new());
        let mut first_at = String::new();
        let mut ack_first_at = String::new();
        let mut text = Some(String::new());
        let mut ack_last_at = String::new();
        let mut count = 0i64;
        for row in
            self.file
                .transcript_range(self.session, (Unbounded, Unbounded), Some(id), false)?
        {
            let (seq, kind, chunk, _, at, _) = row?;
            if kind != "agent_message" {
                continue;
            }
            if first.is_none() {
                first = Some(seq);
                first_at.clone_from(&at);
                ack_first_at.clone_from(&at);
            }
            if at < first_at {
                first_at.clone_from(&at);
            }
            if at > last_at {
                last_at.clone_from(&at);
            }
            let adjacent = first.and_then(|seq| seq.checked_add(count)) == Some(seq);
            count += 1;
            if let Some(prefix) = &mut text {
                if count <= 128 && adjacent {
                    if let Some(chunk) = chunk {
                        let head: String = chunk.chars().take(257).collect();
                        prefix.push_str(&self.resolve(seq, "text", head)?);
                        ack_last_at.clone_from(&at);
                        if !crate::question_narration::possible_acknowledgement(prefix) {
                            text = None;
                        }
                    } else {
                        text = None;
                    }
                } else {
                    text = None;
                }
            }
        }
        let Some(first) = first else {
            return Ok((false, None));
        };
        let begins_with_acknowledgement = text
            .as_deref()
            .is_some_and(crate::question_narration::is_acknowledgement);
        let window = MessageWindow {
            first,
            first_at: &first_at,
            last_at: &last_at,
            ack_first_at: &ack_first_at,
            ack_last_at: &ack_last_at,
            acknowledges: begins_with_acknowledgement,
        };
        let (hidden, context) = self.question_links(attempt, &window)?;
        self.questions = Some((id.to_owned(), hidden, context));
        Ok((hidden, context))
    }

    fn question_links(
        &self,
        attempt: &str,
        window: &MessageWindow<'_>,
    ) -> CoreResult<(bool, Option<i64>)> {
        let metadata = self.metadata();
        let mut hidden = false;
        let mut anchors = HashSet::new();
        for provision in metadata
            .provisions(self.task)
            .filter(|p| p.attempt.as_deref() == Some(attempt))
        {
            let Some(channel) = provision.channel.as_deref() else {
                continue;
            };
            for question in metadata
                .events(self.task)
                .filter(|event| event.kind == "USER_QUESTION_REQUESTED")
            {
                let anchor = &question.data["workspace_conversation_anchor"];
                let Some(sequence) = anchor["sequence"].as_i64() else {
                    continue;
                };
                if field(anchor, "session") != Some(self.session) || sequence >= window.first {
                    continue;
                }
                let question_id = field(&question.data, "question_id");
                let direct = field(&question.data, "channel_id") == Some(channel);
                if !direct
                    && !question_id
                        .is_some_and(|id| metadata.question_request(self.task, channel, id))
                {
                    continue;
                }
                let settlement = metadata
                    .events(self.task)
                    .filter(|event| {
                        event.kind == "NATIVE_TURN_SETTLED"
                            && event.at >= question.at
                            && field(&event.data, "channel_id") == Some(channel)
                    })
                    .min_by_key(|event| (&event.at, event.id));
                let Some(settlement) =
                    settlement.filter(|event| event.data["stop_reason"] == "end_turn")
                else {
                    continue;
                };
                if direct
                    && window.acknowledges
                    && question.at.as_str() <= window.ack_first_at
                    && settlement.at.as_str() > window.ack_last_at
                    && !metadata.events(self.task).any(|event| {
                        event.kind == "USER_ANSWER_RECEIVED"
                            && event.id > question.id
                            && event.at.as_str() <= window.ack_last_at
                            && question_id.is_some()
                            && field(&event.data, "question_id") == question_id
                    })
                {
                    hidden = true;
                }
                let answered = question_id
                    .into_iter()
                    .chain(
                        question.data["questions"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .filter_map(|member| field(member, "question_id")),
                    )
                    .any(|id| metadata.answered_by(self.task, id, window.last_at));
                if question.at.as_str() <= window.first_at
                    && settlement.at.as_str() > window.last_at
                    && !answered
                    && !metadata.events(self.task).any(|event| {
                        matches!(
                            event.kind,
                            "USER_ANSWER_RECEIVED" | "USER_QUESTION_REQUESTED"
                        ) && event.id > question.id
                            && event.at.as_str() <= window.last_at
                    })
                {
                    anchors.insert(sequence);
                }
            }
        }
        let context = if anchors.len() == 1 {
            anchors.into_iter().next()
        } else {
            None
        };
        Ok((hidden, context))
    }

    fn result_marker(&self, source: i64) -> CoreResult<bool> {
        let source = source.to_string();
        for session in self.file.runtime_sessions(self.task) {
            for row in self
                .file
                .updates_range(session, (Unbounded, Unbounded), None, false)?
            {
                let (_, _, _, raw, _, _) = row?;
                let Some(update) = raw
                    .as_deref()
                    .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
                else {
                    continue;
                };
                if update["sessionUpdate"] == "workspace_result_snapshot"
                    && update["resultSnapshot"]["sourceEventId"] == source
                {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    fn settled_result(&self, exact: &str, plain: &str, at: &str) -> Option<(i64, i64)> {
        let mut published = None;
        let mut candidate = None;
        let mut version = 0;
        for event in self.metadata().events(self.task) {
            let completed = event.kind == "TASK_STATE_CHANGED"
                && event.data["state"] == "COMPLETED"
                && event.data["previous"] != "COMPLETED";
            if completed {
                version += 1;
                if event.runtime_or_legacy && event.at.as_str() <= at {
                    if let Some((id, true)) = published {
                        if candidate.replace((id, version)).is_some() {
                            return None;
                        }
                    }
                }
            }
            if completed || event.kind == "TASK_REOPENED" {
                published = None;
            } else if event.runtime_or_legacy
                && event.at.as_str() <= at
                && matches!(
                    event.kind,
                    "ANSWER_SUBMITTED" | "SYNTHESIS_RUNTIME_COMPOSED" | "SYNTHESIS_SUBMITTED"
                )
            {
                published = Some((
                    event.id,
                    event
                        .publication_digest
                        .as_ref()
                        .is_some_and(|digest| digest == exact || digest == plain),
                ));
            }
        }
        candidate
    }
}

struct MessageWindow<'a> {
    first: i64,
    first_at: &'a str,
    last_at: &'a str,
    ack_first_at: &'a str,
    ack_last_at: &'a str,
    acknowledges: bool,
}

impl DisplayFacts for FileDisplay<'_, '_> {
    fn from_worker(&mut self, message: Option<&str>) -> CoreResult<bool> {
        let Some((attempt, _)) = message
            .and_then(|id| id.split_once(':'))
            .filter(|(attempt, _)| !attempt.is_empty())
        else {
            return Ok(false);
        };
        if let Some(worker) = self.workers.get(attempt) {
            return Ok(*worker);
        }
        let worker = {
            let mut roles = self
                .metadata()
                .provisions(self.task)
                .filter(|row| row.attempt.as_deref() == Some(attempt))
                .peekable();
            roles.peek().is_some() && roles.all(|row| row.role != "orchestrator")
        };
        self.workers.insert(attempt.to_owned(), worker);
        Ok(worker)
    }

    fn resolve(&self, seq: i64, kind: &str, raw: String) -> CoreResult<String> {
        self.file.resolve(self.session, seq, kind, raw)
    }

    fn dispatch(&self, dispatch: &mut WorkerDispatch) -> CoreResult<()> {
        let metadata = self.metadata();
        let worker = dispatch.worker_id.as_str();
        let attempt = dispatch.attempt_id.as_str();
        if !dispatch.update_only {
            let exact = metadata
                .channels(self.task)
                .filter(|row| {
                    row.role == "worker"
                        && row.attempt.as_deref() == Some(attempt)
                        && row.assignment.as_deref() == Some(worker)
                })
                .filter_map(|row| row.channel.as_deref())
                .collect::<HashSet<_>>();
            dispatch.route = metadata
                .events(self.task)
                .rev()
                .find(|event| {
                    event.kind == "NATIVE_SESSION_CONFIGURED"
                        && field(&event.data, "channel_id")
                            .is_some_and(|channel| exact.contains(channel))
                })
                .and_then(|event| super::worker_route(&event.data));
            dispatch.role_label = metadata
                .events(self.task)
                .find(|event| {
                    event.runtime
                        && event.kind == "NATIVE_ATTEMPT_DELIVERY"
                        && matches_attempt(&event.data, "attempt", attempt, worker)
                        && event.data["role"] == "worker"
                        && event.data["profile"].is_string()
                })
                .and_then(|event| worker_label(&event.data));
        }

        let mut outcomes = HashSet::new();
        let mut endings = Vec::new();
        for event in metadata.events(self.task).filter(|event| event.runtime) {
            if matches!(event.kind, "WORKER_FAILED" | "WORKER_COMPLETED")
                && matches_attempt(&event.data, "attempt_id", attempt, worker)
            {
                outcomes.insert(
                    if event.kind == "WORKER_FAILED"
                        && event.data["failure_class"] == "owner_paused"
                    {
                        "OWNER_PAUSED_RETIREMENT"
                    } else {
                        event.kind
                    },
                );
            } else if event.kind == "ATTEMPT_ENDED"
                && matches_attempt(&event.data, "attempt", attempt, worker)
            {
                let ending = (
                    &event.data["failure_class"],
                    &event.data["cause"],
                    &event.data["ending"]["last_refusal"],
                );
                if !endings.contains(&ending) {
                    endings.push(ending);
                }
            }
            if outcomes.len() > 1 || endings.len() > 1 {
                return Ok(());
            }
        }
        let outcome = outcomes.into_iter().next();
        let terminal = match (outcome, endings.as_slice()) {
            (Some("OWNER_PAUSED_RETIREMENT"), [(class, cause, refusal)])
                if *class == "owner_paused" =>
            {
                super::ending_status(class.as_str(), cause.as_str(), refusal.as_str())
            }
            (Some("WORKER_FAILED"), []) => Some(("failed", None)),
            (Some("WORKER_COMPLETED"), []) => Some(("completed", None)),
            (None | Some("WORKER_FAILED"), [(class, cause, refusal)]) => {
                super::ending_status(class.as_str(), cause.as_str(), refusal.as_str())
                    .filter(|(status, _)| outcome.is_none() || *status == "failed")
            }
            _ => None,
        };
        if let Some((status, reason)) = terminal {
            dispatch.terminal_status = Some(status.into());
            dispatch.terminal_reason = reason.map(str::to_owned);
        }
        Ok(())
    }

    fn reply_closed(&mut self, turn: &str) -> CoreResult<bool> {
        if let Some(closed) = self.closed.get(turn) {
            return Ok(*closed);
        }
        let call = format!("workspace-reply-closed:{turn}");
        let mut closed = false;
        for row in
            self.file
                .updates_range(self.session, (Unbounded, Unbounded), Some(&call), false)?
        {
            let (_, _, _, raw, _, _) = row?;
            if raw
                .as_deref()
                .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
                .is_some_and(|update| update["sessionUpdate"] == "workspace_reply_closed")
            {
                closed = true;
                break;
            }
        }
        self.closed.insert(turn.to_owned(), closed);
        Ok(closed)
    }

    fn starts_message(&self, seq: i64, message: Option<&str>) -> CoreResult<bool> {
        let Some(message) = message else {
            return Ok(false);
        };
        let previous = self
            .file
            .transcript_range(self.session, (Unbounded, Excluded(seq)), None, true)?
            .next()
            .transpose()?;
        Ok(
            matches!(previous, Some((_, kind, _, _, _, Some(id))) if kind == "agent_message" && id != message),
        )
    }

    fn legacy_snapshot(
        &mut self,
        text: Option<&str>,
        at: &str,
    ) -> CoreResult<Option<ResultSnapshot>> {
        let Some(text) = text.filter(|text| !text.is_empty() && !self.publications.is_empty())
        else {
            return Ok(None);
        };
        let exact = crate::digest(text.as_bytes());
        let plain = crate::digest(text.strip_prefix(PARAGRAPH).unwrap_or(text).as_bytes());
        if !self.publications.contains(&exact) && !self.publications.contains(&plain) {
            return Ok(None);
        }
        let Some((source, version)) = self.settled_result(&exact, &plain, at) else {
            return Ok(None);
        };
        let marked = match self.snapshots.get(&source) {
            Some(marked) => *marked,
            None => {
                let marked = self.result_marker(source)?;
                self.snapshots.insert(source, marked);
                marked
            }
        };
        if marked {
            return Ok(None);
        }
        Ok(Some(ResultSnapshot {
            source_event_id: source.to_string(),
            version: ver(version)?,
        }))
    }

    fn tool(&self, seq: i64, raw: &str) -> CoreResult<Option<(String, String, Option<String>)>> {
        display_with(
            raw,
            |call| self.tool_updates(seq, call),
            |update| self.script_calls(update),
        )
    }
}

fn worker_label(value: &Value) -> Option<String> {
    let role = field(value, "profile").filter(|role| !role.is_empty())?;
    let modules = value["competency_modules"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|module| field(module, "id"));
    Some(
        workspace_protocol::worker_labels::display_label(
            role.strip_prefix("worker-").unwrap_or(role),
            modules,
        )
        .into_owned(),
    )
}

fn matches_attempt(data: &Value, key: &str, attempt: &str, worker: &str) -> bool {
    field(data, key) == Some(attempt) && field(data, "assignment_ref") == Some(worker)
}

impl FileDisplay<'_, '_> {
    fn tool_updates(&self, seq: i64, call: &str) -> CoreResult<(Vec<String>, Option<String>)> {
        let range = (Unbounded, Included(seq));
        let hydrate = |row: CoreResult<HistorySource>| {
            let (seq, _, _, raw, _, _) = row?;
            self.resolve(
                seq,
                "update",
                raw.ok_or(CoreError::Refused("invalid_history_reference"))?,
            )
        };
        let prior = self
            .file
            .updates_range(self.session, range, Some(call), true)?
            .take(PRIOR)
            .map(hydrate)
            .collect::<CoreResult<Vec<_>>>()?;
        let initial = if prior.len() >= PRIOR {
            self.file
                .updates_range(self.session, range, Some(call), false)?
                .next()
                .map(hydrate)
                .transpose()?
        } else {
            None
        };
        Ok((prior, initial))
    }

    fn script_calls(&self, update: &Value) -> Vec<Value> {
        let linked = field(update, "toolCallId")
            .and_then(|call| {
                self.linked_calls(
                    call,
                    matches!(field(update, "status"), Some("completed" | "failed")),
                )
                .ok()
            })
            .unwrap_or_default();
        super::super::code_mode::merge_calls(update, linked)
    }

    fn linked_calls(&self, call: &str, terminal: bool) -> CoreResult<Vec<Value>> {
        let Some((attempt, _)) = call
            .split_once(':')
            .filter(|(attempt, _)| !attempt.is_empty())
        else {
            return Ok(Vec::new());
        };
        let range = (Unbounded, Unbounded);
        let Some((_, _, _, _, from, _)) = self
            .file
            .updates_range(self.session, range, Some(call), false)?
            .next()
            .transpose()?
        else {
            return Ok(Vec::new());
        };
        let Some((_, _, _, raw, last, _)) = self
            .file
            .updates_range(self.session, range, Some(call), true)?
            .next()
            .transpose()?
        else {
            return Ok(Vec::new());
        };
        let status = raw
            .as_deref()
            .and_then(|raw| serde_json::from_str::<Value>(raw).ok());
        let until = if terminal
            || status
                .as_ref()
                .is_some_and(|value| matches!(field(value, "status"), Some("completed" | "failed")))
        {
            &last
        } else {
            "9999-12-31T23:59:59Z"
        };
        let events = self.metadata();
        let prefix = format!("native:{attempt}:");
        let mut channels = events
            .channels(self.task)
            .filter(|row| row.attempt.as_deref() == Some(attempt))
            .filter_map(|row| row.channel.as_deref())
            .filter(|channel| {
                events.events(self.task).any(|event| {
                    event.kind == "NATIVE_SESSION_CONFIGURED"
                        && field(&event.data, "channel_id") == Some(*channel)
                        && field(&event.data, "engine_session_ref")
                            .is_some_and(|session| session.starts_with(&prefix))
                })
            });
        let Some(channel) = channels.next() else {
            return Ok(Vec::new());
        };
        if channels.next().is_some() {
            return Ok(Vec::new());
        }
        // Keep only the earliest ordered 200 observations in the step's time window.
        let mut ordered = std::collections::BTreeMap::new();
        for event in events.events(self.task).filter(|event| {
            matches!(
                event.kind,
                "NATIVE_COMMAND_STARTED" | "REPORT_PAGE_READ" | "NATIVE_PROJECT_WRITTEN"
            ) && event.at >= from
                && event.at.as_str() <= until
                && field(&event.data, "channel_id") == Some(channel)
        }) {
            ordered.insert((&event.at, event.id), event);
            if ordered.len() > 200 {
                ordered.pop_last();
            }
        }
        let mut calls = Vec::new();
        for event in ordered.into_values() {
            let entry =
                super::super::code_mode::linked_entry(event.kind, &event.data, |reference| {
                    events
                        .events(self.task)
                        .rev()
                        .find(|event| {
                            event.kind == "NATIVE_COMMAND_FINISHED"
                                && field(&event.data["receipt"], "tool_call_ref") == Some(reference)
                        })
                        .and_then(|event| event.data["receipt"]["argv"].as_array().cloned())
                });
            if calls.last() != Some(&entry) {
                calls.push(entry);
            }
        }
        Ok(calls)
    }
}

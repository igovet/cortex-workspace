//! Reconstruct exact wait and legacy card facts from the same committed prefix.
use super::{truth, DecisionContext, Event, Row, INVALID};
use crate::{
    lifecycle::{
        transition::question::{self, Binding, Member, QuestionFacts},
        waits::{
            self,
            legacy_mediation::{self, LegacyCard},
        },
    },
    CoreError, CoreResult,
};
use serde_json::Value;

pub(super) use crate::lifecycle::transition::question::RestartDecision;

fn eq_text(a: Option<&str>, b: Option<&str>) -> bool {
    a.is_some() && a == b
}

impl DecisionContext<'_> {
    fn events<'a>(&'a self, kind: &'a str) -> impl Iterator<Item = &'a Event> + 'a {
        self.events.iter().filter(move |event| event.kind == kind)
    }

    fn runtime_events<'a>(&'a self, kind: &'a str) -> impl Iterator<Item = &'a Event> + 'a {
        self.events(kind).filter(|event| event.actor == "runtime")
    }

    fn provision(&self, assignment: &str) -> CoreResult<Option<Row<'_>>> {
        for row in self.source.rows("delegation_provisioning", self.task) {
            if row.text("idempotency_key")? == assignment {
                return Ok(Some(row));
            }
        }
        Ok(None)
    }

    fn node_for_assignment(&self, assignment: &str) -> CoreResult<Option<Row<'_>>> {
        for row in self.source.rows("runtime_nodes", self.task) {
            if row.optional("assignment_ref")? == Some(assignment) {
                return Ok(Some(row));
            }
        }
        Ok(None)
    }

    fn stopped(&self) -> bool {
        self.source.rows("task_stopped", self.task).next().is_some()
    }

    fn preserved(&self, wait: &Value) -> CoreResult<bool> {
        if matches!(wait["kind"].as_str(), Some("command" | "external_job")) {
            return Ok(false);
        }
        if wait["continuation_required"] == true
            && wait["reason"] == "native_session_lost"
            && (wait["kind"].is_null() || wait["kind"] == "question")
        {
            let epoch = wait["owner_epoch"].as_i64();
            let adopted = epoch.is_some()
                && self
                    .events("NATIVE_TASK_ADOPTED")
                    .any(|e| e.payload["owner_epoch"].as_i64() == epoch);
            if adopted {
                if let Some(provision) = self.provision(waits::field(wait, "assignment_ref")?)? {
                    if provision.text("status")? == "terminated"
                        && provision.optional("attempt_id")?
                            == Some(waits::field(wait, "attempt_id")?)
                    {
                        let mut reserved = false;
                        for row in self.source.rows("capacity_reservations", self.task) {
                            reserved |= row.text("state")? != "released";
                        }
                        if !reserved {
                            return Ok(true);
                        }
                    }
                }
            }
        }
        Ok(wait["owner_paused"] == true
            && wait["continuation_required"] == true
            && self.latest("OWNER_TASK_PAUSED", |_| true).is_some_and(|e| {
                e.payload["waitIds"]
                    .as_array()
                    .is_some_and(|ids| ids.contains(&wait["wait_id"]))
            }))
    }

    pub(super) fn wait_valid(&self, wait: &Value) -> CoreResult<bool> {
        if waits::field(wait, "task_id")? != self.task {
            return Err(INVALID);
        }
        let preserved = self.preserved(wait)?;
        if !(matches!(self.state, "EXECUTING" | "REVIEWING") || preserved && self.state == "PAUSED")
            || wait["revision"].as_i64() != Some(self.revision)
            || wait["owner_epoch"].as_i64() != Some(self.owner_epoch)
            || self.stopped()
        {
            return Ok(false);
        }
        let assignment = waits::field(wait, "assignment_ref")?;
        let Some(node) = self.node_for_assignment(assignment)? else {
            return Ok(false);
        };
        if node.integer("revision")? != self.revision || node.text("status")? != "running" {
            return Ok(false);
        }
        if preserved {
            return Ok(true);
        }
        let attempt = waits::field(wait, "attempt_id")?;
        let session = waits::field(wait, "engine_session_ref")?;
        let channel_id = waits::field(wait, "channel_id")?;
        let Some(provision) = self.provision(assignment)? else {
            return Ok(false);
        };
        if provision.optional("attempt_id")? != Some(attempt)
            || provision.optional("engine_session_ref")? != Some(session)
            || provision.optional("channel_id")? != Some(channel_id)
        {
            return Ok(false);
        }
        let strict = matches!(wait["kind"].as_str(), Some("external_job" | "dependency"));
        let now = crate::now();
        if let Some((task, channel)) = self.source.channels(channel_id)? {
            if channel.integer("owner_epoch")? != self.owner_epoch
                || channel.text("role")? != "worker"
                || channel.optional("revoked_at")?.is_some()
                || channel
                    .optional("expires_at")?
                    .is_some_and(|value| value <= now.as_str())
            {
                return Ok(false);
            }
            if !strict {
                return Ok(true);
            }
            let stage = if self.state != "EXECUTING" {
                "review"
            } else if wait["kind"] == "dependency"
                && wait["decision"] == "deferred_replan"
                && node.text("stage")? == crate::lifecycle::outcome_review::STAGE
            {
                crate::lifecycle::outcome_review::STAGE
            } else {
                "execution"
            };
            return Ok(task == self.task
                && channel.optional("attempt_id")? == Some(attempt)
                && channel.optional("assignment_id")? == Some(assignment)
                && provision.integer("owner_epoch")? == self.owner_epoch
                && provision.text("role_id")? == node.text("role")?
                && provision.text("step")? == "ready"
                && provision.text("status")? == "ready"
                && node.text("stage")? == stage
                && node.optional("result_json")?.is_none());
        }
        Ok(false)
    }

    pub(super) fn restart_decision(&self, wait: &Value) -> CoreResult<RestartDecision> {
        if !waits::restart_question(wait) {
            return Ok(question::decide(QuestionFacts::NotRestart));
        }
        let assignment = waits::field(wait, "assignment_ref")?;
        let wait_id = waits::field(wait, "wait_id")?;
        let revision = wait["revision"].as_i64();
        let node_id = wait["node_id"].as_str();
        let mut binding = Binding::Recovering;
        if let Some(node) = self.node_for_assignment(assignment)? {
            if Some(node.integer("revision")?) == revision
                && Some(node.text("node_id")?) == node_id
                && node.text("status")? == "running"
            {
                if let Some(provision) = self.provision(assignment)? {
                    if provision.text("status")? == "terminated" {
                        binding = if eq_text(
                            provision.optional("attempt_id")?,
                            wait["attempt_id"].as_str(),
                        ) && eq_text(
                            provision.optional("channel_id")?,
                            wait["channel_id"].as_str(),
                        ) && eq_text(
                            provision.optional("engine_session_ref")?,
                            wait["engine_session_ref"].as_str(),
                        ) {
                            Binding::Terminated
                        } else {
                            Binding::Mismatch
                        };
                    }
                }
            }
        }
        let mut members = Vec::new();
        for id in waits::question_ids(wait) {
            let mut member = Member::Invalid;
            for question in self.source.rows("pending_questions", self.task) {
                if question.text("id")? == id {
                    member = match question.text("status")? {
                        "answered" => Member::Answered,
                        "open" if question.optional("assignment_ref")? == Some(assignment) => {
                            Member::Open
                        }
                        _ => Member::Invalid,
                    };
                    break;
                }
            }
            members.push(member);
        }
        let mut current = false;
        if revision == Some(self.revision)
            && wait["owner_epoch"].as_i64() == Some(self.owner_epoch)
            && matches!(
                self.state,
                "EXECUTING" | "REVIEWING" | "RECOVERING" | "WAITING_USER"
            )
            && !self.stopped()
        {
            for node in self.source.rows("runtime_nodes", self.task) {
                if node.integer("revision")? == self.revision
                    && Some(node.text("node_id")?) == node_id
                    && matches!(node.text("status")?, "running" | "pending")
                    && node.optional("result_json")?.is_none()
                {
                    current = true;
                    break;
                }
            }
        }
        let opening = self
            .events("WORKER_WAIT_CHANGED")
            .find(|e| e.payload["wait_id"] == wait_id);
        let replacement_reported = opening.is_some_and(|opening| {
            self.runtime_events("ASSIGNMENT_CREATED").any(|assignment| {
                let payload = &assignment.payload;
                assignment.id > opening.id
                    && revision.is_some()
                    && payload["revision"].as_i64() == revision
                    && eq_text(payload["node"].as_str(), node_id)
                    && self.events.iter().any(|e| {
                        e.id > assignment.id
                            && e.actor == "runtime"
                            && matches!(e.kind.as_str(), "WORKER_FAILED" | "WORKER_COMPLETED")
                            && eq_text(
                                e.payload["assignment_ref"].as_str(),
                                payload["assignment_ref"].as_str(),
                            )
                            && e.payload["result"].is_object()
                    })
            })
        });
        Ok(question::decide(QuestionFacts::Lost {
            current,
            replacement_reported,
            binding,
            members: &members,
        }))
    }

    pub(super) fn disposition_current(&self, id: &str) -> bool {
        let plan = self
            .events
            .iter()
            .rev()
            .find(|e| {
                e.actor == "runtime"
                    && matches!(e.kind.as_str(), "PLAN_ACCEPTED" | "PLAN_AMENDED")
                    && e.payload["revision"].as_i64() == Some(self.revision)
            })
            .map_or(0, |event| event.id);
        self.runtime_events("USER_QUESTION_REQUESTED").any(|event| {
            let p = &event.payload;
            let details = &p["assignment_checkout_disposition"];
            p["question_id"] == id
                && details.is_object()
                && details["current_revision"].as_i64() == Some(self.revision)
                && details["current_plan_event"].as_i64() == Some(plan)
                && details["owner_epoch"].as_i64().is_some_and(|epoch| {
                    epoch == self.owner_epoch
                        || truth(&p["required_retry"]) && epoch < self.owner_epoch
                })
        })
    }

    pub(super) fn obstacle_current(
        &self,
        dedup: &str,
        assignment: Option<&str>,
    ) -> CoreResult<bool> {
        let Some(assignment) = assignment else {
            return Ok(false);
        };
        if !matches!(self.state, "EXECUTING" | "PAUSED" | "RECOVERING") {
            return Ok(false);
        }
        let Some(node) = self.node_for_assignment(assignment)? else {
            return Ok(false);
        };
        if node.integer("revision")? != self.revision {
            return Ok(false);
        }
        let status = node.text("status")?;
        if status == "failed" {
            return Ok(true);
        }
        if status != "completed" || node.text("stage")? != "review" {
            return Ok(false);
        }
        let node_id = node.text("node_id")?;
        let latest_plan = self
            .events
            .iter()
            .rev()
            .find(|e| {
                matches!(
                    e.kind.as_str(),
                    "PLAN_ACCEPTED" | "PLAN_AMENDED" | "TASK_REOPENED"
                )
            })
            .map_or(0, |e| e.id);
        Ok(self.events("REVIEW_OUTCOMES_OUTSIDE_PLAN").any(|e| {
            e.id > latest_plan
                && e.payload["revision"].as_i64() == Some(self.revision)
                && e.payload["review"] == node_id
                && e.payload["obstacle"]
                    .as_str()
                    .is_some_and(|obstacle| dedup.strip_prefix("obstacle:") == Some(obstacle))
        }))
    }

    pub(super) fn legacy_card(
        &self,
        id: &str,
        dedup: &str,
        status: &str,
        assignment: Option<&str>,
    ) -> CoreResult<Option<LegacyCard>> {
        let Some(assignment) = assignment else {
            return Ok(None);
        };
        let mut found = None;
        for opening in self.runtime_events("USER_QUESTION_REQUESTED").filter(|e| {
            let p = &e.payload;
            p["question_id"] == id
                && p["assignment_ref"] == assignment
                && truth(&p["node_question"])
                && p["asked_by"] == "runtime"
                && p["fallback_reason"].is_string()
                && p["mediation_ref"].is_null()
        }) {
            for required in self.runtime_events("OWNER_DECISION_REQUIRED").filter(|e| {
                e.id < opening.id
                    && e.payload["assignment_ref"] == assignment
                    && eq_text(
                        e.payload["id"].as_str(),
                        opening.payload["obstacle"].as_str(),
                    )
                    && dedup.strip_prefix("obstacle:") == e.payload["id"].as_str()
            }) {
                for mediation in self
                    .runtime_events("WORKER_QUESTION_MEDIATION_FAILED")
                    .filter(|e| {
                        let p = &e.payload;
                        let revision = p["revision"].as_i64();
                        e.id < required.id
                            && p["assignment_ref"] == assignment
                            && eq_text(
                                p["mediation_ref"].as_str(),
                                required.payload["mediation_ref"].as_str(),
                            )
                            && revision.is_some()
                            && revision == required.payload["revision"].as_i64()
                            && p["original_questions"]
                                .as_array()
                                .is_some_and(|q| q.len() == 1)
                            && (status == "open"
                                || self.runtime_events("WORKER_QUESTION_SOURCE_RECORDED").any(
                                    |r| {
                                        r.id > opening.id
                                            && r.payload["question_id"] == id
                                            && r.payload["restored_legacy_mediation_event"].as_i64()
                                                == Some(e.id)
                                    },
                                ))
                    })
                {
                    if found.is_some() {
                        return Err(CoreError::Refused("worker_question_binding_changed"));
                    }
                    found = Some((mediation, opening));
                }
            }
        }
        found
            .map(|(mediation, opening)| {
                legacy_mediation::from_recorded(mediation.id, &mediation.payload, &opening.payload)
            })
            .transpose()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::file_state::rows::{history_control::HistoryControl, Cell, Change};
    use serde_json::json;

    fn add(
        store: &mut HistoryControl,
        table: &str,
        columns: &[&str],
        values: &[Value],
    ) -> CoreResult<()> {
        let row: Vec<_> = values
            .iter()
            .map(|value| match value {
                Value::Null => Cell::Null,
                Value::Number(number) => Cell::Integer(number.as_i64().unwrap()),
                Value::String(text) => Cell::Text(text.clone()),
                other => Cell::Text(other.to_string()),
            })
            .collect();
        let columns: Vec<_> = columns.iter().map(|name| (*name).to_owned()).collect();
        store.observe(&Change::Row {
            table,
            columns: &columns,
            row: &row,
        })
    }

    fn event(id: i64, kind: &str, payload: Value) -> Event {
        Event {
            id,
            kind: kind.to_owned(),
            payload,
            actor: "runtime".into(),
            at: "2026-01-01T00:00:00Z".into(),
        }
    }

    fn context<'a>(source: &'a HistoryControl, events: &'a [Event]) -> DecisionContext<'a> {
        DecisionContext {
            source,
            events,
            task: "task",
            revision: 1,
            state: "EXECUTING",
            requirement: 1,
            owner_epoch: 2,
            execution_version: 3,
            execution: "execution",
            session: "session",
            native: true,
            retained_language: None,
            legacy_position: &|_| Ok(0),
        }
    }

    #[test]
    fn lost_wait_remains_answerable_until_exact_replacement_reports() -> CoreResult<()> {
        let mut source = HistoryControl::default();
        add(
            &mut source,
            "runtime_nodes",
            &[
                "rowid",
                "task_id",
                "assignment_ref",
                "node_id",
                "revision",
                "status",
                "role",
                "stage",
                "result_json",
            ],
            &[
                json!(1),
                json!("task"),
                json!("assignment"),
                json!("node"),
                json!(1),
                json!("running"),
                json!("worker-rust"),
                json!("execution"),
                Value::Null,
            ],
        )?;
        add(
            &mut source,
            "delegation_provisioning",
            &[
                "rowid",
                "task_id",
                "idempotency_key",
                "role_id",
                "attempt_id",
                "engine_session_ref",
                "channel_id",
                "owner_epoch",
                "step",
                "status",
            ],
            &[
                json!(1),
                json!("task"),
                json!("assignment"),
                json!("worker-rust"),
                json!("attempt"),
                json!("engine"),
                json!("channel"),
                json!(2),
                json!("ready"),
                json!("terminated"),
            ],
        )?;
        add(
            &mut source,
            "pending_questions",
            &[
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
            ],
            &[
                json!(1),
                json!("task"),
                json!("question"),
                json!("Choose?"),
                json!("worker:d"),
                json!("open"),
                Value::Null,
                json!("assignment"),
                json!("2026-01-01T00:00:00Z"),
                Value::Null,
                Value::Null,
            ],
        )?;
        let wait = json!({"task_id":"task","kind":"question","status":"open", "question_id":"question",
            "wait_id":"wait","revision":1,"node_id":"node","attempt_id":"attempt","assignment_ref":"assignment",
            "channel_id":"channel","engine_session_ref":"engine","owner_epoch":2,"continuation_required":true,
            "reason":"native_session_lost"});
        add(
            &mut source,
            "trusted_channels",
            &[
                "rowid",
                "task_id",
                "channel_id",
                "owner_epoch",
                "role",
                "expires_at",
                "revoked_at",
                "attempt_id",
                "assignment_id",
            ],
            &[
                json!(1),
                json!("task"),
                json!("channel"),
                json!(2),
                json!("worker"),
                Value::Null,
                Value::Null,
                json!("attempt"),
                json!("assignment"),
            ],
        )?;
        let mut active = wait.clone();
        active["reason"] = json!("question_open");
        active["continuation_required"] = json!(false);
        assert!(context(&source, &[]).wait_valid(&active)?);
        active["owner_epoch"] = json!(1);
        assert!(!context(&source, &[]).wait_valid(&active)?);
        let mut events = vec![event(4, "WORKER_WAIT_CHANGED", wait.clone())];
        assert_eq!(
            context(&source, &events).restart_decision(&wait)?,
            RestartDecision::WaitForOwner
        );
        events.push(event(
            5,
            "ASSIGNMENT_CREATED",
            json!({
                "revision":1,"node":"node","assignment_ref":"new"
            }),
        ));
        events.push(event(
            6,
            "WORKER_FAILED",
            json!({"assignment_ref":"another","result":{}}),
        ));
        assert_eq!(
            context(&source, &events).restart_decision(&wait)?,
            RestartDecision::WaitForOwner
        );
        events.push(event(
            7,
            "WORKER_COMPLETED",
            json!({"assignment_ref":"new","result":{}}),
        ));
        assert_eq!(
            context(&source, &events).restart_decision(&wait)?,
            RestartDecision::Replaced
        );
        Ok(())
    }

    #[test]
    fn legacy_card_uses_only_the_exact_recorded_mediation() -> CoreResult<()> {
        let source = HistoryControl::default();
        let mut events = vec![
            event(
                1,
                "WORKER_QUESTION_MEDIATION_FAILED",
                json!({
                    "mediation_ref":"request","assignment_ref":"assignment","revision":1,"worker_role":"worker-rust",
                    "original_questions":[{"question":"Which file?", "options":["a.rs","b.rs"], "topic":"File"}]
                }),
            ),
            event(
                2,
                "OWNER_DECISION_REQUIRED",
                json!({"id":"obstacle","assignment_ref":"assignment",
                "mediation_ref":"request","revision":1}),
            ),
            event(
                3,
                "USER_QUESTION_REQUESTED",
                json!({"question_id":"question","assignment_ref":"assignment",
                "asked_by":"runtime","node_question":true,"fallback_reason":"legacy","obstacle":"obstacle",
                "options":["Retry","Cancel"]}),
            ),
        ];
        let ctx = context(&source, &events);
        let card = ctx
            .legacy_card("question", "obstacle:obstacle", "open", Some("assignment"))?
            .unwrap();
        assert_eq!(card.version, 1);
        assert_eq!(card.form.question, "Which file?");
        assert!(ctx
            .legacy_card(
                "question",
                "obstacle:obstacle",
                "answered",
                Some("assignment")
            )?
            .is_none());
        events.push(event(
            4,
            "WORKER_QUESTION_SOURCE_RECORDED",
            json!({"question_id":"question",
            "restored_legacy_mediation_event":1}),
        ));
        assert_eq!(
            context(&source, &events)
                .legacy_card(
                    "question",
                    "obstacle:obstacle",
                    "answered",
                    Some("assignment")
                )?
                .unwrap()
                .version,
            1
        );
        Ok(())
    }
}

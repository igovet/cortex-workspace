//! Owner questions: coordinator `user_question_request`, worker `ask_question`, scope/escalation requests.
//! Model: every question is a `Question` aggregate (source = coordinator or the asking node) and the task
//! enters `WaitingUser` (the node stays `Running`; the runtime resumes the task when the owner answers).
use super::*;

fn option_labels(v: Option<&Value>) -> Result<Vec<String>, ToolError> {
    let Some(v) = v else { return Ok(vec![]) };
    v.as_array()
        .ok_or_else(|| ToolError::Invalid("`options` must be a list".into()))?
        .iter()
        .map(|o| match o {
            Value::String(s) => Ok(s.clone()),
            Value::Object(m) => m.get("label").and_then(Value::as_str).map(str::to_string).ok_or_else(|| ToolError::Invalid("option objects need a `label`".into())),
            _ => Err(ToolError::Invalid("options are strings or {label, detail}".into())),
        })
        .collect()
}

fn build(item: &Value, from: &QuestionSource, description: Option<&str>) -> Result<(Question, DomainEvent), ToolError> {
    let text = req_str(item, "question")?;
    let options = option_labels(item.get("options"))?;
    let recommended = match item.get("recommended").and_then(Value::as_u64) {
        None => None,
        Some(i) => Some(
            options
                .get((i as usize).wrapping_sub(1))
                .cloned()
                .ok_or_else(|| ToolError::Invalid(format!("recommended must be between 1 and {}", options.len())))?,
        ),
    };
    let description = str_arg(item, "description").or(description).filter(|d| !d.trim().is_empty());
    let text = match description {
        Some(d) => format!("{text}\n\n{d}"),
        None => text.to_string(),
    };
    Question::ask(from.clone(), text, options, recommended).map_err(dom)
}

impl<S: Ports> CortexTools<S> {
    fn source(&self, ch: &Channel) -> QuestionSource {
        match ch.node() {
            Some(n) if ch.role() == ChannelRole::Worker => QuestionSource::Node(n.clone()),
            _ => QuestionSource::Coordinator,
        }
    }

    /// Persist the questions, then move the task to `WaitingUser` (unless it already waits).
    fn raise(&self, qs: Vec<(Question, DomainEvent)>) -> R {
        let task = self.task()?;
        let waiting = task.state() == TaskState::WaitingUser;
        if !waiting {
            task.clone().wait_for_user().map_err(dom)?; // dry run: nothing is written when illegal
        }
        let mut ids = vec![];
        for (q, ev) in &qs {
            QuestionRepo::create(&*self.store, self.at(), q).map_err(port)?;
            self.log(ev)?;
            ids.push(q.id().to_string());
        }
        if !waiting {
            self.update_task(|t| t.wait_for_user())?;
        }
        Ok(ToolOutput::text(format!("{} question(s) recorded for the owner. End your turn; the answer arrives as your next prompt.", ids.len()))
            .with_structured(json!({"question_ids": ids, "state": "waiting_user"})))
    }

    fn batch(&self, a: &Value, from: &QuestionSource) -> R {
        let items: Vec<(Question, DomainEvent)> = match a.get("questions").and_then(Value::as_array) {
            Some(list) => list.iter().map(|i| build(i, from, None)).collect::<Result<_, _>>()?,
            None if a.get("question").is_some() => vec![build(a, from, None)?],
            None => return Err(ToolError::Invalid("`question` (or `questions`) is required".into())),
        };
        self.raise(items)
    }

    pub(super) fn user_question_request(&self, a: &Value) -> R {
        self.batch(a, &QuestionSource::Coordinator)
    }

    pub(super) fn ask_question(&self, ch: &Channel, a: &Value) -> R {
        let node = self.node_of(ch)?;
        if node.status() != NodeStatus::Running {
            return Err(refused("invalid_state", "the assignment is not running"));
        }
        self.batch(a, &self.source(ch))
    }

    fn request_to_owner(&self, ch: &Channel, note: String, text: String) -> R {
        self.log(&DomainEvent::note(note))?;
        let item = json!({"question": text, "options": ["Approve", "Decline"]});
        let q = build(&item, &self.source(ch), None)?;
        self.raise(vec![q])
    }

    pub(super) fn scope_request(&self, ch: &Channel, a: &Value) -> R {
        let (reason, scope) = (req_str(a, "reason")?, string_list(a, "scope")?);
        let who = self.source(ch);
        self.request_to_owner(
            ch,
            format!("scope_request from {who:?}: {} -- {reason}", scope.join(", ")),
            format!("A worker asks to extend its scope to: {}.\n\nReason: {reason}", scope.join(", ")),
        )
    }

    pub(super) fn escalation_request(&self, ch: &Channel, a: &Value) -> R {
        let (question, reason) = (req_str(a, "question")?, req_str(a, "reason")?);
        self.request_to_owner(ch, format!("escalation_request: {question} -- {reason}"), format!("{question}\n\nReason: {reason}"))
    }
}

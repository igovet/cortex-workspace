//! Sprint planning thread, plan rows, summary and queue messages.
use super::{
    git_actions::same_branch,
    review::{acceptance, checks_line, in_conflict, integration_facts, result},
    status_text::{plain_reason, plain_stop, resource_wait_label},
};
use crate::{
    model::*,
    store::{
        selectors::{automatic_finish_text, open_planning_entry, status_word, ColumnId},
        TaskView, WorkspaceIndex,
    },
};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

pub fn item_title(item: &PlanItem) -> &str {
    item.title.as_deref().unwrap_or(&item.description)
}
pub(crate) fn member<'a>(
    index: &'a WorkspaceIndex,
    key: &SprintKey,
    id: &TaskId,
) -> Option<&'a Arc<TaskView>> {
    index.task(&TaskKey {
        project: key.project.clone(),
        task_id: id.clone(),
    })
}
pub(crate) fn order_of<'a>(
    index: &'a WorkspaceIndex,
    key: &SprintKey,
    sprint: &Sprint,
) -> Option<&'a SprintOrder> {
    index
        .orders
        .get(key)
        .filter(|o| o.mode == sprint.run_mode && o.queue_state == sprint.queue_state)
}
pub(crate) fn automatic_queue(sprint: &Sprint) -> Option<&SprintQueue> {
    if sprint.run_mode == SprintRunMode::Manual {
        return None;
    }
    let q = sprint.automatic_queue.as_ref()?;
    match q.kind {
        QueueHoldKind::OwnerIntegration if !q.needs_owner || q.task_id.is_none() => return None,
        QueueHoldKind::Continuation
            if q.needs_owner
                && (q.task_id.is_none()
                    || !matches!(
                        q.code.as_str(),
                        "continuation_cap" | "outcome_unknown" | "owner_blocker"
                    )) =>
        {
            return None
        }
        _ => {}
    }
    if q.next_actor.is_some() || q.owner_actions.is_some() || q.asks.is_some() {
        let (Some(actor), Some(actions), Some(asks)) = (q.next_actor, &q.owner_actions, &q.asks)
        else {
            return None;
        };
        if (actor == HoldActor::Owner) != q.needs_owner
            || (q.needs_owner && (actions.is_empty() || asks.is_empty()))
            || actions.iter().any(|a| {
                !matches!(
                    a.as_str(),
                    "allow_finish"
                        | "accept_result"
                        | "allow_repair"
                        | "allow_retries"
                        | "confirm_and_continue"
                        | "resume_task"
                        | "retry"
                        | "confirm_integration"
                        | "resolve_conflict"
                        | "change_run_mode"
                        | "ask_agent"
                        | "close_as_is"
                )
            })
        {
            return None;
        }
    }
    Some(q)
}
fn questions(session: Option<&TaskSession>) -> impl Iterator<Item = &Question> {
    session
        .into_iter()
        .flat_map(|s| &s.decisions)
        .filter_map(|d| match d {
            Decision::Question(q) => Some(q),
            _ => None,
        })
}
fn options(entry: &SprintEntry) -> Option<Vec<QuestionOption>> {
    Some(
        entry
            .options
            .as_ref()?
            .iter()
            .map(|label| QuestionOption {
                label: label.clone(),
                sub: None,
                option_id: None,
                recommended: None,
            })
            .collect(),
    )
}
pub fn planning_asks(sprint: &Sprint, session: Option<&TaskSession>) -> Vec<Question> {
    if matches!(
        sprint.planning,
        SprintPlanning::Created | SprintPlanning::Cancelled
    ) {
        return Vec::new();
    }
    let open: Vec<_> = questions(session)
        .filter(|q| {
            q.suspended != Some(true)
                && ((q.answer.is_none() && !q.withdrawn) || q.held == Some(true))
        })
        .cloned()
        .collect();
    if !open.is_empty() || sprint.planning != SprintPlanning::Question {
        return open;
    }
    open_planning_entry(sprint)
        .map(|ask| Question {
            id: "planning".into(),
            from: String::new(),
            text: ask.text.clone(),
            options: options(ask).unwrap_or_default(),
            at: ask.at,
            worker_id: None,
            description: None,
            answer: None,
            withdrawn: false,
            suspended: None,
            held: None,
            options_only: None,
            batch_id: None,
            topic: None,
            replaced_by: None,
        })
        .into_iter()
        .collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThreadKind {
    Qa,
    Note,
    Message,
    Event,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThreadEntry {
    pub key: String,
    pub kind: ThreadKind,
    pub text: String,
    pub question: Option<String>,
    pub description: Option<String>,
    pub options: Option<Vec<QuestionOption>>,
    pub at: Option<i64>,
    pub attachments: Option<Vec<AttachmentInput>>,
}
fn answer_attachments(q: &Question) -> Option<Vec<AttachmentInput>> {
    Some(
        q.answer
            .as_ref()?
            .attachments
            .as_ref()?
            .iter()
            .cloned()
            .map(AttachmentInput::Reference)
            .collect(),
    )
}
pub fn planning_thread(
    sprint: &Sprint,
    session: Option<&TaskSession>,
    show_question: bool,
) -> Vec<ThreadEntry> {
    let mut settled: Vec<_> = questions(session)
        .filter(|q| q.answer.is_some() && q.held != Some(true))
        .collect();
    let open = show_question.then(|| open_planning_entry(sprint)).flatten();
    let mut out = Vec::new();
    let mut question: Option<&SprintEntry> = None;
    let flush = |q: &mut Option<&SprintEntry>, out: &mut Vec<_>, key: &str| {
        if let Some(q) = q.take() {
            out.push(ThreadEntry {
                key: format!("note:{key}"),
                kind: ThreadKind::Note,
                text: q.text.clone(),
                at: None,
                attachments: None,
                question: None,
                description: None,
                options: None,
            });
        }
    };
    for (i, e) in sprint.conversation.iter().flatten().enumerate() {
        if open.is_some_and(|q| std::ptr::eq(q, e)) {
            continue;
        }
        match e.kind {
            SprintEntryKind::Question => {
                flush(&mut question, &mut out, &i.to_string());
                question = Some(e);
            }
            SprintEntryKind::Answer => {
                if questions(session).any(|q| {
                    q.held == Some(true) && q.answer.as_ref().is_some_and(|a| a.text == e.text)
                }) {
                    continue;
                }
                let d = settled
                    .iter()
                    .position(|q| q.answer.as_ref().is_some_and(|a| a.text == e.text))
                    .map(|at| settled.remove(at));
                let key = d.map_or_else(|| i.to_string(), |q| q.id.to_string());
                out.push(ThreadEntry {
                    key: format!("qa:{key}"),
                    kind: ThreadKind::Qa,
                    text: e.text.clone(),
                    question: Some(
                        d.map(|q| q.text.clone())
                            .or_else(|| question.map(|q| q.text.clone()))
                            .unwrap_or_default(),
                    ),
                    description: d.and_then(|q| q.description.clone()),
                    options: d
                        .map(|q| q.options.clone())
                        .or_else(|| question.and_then(options)),
                    at: d.and_then(|q| q.answer.as_ref()?.at).or(e.at),
                    attachments: e
                        .attachments
                        .clone()
                        .filter(|a| !a.is_empty())
                        .or_else(|| d.and_then(answer_attachments)),
                });
                question = None;
            }
            kind => {
                flush(&mut question, &mut out, &i.to_string());
                let (name, kind) = match kind {
                    SprintEntryKind::Note => ("note", ThreadKind::Note),
                    SprintEntryKind::Message => ("message", ThreadKind::Message),
                    SprintEntryKind::Event => ("event", ThreadKind::Event),
                    _ => unreachable!(),
                };
                out.push(ThreadEntry {
                    key: format!("{name}:{i}"),
                    kind,
                    text: e.text.clone(),
                    question: None,
                    description: None,
                    options: None,
                    at: e.at,
                    attachments: e.attachments.clone(),
                });
            }
        }
    }
    flush(&mut question, &mut out, "end");
    out.extend(settled.into_iter().filter_map(|q| {
        let a = q.answer.as_ref()?;
        Some(ThreadEntry {
            key: format!("qa:{}", q.id),
            kind: ThreadKind::Qa,
            text: a.text.clone(),
            question: Some(q.text.clone()),
            description: q.description.clone(),
            options: Some(q.options.clone()),
            at: a.at,
            attachments: answer_attachments(q),
        })
    }));
    out
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SprintView {
    pub asks: Vec<Question>,
    pub thread: Vec<ThreadEntry>,
    /// Older board reads omit the saved conversation. Settled session records
    /// can still be displayed, but they do not prove the thread is complete.
    pub conversation_complete: bool,
}
impl SprintView {
    pub fn planning(sprint: &Sprint, session: Option<&TaskSession>, show_question: bool) -> Self {
        Self {
            asks: planning_asks(sprint, session),
            thread: planning_thread(sprint, session, show_question),
            conversation_complete: sprint.conversation.is_some(),
        }
    }
}
fn plural(n: usize, word: &str) -> String {
    format!("{n} {word}{}", if n == 1 { "" } else { "s" })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum WordGroup {
    Ready,
    Working,
    Needs,
    Next,
    Blocked,
    Merged,
    Closed,
    Unverified,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Word {
    pub text: String,
    pub tone: &'static str,
    pub icon: &'static str,
    pub spin: bool,
    pub group: WordGroup,
}

fn word(text: impl Into<String>, tone: &'static str, icon: &'static str, group: WordGroup) -> Word {
    Word {
        text: text.into(),
        tone,
        icon,
        group,
        spin: false,
    }
}
fn wait_word(v: &TaskView, key: &SprintKey, index: &WorkspaceIndex) -> Option<Word> {
    if v.unknown || v.column == ColumnId::Archive || v.process() != Some(ProcessState::Live) {
        return None;
    }
    let p = v.task.projection.as_ref()?;
    let has = |code| p.warnings.iter().any(|w| w == code);
    let issue = v
        .saved
        .as_ref()
        .and_then(|saved| saved.issue.as_deref())
        .or(p.wait_reason.as_deref());
    let status = v.task.status;
    let resource = (status == Some(TaskStatus::Working))
        .then(|| p.warnings.iter().find_map(|w| resource_wait_label(Some(w))))
        .flatten();
    let mut text = if v.dependency_owner_input() {
        "Send an update to unblock the dependency".into()
    } else if has("stale_scheduling_wait") {
        plain_reason(p.wait_reason.as_deref(), "Waiting for a runtime dependency")
    } else if let Some(label) = resource {
        label.into()
    } else if has("waiting_for_provider_capacity") || has("waiting_for_engine_capacity") {
        plain_reason(issue, "Waiting for an engine connection")
    } else if matches!(status, Some(TaskStatus::Working | TaskStatus::NeedsYou))
        && (has("waiting_for_files") || has("waiting_for_sprint_turn"))
    {
        if let Some((holder, context)) = p
            .files_wait
            .as_ref()
            .and_then(|c| {
                member(index, key, &TaskId::from(c.holder_task_id.as_str())).map(|t| (t, c))
            })
            .filter(|(t, _)| t.key != v.key)
        {
            if has("waiting_for_sprint_turn") {
                format!(
                    "Waiting for the task “{}” in the sprint queue",
                    holder.title()
                )
            } else {
                format!(
                    "Waiting for the task “{}” to release {}",
                    holder.title(),
                    context.release_target
                )
            }
        } else {
            plain_reason(
                p.wait_reason.as_deref(),
                if has("waiting_for_sprint_turn") {
                    "Waiting for a turn in the sprint queue"
                } else {
                    "Waiting for another task to release files"
                },
            )
        }
    } else if v.running == 0
        && p.orchestration_waits
            .iter()
            .any(|w| w.reason == "external_outage")
    {
        "Waiting for service".into()
    } else if let Some(label) = v.runtime_activity_wait() {
        label.into()
    } else {
        return None;
    };
    if status == Some(TaskStatus::Working)
        && !has("stale_wait_no_active_work")
        && v.checkout_wait_work_continues().unwrap_or(v.running > 0)
    {
        let mut chars = text.chars();
        let lower: String = chars
            .next()
            .into_iter()
            .flat_map(char::to_lowercase)
            .chain(chars)
            .collect();
        text = format!("Work continues; {lower}");
    }
    Some(word(text, "st-warn", "hourglass", WordGroup::Blocked))
}

fn automatic_word(v: &TaskView, hold: Option<&SprintQueue>, sprint: &Sprint) -> Option<Word> {
    use WordGroup::*;
    let status = v.task.status?;
    if v.unknown
        || matches!(
            status,
            TaskStatus::Done | TaskStatus::ClosedUnverified | TaskStatus::Stopping
        )
    {
        return None;
    }
    if let Some(hold) = hold.filter(|h| h.kind != QueueHoldKind::OwnerIntegration) {
        return Some(if hold.kind == QueueHoldKind::Continuation {
            word(plain_stop(Some(&hold.reason)), "st-warn", "pause", Blocked)
        } else {
            word(
                plain_reason(Some(&hold.reason), ""),
                "st-warn",
                "alert",
                Blocked,
            )
        });
    }
    let p = v.task.projection.as_ref();
    let issue = v
        .saved
        .as_ref()
        .and_then(|saved| saved.issue.as_deref())
        .or_else(|| p.and_then(|p| p.wait_reason.as_deref()));
    if let Some(c) = p.and_then(|p| p.automatic_continuation.as_ref()) {
        if c["lastContinuationReason"] == "native_exit_recheck_timeout" {
            return Some(word(
                plain_reason(Some("native_exit_recheck_timeout"), ""),
                "st-warn",
                "hourglass",
                Blocked,
            ));
        }
        if let Some(pause) = c
            .get("pause")
            .filter(|p| p.is_object())
            .filter(|_| status == TaskStatus::Paused)
        {
            return Some(word(
                plain_stop(pause.get("reason").and_then(|r| r.as_str())),
                "st-warn",
                "pause",
                Blocked,
            ));
        }
        if let Some(reason) = c
            .get("lastContinuationReason")
            .and_then(|r| r.as_str())
            .filter(|s| !s.is_empty() && status == TaskStatus::Working && p.is_some_and(|p| {
                !matches!(p.phase.as_str(), "review" | "verification" | "finalizing" | "result")
            }))
        {
            return Some(Word {
                spin: true,
                ..word(
                    format!("Automatic continuation: {}", plain_reason(Some(reason), "")),
                    "st-run",
                    "loader",
                    Working,
                )
            });
        }
        if issue == Some("automatic_continuation_pending") {
            return Some(word(
                "Preparing automatic continuation",
                "st-idle",
                "hourglass",
                Blocked,
            ));
        }
    }
    if sprint.run_mode != SprintRunMode::Automatic {
        return None;
    }
    if in_conflict(v) {
        return Some(word("Integration conflict", "st-bad", "alert", Blocked));
    }
    match status {
        TaskStatus::Review => Some(word(
            "Result recorded; awaiting automatic acceptance",
            "st-idle",
            "hourglass",
            Blocked,
        )),
        TaskStatus::ReadyToMerge => Some(word(
            if acceptance(v).is_some() {
                "Accepted; awaiting automatic finish"
            } else {
                "Awaiting automatic finish"
            },
            "st-idle",
            "hourglass",
            Blocked,
        )),
        TaskStatus::NeedsYou => Some(word(
            plain_reason(issue, "Run waiting"),
            "st-idle",
            "pause",
            Blocked,
        )),
        TaskStatus::Paused => Some(word(
            plain_reason(issue, "Paused"),
            "st-idle",
            "pause",
            Blocked,
        )),
        TaskStatus::Failed | TaskStatus::Cancelled => Some(word(
            plain_reason(issue, status_word(Some(status))),
            "st-warn",
            "x-circle",
            Blocked,
        )),
        _ => None,
    }
}
fn ready_step(v: &TaskView) -> &'static str {
    if v.has_git == Some(false)
        || same_branch(v)
        || (v.target.is_empty() && matches!(v.checkout(), Some(Checkout::Main { .. })))
    {
        "Ready to finish"
    } else {
        "Ready to merge"
    }
}
fn ready_label(v: &TaskView) -> String {
    let facts = integration_facts(v);
    if v.has_git == Some(false) {
        "Ready to finish".into()
    } else if facts.is_some_and(|g| g.already_in_target && g.target_branch == v.target) {
        format!("Already in {}", v.target)
    } else if facts.is_some_and(|g| g.no_changes == Some(true) && g.commit_available != Some(true))
    {
        "Nothing to commit".into()
    } else if same_branch(v) {
        if facts.is_some_and(|g| g.commit_available == Some(true)) {
            format!("Commit to {}", v.target)
        } else {
            "Review task".into()
        }
    } else {
        ready_step(v).into()
    }
}

pub fn word_of(
    v: &TaskView,
    next: bool,
    index: &WorkspaceIndex,
    key: &SprintKey,
    sprint: &Sprint,
) -> Word {
    use WordGroup::*;
    let f = v.presentation();
    let hold = automatic_queue(sprint).filter(|h| h.task_id.as_ref() == Some(&v.key.task_id));
    if sprint.run_mode == SprintRunMode::Automatic
        && !v.unknown
        && !matches!(v.column, ColumnId::Archive | ColumnId::ClosedUnverified)
        && !matches!(
            v.task.status,
            Some(
                TaskStatus::Done
                    | TaskStatus::Failed
                    | TaskStatus::Cancelled
                    | TaskStatus::Stopping
            )
        )
    {
        if let Some(d) = v.owner_decision.as_ref() {
            return word(
                "Needs you",
                "st-warn",
                if matches!(d, Decision::Permission(_)) {
                    "shield"
                } else {
                    "question"
                },
                Needs,
            );
        }
    }
    if let Some(q) = hold.filter(|q| {
        q.kind == QueueHoldKind::OwnerIntegration
            && !v.unknown
            && v.column != ColumnId::Archive
            && v.task.status == Some(TaskStatus::ReadyToMerge)
    }) {
        return word(plain_reason(Some(&q.reason), ""), "st-warn", "merge", Needs);
    }
    if let Some(word) = wait_word(v, key, index).or_else(|| automatic_word(v, hold, sprint)) {
        return word;
    }
    if in_conflict(v) {
        return word("Conflict", "st-bad", "alert", Working);
    }
    if v.unknown {
        return word(v.fact.text.clone(), "st-idle", "help", Working);
    }
    match v.task.status {
        Some(TaskStatus::Working) => Word {
            spin: true,
            ..word("Working", "st-run", "loader", Working)
        },
        Some(TaskStatus::Paused) => word("Paused", "st-idle", "pause", Needs),
        Some(TaskStatus::Stopping) => word("Stopping", "st-warn", "hourglass", Working),
        Some(TaskStatus::NeedsYou) => word("Needs you", "st-warn", "question", Needs),
        Some(TaskStatus::Review) => word("Review", "st-idle", "eye", Needs),
        Some(TaskStatus::ReadyToMerge) => word(ready_label(v), "st-merge", "merge", Ready),
        Some(TaskStatus::Failed) => word("Run failed", "st-bad", "x-circle", Needs),
        Some(TaskStatus::Cancelled) => word("Run cancelled", "st-idle", "x-circle", Needs),
        Some(TaskStatus::ClosedUnverified) => {
            word(v.fact.text.clone(), "st-idle", "alert", Unverified)
        }
        Some(TaskStatus::Done) => {
            if v.has_git == Some(false)
                && (f.integration.is_some() || f.work == Some(WorkState::Merged))
            {
                word("Done", "st-idle", "check", Closed)
            } else if let Some(i) = f.integration.as_ref().filter(|i| i.automatic == Some(true)) {
                word(automatic_finish_text(i), "st-idle", "check", Closed)
            } else if let Some(i) = f
                .integration
                .as_ref()
                .filter(|i| i.method == IntegrationMethod::Commit)
            {
                word(
                    format!("Committed to {}", i.target_branch),
                    "st-idle",
                    "check",
                    Closed,
                )
            } else if f.work == Some(WorkState::Merged) {
                word("Merged", "st-merge", "merge", Merged)
            } else {
                let (text, icon) = match f.closed_as {
                    Some(ClosedAs::External) => ("Done outside the app", "circle"),
                    Some(ClosedAs::Cancel) => ("Cancelled", "x-circle"),
                    _ => ("Closed as is", "circle"),
                };
                word(text, "st-idle", icon, Closed)
            }
        }
        Some(TaskStatus::Draft) => {
            let Some(deps) = &v.task.dependencies else {
                return word(v.fact.text.clone(), "st-idle", "help", Working);
            };
            if deps.iter().any(|d| {
                member(index, key, d).is_none_or(|d| !d.dependency_ready(Some(sprint.run_mode)))
            }) {
                word("Blocked", "st-idle", "hourglass", Blocked)
            } else if next {
                word("Next", "st-idle", "circle", Next)
            } else {
                word("Queued", "st-idle", "circle", Blocked)
            }
        }
        None => word(v.fact.text.clone(), "st-idle", "help", Working),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlanSource {
    Infer,
    Version(u64),
    Tasks,
    Draft,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanRowItem {
    pub key: String,
    pub title: Option<String>,
    pub description: Option<String>,
    pub depends_on: Vec<String>,
    pub acceptance: Option<String>,
    pub complexity: Option<PlanComplexity>,
}
impl From<&PlanItem> for PlanRowItem {
    fn from(item: &PlanItem) -> Self {
        Self {
            key: item.key.clone(),
            title: item.title.clone(),
            description: Some(item.description.clone()),
            depends_on: item.depends_on.clone(),
            acceptance: item.acceptance.clone(),
            complexity: item.complexity,
        }
    }
}
#[derive(Debug, Clone, PartialEq)]
pub struct PlanRow {
    pub item: PlanRowItem,
    pub no: usize,
    pub deps: Vec<usize>,
    pub view: Option<Arc<TaskView>>,
    pub word: Option<Word>,
    pub waits: Vec<usize>,
    pub backed: bool,
}
fn run_order(items: &[PlanRowItem]) -> Vec<&str> {
    let mut done = BTreeSet::new();
    let mut out = Vec::new();
    while let Some(next) = items.iter().find(|i| {
        !done.contains(i.key.as_str()) && i.depends_on.iter().all(|d| done.contains(d.as_str()))
    }) {
        done.insert(next.key.as_str());
        out.push(next.key.as_str());
    }
    out
}
fn roster_pairs(
    index: &WorkspaceIndex,
    key: &SprintKey,
    sprint: &Sprint,
    items: &[PlanRowItem],
) -> Option<BTreeMap<String, TaskId>> {
    let order = run_order(items);
    if order.len() != items.len() || sprint.task_ids.len() < items.len() {
        return None;
    }
    let ids: BTreeMap<_, _> = order
        .into_iter()
        .map(str::to_owned)
        .zip(sprint.task_ids.iter().cloned())
        .collect();
    for item in items {
        if let Some(v) = member(index, key, ids.get(&item.key)?) {
            let want: BTreeSet<_> = item.depends_on.iter().filter_map(|d| ids.get(d)).collect();
            let deps = v.task.dependencies.as_ref()?;
            if deps.len() != want.len() || deps.iter().any(|d| !want.contains(d)) {
                return None;
            }
        }
    }
    Some(ids)
}
fn numbers<'a>(keys: impl IntoIterator<Item = &'a str>) -> BTreeMap<&'a str, usize> {
    let mut numbers = BTreeMap::new();
    for (i, k) in keys.into_iter().enumerate() {
        numbers.entry(k).or_insert(i + 1);
    }
    numbers
}
fn build_plan_rows(
    index: &WorkspaceIndex,
    key: &SprintKey,
    sprint: &Sprint,
    items: Vec<PlanRowItem>,
    pairs: Option<&BTreeMap<String, TaskId>>,
) -> Vec<PlanRow> {
    let next = order_of(index, key, sprint)
        .and_then(|o| o.not_started.iter().find(|p| p.next))
        .map(|p| &p.task_id);
    let numbers = numbers(items.iter().map(|i| i.key.as_str()));
    let no = |key: &str| numbers.get(key).copied().unwrap_or(0);
    let view = |name| pairs.and_then(|ids| member(index, key, ids.get(name)?));
    items
        .iter()
        .enumerate()
        .map(|(i, item)| {
            let v = view(&item.key);
            let deps = item.depends_on.iter().map(|d| no(d)).collect();
            let waits = item
                .depends_on
                .iter()
                .filter(|d| view(d).is_none_or(|v| !v.dependency_ready(Some(sprint.run_mode))))
                .map(|d| no(d))
                .collect();
            PlanRow {
                item: item.clone(),
                no: i + 1,
                deps,
                view: v.cloned(),
                word: v.map(|v| word_of(v, next == Some(&v.key.task_id), index, key, sprint)),
                waits,
                backed: pairs.is_some(),
            }
        })
        .collect()
}
pub fn plan_rows(
    index: &WorkspaceIndex,
    key: &SprintKey,
    sprint: &Sprint,
    items: &[PlanItem],
    source: PlanSource,
    created: Option<&BTreeMap<String, TaskId>>,
) -> Vec<PlanRow> {
    let source = if source == PlanSource::Infer {
        sprint
            .plan
            .iter()
            .chain(sprint.history.iter().flatten())
            .find(|p| std::ptr::eq::<[PlanItem]>(p.items.as_slice(), items))
            .map_or(PlanSource::Draft, |p| PlanSource::Version(p.version))
    } else {
        source
    };
    let items: Vec<_> = items.iter().map(PlanRowItem::from).collect();
    let pairs = match source {
        PlanSource::Tasks => Some(
            items
                .iter()
                .map(|i| (i.key.clone(), TaskId::from(i.key.as_str())))
                .collect(),
        ),
        PlanSource::Version(v) if Some(v) == sprint.materialized_version => created
            .filter(|ids| !ids.is_empty())
            .cloned()
            .or_else(|| roster_pairs(index, key, sprint, &items)),
        _ => None,
    };
    build_plan_rows(index, key, sprint, items, pairs.as_ref())
}

fn join_numbers(iter: impl IntoIterator<Item = usize>) -> String {
    iter.into_iter()
        .map(|n| n.to_string())
        .collect::<Vec<_>>()
        .join(", ")
}

pub fn plan_caption(items: &[PlanItem], selected: Option<&str>) -> String {
    let order_items: Vec<_> = items.iter().map(PlanRowItem::from).collect();
    let numbers = numbers(items.iter().map(|i| i.key.as_str()));
    let no = |key: &str| numbers.get(key).copied().unwrap_or(0);
    let order = format!(
        "Automatic run order, one at a time: {}.",
        join_numbers(run_order(&order_items).into_iter().map(no))
    );
    let Some(item) = items.iter().find(|i| Some(i.key.as_str()) == selected) else {
        return order;
    };
    let after: Vec<_> = items
        .iter()
        .filter(|i| i.depends_on.contains(&item.key))
        .map(|i| no(&i.key))
        .collect();
    let mut parts = if item.depends_on.is_empty() {
        "starts first".into()
    } else {
        format!(
            "needs {}",
            join_numbers(item.depends_on.iter().map(|d| no(d)))
        )
    };
    if !after.is_empty() {
        parts.push_str(&format!(" and unblocks {}", join_numbers(after)));
    }
    format!("Task {} {parts}. {order}", no(&item.key))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanNode {
    pub key: String,
    pub x: i64,
    pub y: i64,
    pub w: i64,
    pub h: i64,
    pub label: String,
    pub on: bool,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanEdge {
    pub from: String,
    pub to: String,
    pub start: (i64, i64),
    pub end: (i64, i64),
    pub controls: Option<[(i64, i64); 2]>,
    pub on: bool,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanGraph {
    pub nodes: Vec<PlanNode>,
    pub edges: Vec<PlanEdge>,
    pub width: i64,
    pub height: i64,
    pub label: String,
}

pub fn plan_graph(items: &[PlanItem], selected: Option<&str>) -> PlanGraph {
    const W: i64 = 120;
    const H: i64 = 34;
    const COL: i64 = 176;
    const ROW: i64 = 46;
    const PAD: i64 = 12;
    let mut by_key = BTreeMap::new();
    for item in items {
        by_key.entry(item.key.as_str()).or_insert(item);
    }
    fn depth<'a>(
        key: &'a str,
        items: &BTreeMap<&'a str, &'a PlanItem>,
        known: &mut BTreeMap<&'a str, usize>,
        seen: &mut BTreeSet<&'a str>,
    ) -> usize {
        if let Some(&d) = known.get(key) {
            return d;
        }
        if !seen.insert(key) {
            return 0;
        }
        let d = items
            .get(key)
            .and_then(|i| {
                i.depends_on
                    .iter()
                    .map(|d| depth(d, items, known, seen))
                    .max()
            })
            .map_or(0, |d| d + 1);
        seen.remove(key);
        known.insert(key, d);
        d
    }
    let mut columns = Vec::<Vec<&str>>::new();
    let mut known = BTreeMap::new();
    for i in items {
        let d = depth(&i.key, &by_key, &mut known, &mut BTreeSet::new());
        if d >= columns.len() {
            columns.resize_with(d + 1, Vec::new);
        }
        columns[d].push(&i.key);
    }
    let tallest = columns.iter().map(Vec::len).max().unwrap_or(1) as i64;
    let height = tallest * ROW + PAD * 2 - (ROW - H);
    let width = (columns.len() as i64 - 1) * COL + W + PAD * 2;
    let mut at = BTreeMap::new();
    for (c, keys) in columns.iter().enumerate() {
        for (r, k) in keys.iter().enumerate() {
            at.insert(
                *k,
                (
                    PAD + c as i64 * COL,
                    PAD + (tallest - keys.len() as i64) * ROW / 2 + r as i64 * ROW,
                ),
            );
        }
    }
    let mut edges = Vec::new();
    let mut nodes = Vec::new();
    let mut leads = Vec::new();
    let numbers = numbers(items.iter().map(|i| i.key.as_str()));
    for i in items {
        let (x, y) = at[i.key.as_str()];
        let number = numbers[i.key.as_str()];
        let title = item_title(i);
        let short = if title.encode_utf16().count() > 15 {
            let prefix =
                String::from_utf16_lossy(&title.encode_utf16().take(14).collect::<Vec<_>>());
            format!("{}…", prefix.trim_end())
        } else {
            title.into()
        };
        let on = Some(i.key.as_str()) == selected;
        nodes.push(PlanNode {
            key: i.key.clone(),
            x,
            y,
            w: W,
            h: H,
            label: format!("{number} {short}"),
            on,
        });
        for d in &i.depends_on {
            if let Some(&(dx, dy)) = at.get(d.as_str()) {
                let (x1, y1, x2, y2) = (dx + W, dy + H / 2, x, y + H / 2);
                let mid = (x1 + x2) / 2;
                edges.push(PlanEdge {
                    from: d.clone(),
                    to: i.key.clone(),
                    start: (x1, y1),
                    end: (x2, y2),
                    controls: (y1 != y2).then_some([(mid, y1), (mid, y2)]),
                    on: on || Some(d.as_str()) == selected,
                });
            }
        }
        let after: Vec<_> = items
            .iter()
            .filter(|a| a.depends_on.contains(&i.key))
            .map(|a| numbers[a.key.as_str()])
            .collect();
        if !after.is_empty() {
            leads.push(format!("Task {number} leads to {}.", join_numbers(after)));
        }
    }
    PlanGraph {
        nodes,
        edges,
        width,
        height,
        label: if leads.is_empty() {
            "No task depends on another.".into()
        } else {
            leads.join(" ")
        },
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct SummaryRow {
    pub view: Arc<TaskView>,
    pub word: Word,
    pub checks: String,
    pub branch: Option<String>,
}
#[derive(Debug, Clone, PartialEq)]
pub struct SprintSummary {
    pub rows: Vec<SummaryRow>,
    pub plan_rows: Vec<PlanRow>,
    pub counts: BTreeMap<WordGroup, usize>,
}

pub fn sprint_summary(index: &WorkspaceIndex, key: &SprintKey, sprint: &Sprint) -> SprintSummary {
    let views: Vec<_> = sprint
        .task_ids
        .iter()
        .filter_map(|id| member(index, key, id))
        .collect();
    let loaded: BTreeSet<_> = views.iter().map(|v| &v.key.task_id).collect();
    let pairs = loaded
        .iter()
        .map(|&id| (id.to_string(), id.clone()))
        .collect();
    let items = views
        .iter()
        .map(|v| PlanRowItem {
            key: v.key.task_id.to_string(),
            title: v.task.title.clone(),
            description: v.task.description.clone(),
            depends_on: v
                .task
                .dependencies
                .iter()
                .flatten()
                .filter(|d| loaded.contains(d))
                .map(ToString::to_string)
                .collect(),
            acceptance: None,
            complexity: None,
        })
        .collect();
    let plan_rows = build_plan_rows(index, key, sprint, items, Some(&pairs));
    let mut counts = BTreeMap::new();
    let rows = views
        .into_iter()
        .zip(&plan_rows)
        .map(|(v, row)| {
            let word = row.word.clone().expect("loaded summary row has a word");
            *counts.entry(word.group).or_insert(0) += 1;
            let checks = if let Some(r) = result(v) {
                checks_line(&r.checks, false)
            } else if word.group == WordGroup::Blocked && word.text == "Blocked" {
                v.task
                    .dependencies
                    .iter()
                    .flatten()
                    .filter_map(|d| member(index, key, d))
                    .find(|d| !d.dependency_ready(Some(sprint.run_mode)))
                    .map_or_else(
                        || "Waits for a dependency".into(),
                        |d| format!("Waits for {}", d.title()),
                    )
            } else if v.task.status == Some(TaskStatus::Draft) {
                "Not started".into()
            } else {
                "No result yet".into()
            };
            let branch = v.checkout().map(|c| match c {
                Checkout::Main { branch } | Checkout::Worktree { branch, .. } => branch.clone(),
            });
            SummaryRow {
                view: v.clone(),
                word,
                checks,
                branch,
            }
        })
        .collect();
    SprintSummary {
        rows,
        plan_rows,
        counts,
    }
}
pub fn create_label(n: usize, version: u64) -> String {
    format!("Create {} from Plan v{version}", plural(n, "task"))
}

#[derive(Debug, PartialEq, Eq)]
pub struct SprintGap {
    pub title: &'static str,
    pub text: String,
    pub retry: bool,
}
pub fn sprint_gap(index: &WorkspaceIndex, key: &SprintKey, sprint: &Sprint) -> Option<SprintGap> {
    let missing = sprint
        .task_ids
        .iter()
        .filter(|id| member(index, key, id).is_none())
        .count();
    if sprint.planning != SprintPlanning::Created {
        return Some(SprintGap { title:"No tasks yet",text:if sprint.plan.is_some() { "The plan is ready. Create its tasks on the Planning tab; nothing runs until you start them." }
            else { "Tasks appear here once planning proposes them and you create them." }.into(),retry:false });
    }
    if missing > 0 {
        let project = index.summaries.get(&key.project)?;
        let issue = project
            .project
            .issue
            .as_ref()
            .is_some_and(|s| !s.is_empty())
            || project.status.as_ref().is_some_and(|s| s.has_issue());
        return issue.then(|| SprintGap { title:"Task details unavailable",
            text:format!("{missing} of {} could not be loaded. The sprint keeps them, and Retry reads them again without creating anything.",plural(sprint.task_ids.len(),"sprint task")),retry:true });
    }
    sprint.task_ids.is_empty().then(|| SprintGap {
        title: "This sprint has no tasks",
        text: "Add one with New task. It is saved as a draft and starts only when you start it."
            .into(),
        retry: false,
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueueStall {
    pub reason: String,
    pub task_id: Option<TaskId>,
}

fn queue_blocker(sprint: &Sprint, views: &[&Arc<TaskView>]) -> Option<QueueStall> {
    let decided = automatic_queue(sprint);
    if let Some(q) = decided.filter(|q| q.next_actor.is_some()) {
        let retry = q
            .owner_actions
            .as_ref()
            .is_some_and(|a| a.iter().any(|a| a == "retry"));
        return (!retry && (q.next_actor == Some(HoldActor::Owner) || q.task_id.is_some())).then(
            || QueueStall {
                reason: q.reason.clone(),
                task_id: q.task_id.clone(),
            },
        );
    }
    if sprint.run_mode == SprintRunMode::Automatic {
        let q = decided.filter(|q| q.kind != QueueHoldKind::StartRefused)?;
        if q.kind == QueueHoldKind::SettlementBlocked
            && q.needs_owner
            && (q.code == "dependencies_blocked"
                || q.code == "queue_blocked" && q.task_id.is_none()
                || q.task_id.is_some()
                    && !matches!(
                        q.code.as_str(),
                        "queue_blocked"
                            | "automatic_acceptance_blocked"
                            | "outcome_unknown"
                            | "integration_outcome_unknown"
                            | "integration_failed"
                    ))
        {
            return None;
        }
        return Some(QueueStall {
            reason: q.reason.clone(),
            task_id: q.task_id.clone(),
        });
    }
    for v in views {
        let title = v.title();
        let f = v.presentation();
        let status = v.task.status;
        if status == Some(TaskStatus::Done)
            && matches!(f.closed_as, Some(ClosedAs::External | ClosedAs::AsIs))
            || matches!(f.closed_as, Some(ClosedAs::Cancel | ClosedAs::Unconfirmed))
            || f.archive.is_some()
        {
            continue;
        }
        let reason = if f.closed_as.is_some() {
            format!("{title} was closed, so the queue cannot go on")
        } else {
            match status {
                Some(TaskStatus::NeedsYou) => format!("{title} needs you first"),
                Some(TaskStatus::Review) => v
                    .overlay
                    .as_ref()
                    .and_then(|o| o.review.as_ref()?.reason.as_ref())
                    .filter(|s| !s.is_empty())
                    .map_or_else(
                        || format!("Review {title} first"),
                        |reason| format!("{title}: {reason}"),
                    ),
                Some(TaskStatus::Stopping | TaskStatus::Paused) => {
                    format!("{title} is stopped. Resume it first")
                }
                _ => continue,
            }
        };
        return Some(QueueStall {
            reason,
            task_id: Some(v.key.task_id.clone()),
        });
    }
    None
}

pub fn queue_stall(index: &WorkspaceIndex, key: &SprintKey, sprint: &Sprint) -> Option<QueueStall> {
    if sprint.planning != SprintPlanning::Created
        || matches!(
            sprint.queue_state,
            QueueState::Running | QueueState::Complete
        )
    {
        return None;
    }
    let views: Vec<_> = sprint
        .task_ids
        .iter()
        .map(|id| member(index, key, id))
        .collect::<Option<_>>()?;
    if sprint.run_mode != SprintRunMode::Manual {
        return queue_blocker(sprint, &views).filter(|q| q.task_id.is_some());
    }
    let drafts: Vec<_> = views
        .iter()
        .filter(|v| v.task.status == Some(TaskStatus::Draft))
        .collect();
    let ready = |v: &TaskView| {
        v.task.dependencies.as_ref().is_some_and(|deps| {
            deps.iter()
                .all(|id| member(index, key, id).is_some_and(|d| d.dependency_ready(None)))
        })
    };
    let first = drafts.first()?;
    if drafts.iter().any(|v| ready(v)) {
        return None;
    }
    let dep = first
        .task
        .dependencies
        .as_ref()?
        .iter()
        .map(|id| member(index, key, id))
        .find(|d| d.is_none_or(|d| !d.dependency_ready(None)))?;
    Some(if let Some(d) = dep {
        QueueStall {
            reason: format!(
                "{} waits for {} to reach {}",
                first.title(),
                d.title(),
                ready_step(d)
            ),
            task_id: Some(d.key.task_id.clone()),
        }
    } else {
        QueueStall {
            reason: format!("{} waits for a task that is not loaded", first.title()),
            task_id: None,
        }
    })
}
pub const SPRINT_CLOSE_NOTE: &str = "The sprint and its tasks move to the Archive, including tasks that haven’t started. The automatic queue stops. Nothing is discarded.";
pub fn separate_worktrees(sprint: &Sprint) -> bool {
    sprint
        .checkout
        .as_ref()
        .is_some_and(|c| c.kind == CheckoutKind::Worktree && c.shared != Some(true))
}
pub fn sprint_checkout_label(checkout: &SprintCheckout) -> &'static str {
    match (checkout.kind, checkout.shared) {
        (CheckoutKind::Main, _) => "Project folder",
        (CheckoutKind::Worktree, Some(true)) => "One worktree for the whole sprint",
        _ => "Separate worktree per task",
    }
}

pub type ThreadKey = (String, usize);
pub type PlanRowKey = (String, usize);
pub type PlanEdgeKey = ((String, String), usize);

impl SprintView {
    pub fn reconcile_thread(
        &self,
        rows: &mut crate::diff::KeyedRows<ThreadKey, ThreadEntry>,
    ) -> crate::diff::ChangeSet<ThreadKey, ThreadEntry> {
        super::reconcile_occurrences(rows, self.thread.iter().cloned(), |entry| entry.key.clone())
    }
    pub fn reconcile_asks(
        &self,
        rows: &mut crate::diff::KeyedRows<(QuestionId, usize), Question>,
    ) -> crate::diff::ChangeSet<(QuestionId, usize), Question> {
        super::reconcile_occurrences(rows, self.asks.iter().cloned(), |q| q.id.clone())
    }
}

pub fn reconcile_plan_rows(
    rows: &mut crate::diff::KeyedRows<PlanRowKey, PlanRow>,
    next: Vec<PlanRow>,
) -> crate::diff::ChangeSet<PlanRowKey, PlanRow> {
    super::reconcile_occurrences(rows, next, |r| r.item.key.clone())
}

impl SprintSummary {
    pub fn reconcile_rows(
        &self,
        rows: &mut crate::diff::KeyedRows<(TaskKey, usize), SummaryRow>,
    ) -> crate::diff::ChangeSet<(TaskKey, usize), SummaryRow> {
        super::reconcile_occurrences(rows, self.rows.iter().cloned(), |r| r.view.key.clone())
    }
}
impl PlanGraph {
    pub fn reconcile_nodes(
        &self,
        rows: &mut crate::diff::KeyedRows<(String, usize), PlanNode>,
    ) -> crate::diff::ChangeSet<(String, usize), PlanNode> {
        super::reconcile_occurrences(rows, self.nodes.iter().cloned(), |node| node.key.clone())
    }
    pub fn reconcile_edges(
        &self,
        rows: &mut crate::diff::KeyedRows<PlanEdgeKey, PlanEdge>,
    ) -> crate::diff::ChangeSet<PlanEdgeKey, PlanEdge> {
        super::reconcile_occurrences(rows, self.edges.iter().cloned(), |edge| {
            (edge.from.clone(), edge.to.clone())
        })
    }
}

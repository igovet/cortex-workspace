//! The task Conversation as the shell's page shows it: the shared feed
//! (`workspace_client_core::views::conversation`) of the task's current execution,
//! turned into the screen's rows and facts with the webview's words.
//!
//! Sending and answering are not available in the native app yet: the composer and the
//! question card show why instead of acting.
//!
//! The result invariant (DESIGN.md "Result invariant"): while a question waits, the
//! task's result is held and shows only as the folded `Previous result vN, read-only.`
//! line; otherwise it shows as the result card. An unrun or unverified check is never
//! shown as passed: only `passed` checks go to the folded Passed checks.

use super::{client::ClientIndex, home};
use slint::{ModelRc, SharedString, VecModel};
use workspace_client_core::{
    model::{
        Acceptance, Check, CheckKind, CheckOutcome, Question, ResultRecord, TaskPlan, TaskStatus,
        Worker, WorkerStatus,
    },
    store::session_model::{composer_mode, worker_label, worker_state, ComposerMode},
    views::conversation::{clock, clock_ms, conversation_feed, ConversationFeed, FeedEntry},
    views::review,
};
use workspace_slint_ui::{
    CapsuleTone, ConvCheck, ConvItem, ConvItemKind, ConvOption, ConvPlan, ConvPlanChange,
    ConvPlanLink, ConvPlanStep, ConvQuestion, ConvResult, ConvState, ConvTeam, ConvView,
    StatusKind,
};

/// suggest.ts `SUGGEST_HINT`: the composer's placeholder for a live task.
pub const PLACEHOLDER: &str = "Message the coordinator, tag @files, or use /commands and /skills";
/// Why Send is off: the native composer is visual only for now.
pub const SEND_REASON: &str = "Sending from the native app is not available yet.";
/// Why Send answer is off.
pub const ANSWER_REASON: &str = "Answer this question in the Workspace web app for now.";
/// Why the composer's other controls are off.
pub const ATTACH_REASON: &str = "Attaching files is not in the native app yet.";
pub const VOICE_REASON: &str = "Voice input is not in the native app yet.";
pub const ROUTE_REASON: &str = "Choosing the model and effort is not in the native app yet.";
pub const TEAM_REASON: &str = "The worker list is not in the native app yet.";
/// Why the result's actions (Review changes, Ask about result, Return for rework) are off.
pub const RESULT_ACTION_REASON: &str =
    "Reviewing, asking about and returning a result are not in the native app yet.";
/// The composer's route words when the task has no recorded route (the webview's
/// `Unavailable · Unavailable`).
pub const NO_ROUTE: &str = "Unavailable · Unavailable";
/// The status capsule's words while a question waits (session.tsx `liveStatus`).
pub const WAITING: &str = "waiting for your answer";
/// The phone title band's state line while a question waits.
pub const HEADER_WAITING: &str = "Waiting for your answer";
/// What sending does to a task that has a result (composer.tsx `effect`).
pub const REWORK_EFFECT: &str = "Sending reopens this task for rework";
/// review.tsx `ResultScope`: a result whose older criteria were cut.
pub const CRITERIA_PARTIAL: &str = "Some historical criteria could not be included in this view.";
/// The one compact block of a conversation with nothing in it yet.
pub const EMPTY: &str = "Nothing has been said in this task yet.";
/// A task whose work has not started has no conversation to read.
pub const NOT_STARTED: &str = "This task has not started yet.";

/// The rows and the facts of the Conversation page of `task`.
#[derive(Clone, Debug, PartialEq)]
pub struct ConversationModel {
    pub items: Vec<ConvItem>,
    pub view: ConvView,
    /// The task's facts (its overlay with the result) were read (session.tsx
    /// `factsReady`).
    pub facts_ready: bool,
}

fn tone_kind(tone: &str) -> StatusKind {
    match tone {
        "st-run" => StatusKind::Running,
        "st-warn" => StatusKind::Warning,
        "st-bad" => StatusKind::Danger,
        "st-ok" => StatusKind::Okay,
        _ => StatusKind::Idle,
    }
}

fn steps_word(count: usize) -> String {
    if count == 1 {
        "1 step".into()
    } else {
        format!("{count} steps")
    }
}

/// composer-status.tsx `stateWords`: state words after the one who, the first letter
/// lowered unless the words start with an acronym.
pub fn state_words(text: &str) -> String {
    let mut chars = text.chars();
    match (chars.next(), chars.next()) {
        (Some(first), Some(second)) if first.is_uppercase() && second.is_lowercase() => {
            first.to_lowercase().chain(text.chars().skip(1)).collect()
        }
        _ => text.into(),
    }
}

fn worker_item(key: &str, worker: &Worker) -> ConvItem {
    let face = worker_state(worker);
    ConvItem {
        key: key.into(),
        kind: ConvItemKind::Worker,
        text: worker_label(worker).into(),
        detail: worker.goal.as_str().into(),
        meta: worker.now.clone().unwrap_or_default().into(),
        status: tone_kind(face.tone),
        status_label: face.label.into(),
        working: face.spin,
        ..ConvItem::default()
    }
}

/// The feed rows, without motion (the page's list model adds it). A coordinator
/// message carries its recorded clock time; the newest one keeps its Copy shown.
pub fn items(feed: &ConversationFeed) -> Vec<ConvItem> {
    let latest = feed
        .entries
        .iter()
        .rposition(|entry| matches!(entry, FeedEntry::Coordinator { .. }));
    feed.entries
        .iter()
        .enumerate()
        .map(|(index, entry)| match entry {
            FeedEntry::Owner { key, text } => ConvItem {
                key: key.as_str().into(),
                kind: ConvItemKind::Owner,
                text: text.as_str().into(),
                ..ConvItem::default()
            },
            FeedEntry::Coordinator { key, text, at } => ConvItem {
                key: key.as_str().into(),
                kind: ConvItemKind::Coordinator,
                text: text.as_str().into(),
                time: at.as_deref().and_then(clock).unwrap_or_default().into(),
                latest: latest == Some(index),
                ..ConvItem::default()
            },
            FeedEntry::Steps { key, count, last } => ConvItem {
                key: key.as_str().into(),
                kind: ConvItemKind::Steps,
                text: steps_word(*count).into(),
                detail: last.as_str().into(),
                ..ConvItem::default()
            },
            FeedEntry::Worker { key, worker } => worker_item(key, worker),
        })
        .collect()
}

/// copy.ts `humanRole`: a worker role as a name (`code-reviewer` -> `Code reviewer`).
fn human_role(role: &str) -> String {
    let words = role.replace(['-', '_'], " ");
    let mut chars = words.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => words,
    }
}

/// questions.tsx `questionSource`: who asks, by the question's recorded source.
pub fn question_source(question: &Question) -> String {
    match question.from.trim() {
        "" | "unknown" => "Question · author unavailable".into(),
        "runtime" => "System question".into(),
        "coordinator" => "Question from the coordinator".into(),
        role => format!(
            "Question from {}",
            human_role(role.strip_prefix("worker-").unwrap_or(role))
        ),
    }
}

fn question_card(question: &Question, open: usize, now: i64) -> ConvQuestion {
    let options: Vec<ConvOption> = question
        .options
        .iter()
        .map(|option| ConvOption {
            label: option.label.as_str().into(),
            sub: option.sub.clone().unwrap_or_default().into(),
            recommended: option.recommended == Some(true),
        })
        .collect();
    ConvQuestion {
        present: true,
        key: question.id.as_str().into(),
        from: question_source(question).into(),
        waiting: home::waiting(question.at, true, now).into(),
        count: if open > 1 {
            format!("1 of {open}").into()
        } else {
            SharedString::new()
        },
        text: question.text.as_str().into(),
        description: question.description.clone().unwrap_or_default().into(),
        options: ModelRc::new(VecModel::from(options)),
        send_reason: ANSWER_REASON.into(),
    }
}

/// A check's tone, word and mark (review.tsx `OUTCOME_WORD`, worker.tsx `CHECK_ICON`):
/// only a passed check has the okay tone; not run and unverified are faint.
fn outcome(outcome: CheckOutcome) -> (StatusKind, &'static str, &'static str) {
    match outcome {
        CheckOutcome::Passed => (StatusKind::Okay, "Passed", "check-circle"),
        CheckOutcome::Failed => (StatusKind::Danger, "Failed", "x-circle"),
        CheckOutcome::NotRun => (StatusKind::Idle, "Not run", "circle"),
        CheckOutcome::Unverified => (StatusKind::Idle, "Unverified", "help"),
    }
}

/// review.tsx `sourceLabel`: who recorded a check's outcome.
fn source_label(check: &Check) -> &'static str {
    match check.source.as_deref() {
        Some("runtime") => "Recorded by runtime",
        Some("worker") => "Reported by worker",
        _ => "Not attributed",
    }
}

/// One check row (review.tsx `Checks`): its detail with the recorded technical reason
/// (`Could not check: …`, `Not run: …` for a policy), the outcome and its source at the
/// end (only the source for a passed check), and its command and output.
fn check_row(check: &Check) -> ConvCheck {
    let (status, word, icon) = outcome(check.outcome);
    let mut detail = check.detail.clone();
    if let Some(reason) = check
        .technical_reason
        .as_deref()
        .filter(|reason| !reason.trim().is_empty())
    {
        if !detail.is_empty() {
            detail.push(' ');
        }
        detail.push_str(if check.kind == Some(CheckKind::Policy) {
            "Not run: "
        } else {
            "Could not check: "
        });
        detail.push_str(reason);
    }
    let end = if check.outcome == CheckOutcome::Passed {
        source_label(check).to_owned()
    } else {
        format!("{word}, {}", source_label(check).to_lowercase())
    };
    ConvCheck {
        name: check.name.as_str().into(),
        status,
        outcome: word.into(),
        icon: icon.into(),
        detail: detail.into(),
        end: end.into(),
        command: check
            .command
            .as_ref()
            .map(|argv| argv.join(" "))
            .unwrap_or_default()
            .into(),
        output: check.output.clone().unwrap_or_default().into(),
    }
}

/// review.tsx `ResultScope`: a criterion's state words.
fn criterion_state(status: &str) -> &str {
    match status {
        "reported_done" => "Reported done",
        "open" => "Still open or unassessed",
        "owner_closed" => "Closed as is by owner, unfinished",
        other => other,
    }
}

/// review.tsx `rv-result-meta`: when the result was made and how it was accepted, or
/// `Runtime result` while it is not accepted.
fn result_meta(result: &ResultRecord, acceptance: Option<&Acceptance>) -> String {
    let mut meta = result
        .at
        .and_then(clock_ms)
        .map(|at| format!("{at}, "))
        .unwrap_or_default();
    match acceptance {
        Some(acceptance) => {
            meta.push_str("accepted ");
            meta.push_str(if acceptance.automatic == Some(true) {
                "automatically"
            } else {
                "by you"
            });
            if let Some(at) = acceptance.at.and_then(clock_ms) {
                meta.push(' ');
                meta.push_str(&at);
            }
        }
        None => meta.push_str("Runtime result"),
    }
    let mut chars = meta.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => meta,
    }
}

/// The result as the page shows it: held (`held`, a decision waits) as the folded
/// previous result, else the card with its scope (open criteria, remaining checks and
/// limitations, the reported and closed criteria), the checks that did not pass
/// (failed first) and the passed ones.
fn result_card(result: &ResultRecord, held: bool, acceptance: Option<&Acceptance>) -> ConvResult {
    let mut open: Vec<_> = result
        .checks
        .iter()
        .filter(|c| c.outcome != CheckOutcome::Passed)
        .collect();
    open.sort_by_key(|c| c.outcome != CheckOutcome::Failed);
    let open: Vec<ConvCheck> = open.into_iter().map(check_row).collect();
    let passed: Vec<ConvCheck> = result
        .checks
        .iter()
        .filter(|c| c.outcome == CheckOutcome::Passed)
        .map(check_row)
        .collect();
    let criterion = |c: &workspace_client_core::model::ResultCriterion| ConvCheck {
        name: c.statement.as_str().into(),
        detail: c.evidence.clone().unwrap_or_default().into(),
        end: criterion_state(&c.status).into(),
        outcome: criterion_state(&c.status).into(),
        ..ConvCheck::default()
    };
    let criteria = result.criteria.as_deref().unwrap_or_default();
    let open_criteria: Vec<ConvCheck> = criteria
        .iter()
        .filter(|c| c.status == "open")
        .map(criterion)
        .collect();
    let closed_criteria: Vec<ConvCheck> = criteria
        .iter()
        .filter(|c| c.status != "open")
        .map(criterion)
        .collect();
    let remaining: Vec<ConvCheck> = result
        .open_checks
        .as_deref()
        .unwrap_or_default()
        .iter()
        .map(|c| ConvCheck {
            name: c.name.as_str().into(),
            detail: c.detail.clone().unwrap_or_default().into(),
            ..ConvCheck::default()
        })
        .collect();
    ConvResult {
        present: true,
        previous: held,
        fold: format!("Previous result v{}, read-only.", result.version).into(),
        meta: result_meta(result, acceptance).into(),
        heading: format!("Result v{}", result.version).into(),
        summary: result.summary.as_str().into(),
        open_criteria: ModelRc::new(VecModel::from(open_criteria)),
        remaining: ModelRc::new(VecModel::from(remaining)),
        closed_criteria: ModelRc::new(VecModel::from(closed_criteria)),
        partial_note: if result.criteria_partial == Some(true) {
            CRITERIA_PARTIAL.into()
        } else {
            SharedString::new()
        },
        open_checks: ModelRc::new(VecModel::from(open)),
        passed_checks: ModelRc::new(VecModel::from(passed)),
        action_reason: RESULT_ACTION_REASON.into(),
    }
}

fn plan_view(plan: &TaskPlan, workers: &[&Worker], summary: &TaskPlan) -> ConvPlan {
    if let (Some(done), Some(total)) = (plan.done, plan.total) {
        return ConvPlan {
            count: format!("{done}/{total}").into(),
            progress: format!("{done} of {total} done").into(),
            ..ConvPlan::default()
        };
    }
    let numbers: std::collections::HashMap<_, _> = plan
        .nodes
        .iter()
        .enumerate()
        .map(|(index, step)| (step.id.as_str(), index + 1))
        .collect();
    let links = |ids: &[String], current_only: bool| {
        let items: Vec<_> = ids
            .iter()
            .filter_map(|id| match numbers.get(id.as_str()) {
                Some(number) => Some(ConvPlanLink {
                    id: id.as_str().into(),
                    label: format!("Step {number}").into(),
                }),
                None if current_only => None,
                None => Some(ConvPlanLink {
                    id: SharedString::new(),
                    label: id.as_str().into(),
                }),
            })
            .collect();
        ModelRc::new(VecModel::from(items))
    };
    let mut followups = std::collections::HashMap::<&str, Vec<String>>::new();
    for step in &plan.nodes {
        for source in &step.repair_of {
            followups.entry(source).or_default().push(step.id.clone());
        }
    }
    let mut done = 0;
    let steps: Vec<_> = plan
        .nodes
        .iter()
        .enumerate()
        .map(|(index, step)| {
            let worker = step
                .worker_id
                .as_ref()
                .and_then(|id| workers.iter().copied().find(|w| w.id == *id));
            let result = step
                .worker_id
                .as_ref()
                .and_then(|id| summary.results.get(id.as_str()))
                .filter(|result| step.report_id.is_none() || result.report_id == step.report_id);
            let completed = step
                .completed
                .unwrap_or_else(|| worker.is_some_and(|w| w.status == WorkerStatus::Completed));
            let (status, tone) = if completed {
                done += 1;
                ("Done".to_owned(), StatusKind::Okay)
            } else if let Some(worker) = worker {
                let face = worker_state(worker);
                let label = match (worker.status, &worker.waits_for) {
                    (_, Some(wait)) => format!("Waiting for {wait}"),
                    (WorkerStatus::Working, _) => "Running".to_owned(),
                    (WorkerStatus::Pending | WorkerStatus::NotStarted, _) => "Pending".to_owned(),
                    (WorkerStatus::Completed, _) => "Awaiting acceptance".to_owned(),
                    _ => face.label,
                };
                let tone = if worker.status == WorkerStatus::Completed {
                    StatusKind::Idle
                } else {
                    tone_kind(face.tone)
                };
                (label, tone)
            } else {
                ("Pending".to_owned(), StatusKind::Idle)
            };
            ConvPlanStep {
                id: step.id.as_str().into(),
                label: format!("Step {}", index + 1).into(),
                title: step.title.as_str().into(),
                role: step
                    .role_label
                    .clone()
                    .unwrap_or_else(|| human_role(&step.who))
                    .into(),
                status: status.into(),
                tone,
                scope: step.scope.join("\n").into(),
                dependencies: links(&step.dependencies, false),
                repairs: links(&step.repair_of, false),
                followups: links(
                    followups
                        .get(step.id.as_str())
                        .map(Vec::as_slice)
                        .unwrap_or_default(),
                    true,
                ),
                reason: step.reason.as_deref().unwrap_or_default().into(),
                result: result
                    .map(|r| r.summary.as_str())
                    .unwrap_or_default()
                    .into(),
                report: step
                    .report_id
                    .as_deref()
                    .or_else(|| result?.report_id.as_deref())
                    .filter(|id| {
                        id.strip_prefix("r_").is_some_and(|hex| {
                            hex.len() == 12
                                && hex
                                    .bytes()
                                    .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
                        })
                    })
                    .unwrap_or_default()
                    .into(),
            }
        })
        .collect();
    let history: Vec<_> = plan
        .history
        .iter()
        .map(|change| ConvPlanChange {
            reason: change.reason.as_str().into(),
            removed: change.removed.join("\n").into(),
            added: links(&change.added, true),
        })
        .collect();
    let total = steps.len();
    ConvPlan {
        count: format!("{done}/{total}").into(),
        progress: format!("{done} of {total} done").into(),
        steps: ModelRc::new(VecModel::from(steps)),
        history: ModelRc::new(VecModel::from(history)),
        wait: SharedString::new(),
        more: plan.history_cursor.is_some(),
        failed: false,
        epoch: SharedString::new(),
    }
}

fn finished(worker: &Worker) -> bool {
    matches!(
        worker.status,
        WorkerStatus::Completed | WorkerStatus::Failed | WorkerStatus::Cancelled
    )
}

/// The team counter (session.tsx `teamCount`): while work goes on, how many work of
/// how many; once all have ended, how many finished, failed and were cancelled.
fn team_count(workers: &[&Worker]) -> String {
    if workers.is_empty() {
        return String::new();
    }
    if workers.iter().any(|w| !finished(w)) {
        let working = workers
            .iter()
            .filter(|w| w.status == WorkerStatus::Working)
            .count();
        return format!("{working} of {}", workers.len());
    }
    let count = |status: WorkerStatus| workers.iter().filter(|w| w.status == status).count();
    [
        (count(WorkerStatus::Completed), "finished"),
        (count(WorkerStatus::Failed), "failed"),
        (count(WorkerStatus::Cancelled), "cancelled"),
    ]
    .into_iter()
    .filter(|(n, _)| *n > 0)
    .map(|(n, word)| format!("{n} {word}"))
    .collect::<Vec<_>>()
    .join(", ")
}

/// The status capsule above the chat input (session.tsx `TeamBar` `liveStatus`): while
/// a question waits, the coordinator waiting for the answer; else the lead worker while
/// it is at work (the one waiting for the owner, else the one working, else the
/// latest); else the coordinator's own state; else the lead worker's last state. The
/// team counter follows.
fn capsule(
    workers: &[&Worker],
    question: bool,
    status: Option<TaskStatus>,
    authoring: bool,
) -> ConvTeam {
    let lead = workers
        .iter()
        .find(|w| w.status == WorkerStatus::WaitingYou)
        .or_else(|| workers.iter().find(|w| w.status == WorkerStatus::Working))
        .or_else(|| workers.iter().find(|w| !finished(w)))
        .or_else(|| workers.last())
        .copied();
    let coordinator = "Coordinator".to_owned();
    let line: Option<(CapsuleTone, String, String)> = if question {
        Some((CapsuleTone::Waiting, coordinator, WAITING.into()))
    } else if let Some(worker) = lead.filter(|w| !finished(w)) {
        let face = worker_state(worker);
        let tone = if worker.status == WorkerStatus::WaitingYou {
            CapsuleTone::Waiting
        } else {
            match face.tone {
                "st-run" => CapsuleTone::Working,
                "st-bad" => CapsuleTone::Error,
                "st-warn" => CapsuleTone::Waiting,
                _ if worker.status == WorkerStatus::Paused => CapsuleTone::Paused,
                _ if face.spin => CapsuleTone::Working,
                _ => CapsuleTone::Idle,
            }
        };
        let what = if worker.status == WorkerStatus::WaitingYou {
            "waiting for you".into()
        } else {
            state_words(&face.label)
        };
        Some((tone, worker_label(worker), what))
    } else if authoring {
        Some((
            CapsuleTone::Waiting,
            coordinator,
            "deciding the next step".into(),
        ))
    } else {
        match status {
            Some(TaskStatus::Paused) => Some((
                CapsuleTone::Paused,
                "Paused".into(),
                format!(
                    "last step: {}",
                    lead.map(worker_label)
                        .unwrap_or_else(|| coordinator.clone())
                ),
            )),
            Some(TaskStatus::Working) => {
                Some((CapsuleTone::Working, coordinator, "working".into()))
            }
            Some(TaskStatus::Stopping) => {
                Some((CapsuleTone::Working, coordinator, "stopping".into()))
            }
            Some(TaskStatus::NeedsYou) => {
                Some((CapsuleTone::Waiting, coordinator, "needs you".into()))
            }
            _ => lead.map(|worker| {
                (
                    CapsuleTone::Idle,
                    worker_label(worker),
                    state_words(&worker_state(worker).label),
                )
            }),
        }
    };
    let count = team_count(workers);
    if line.is_none() && count.is_empty() {
        return ConvTeam::default();
    }
    let (tone, who, what) = line.unwrap_or((CapsuleTone::Idle, String::new(), String::new()));
    ConvTeam {
        present: true,
        tone,
        who: who.into(),
        what: what.into(),
        count: count.into(),
        count_reason: TEAM_REASON.into(),
    }
}

/// The phone title band's state line: a waiting question, else the coordinator
/// deciding the next step, else the task's live state; and whether it is in the accent.
fn header_status(
    question: bool,
    authoring: bool,
    status: Option<TaskStatus>,
) -> (&'static str, bool) {
    match status {
        _ if question => (HEADER_WAITING, true),
        _ if authoring => ("The coordinator is deciding the next step", true),
        Some(TaskStatus::Working) => ("Working", false),
        Some(TaskStatus::NeedsYou) => ("Needs you", true),
        Some(TaskStatus::Stopping) => ("Stopping", false),
        Some(TaskStatus::Paused) => ("Paused", false),
        _ => ("", false),
    }
}

fn composer_note(client: &ClientIndex, task: &str) -> String {
    client
        .task(task)
        .and_then(|view| view.task.settings.as_ref())
        .map(|settings| format!("{} · {}", settings.model, settings.effort))
        .unwrap_or_default()
}

/// The Conversation page of `task` (a task id of the shell's machine). `open_serial`
/// is passed through to the page (it changes when another conversation is shown);
/// `now` (epoch milliseconds) dates how long the open question has waited.
pub fn conversation(
    client: &ClientIndex,
    task: &str,
    open_serial: i32,
    now: i64,
) -> ConversationModel {
    let note = composer_note(client, task);
    let mut view = ConvView {
        placeholder: PLACEHOLDER.into(),
        send_reason: SEND_REASON.into(),
        attach_reason: ATTACH_REASON.into(),
        voice_reason: VOICE_REASON.into(),
        route_reason: ROUTE_REASON.into(),
        route_label: if note.is_empty() {
            NO_ROUTE.into()
        } else {
            note.as_str().into()
        },
        composer_note: note.into(),
        open_serial,
        ..ConvView::default()
    };
    let task_view = client.task(task);
    let Some(execution) = client.execution_of(task) else {
        // Not read yet, or not started: say which.
        view.state = if task_view.is_some() {
            ConvState::Empty
        } else {
            ConvState::Loading
        };
        view.empty_message = NOT_STARTED.into();
        return ConversationModel {
            items: Vec::new(),
            view,
            facts_ready: false,
        };
    };
    let Some(read) = client.conversation(&execution).filter(|c| c.read) else {
        view.state = ConvState::Loading;
        return ConversationModel {
            items: Vec::new(),
            view,
            facts_ready: false,
        };
    };
    let rows: Vec<_> = read.rows.iter().map(|(_, row)| row.clone()).collect();
    let result = task_view.and_then(|view| view.overlay.as_ref()?.result.as_ref());
    let authoring = task_view
        .and_then(|view| view.task.projection.as_ref())
        .is_some_and(|p| {
            p.warnings
                .iter()
                .any(|w| w == "owner_question_authoring_pending")
        });
    let session = task_view
        .zip(read.session.as_deref())
        .map(|(view, session)| view.display_session(session));
    let feed = conversation_feed(&rows, session.as_deref(), result);
    let workers: Vec<&Worker> = session
        .iter()
        .flat_map(|session| session.workers.iter())
        .collect();
    if let Some(plan) = session
        .as_deref()
        .and_then(|s| s.plan.as_ref())
        .filter(|plan| !plan.nodes.is_empty() || plan.total.is_some())
    {
        view.plan = plan_view(read.plan_detail.as_ref().unwrap_or(plan), &workers, plan);
        view.plan.failed = read.plan_failed;
        view.plan.epoch = format!("{}:{}", execution.execution_id, read.plan_epoch).into();
        view.plan.wait = task_view
            .and_then(|t| t.resource_wait.as_deref())
            .unwrap_or_default()
            .into();
    }
    view.state = if feed.is_empty() {
        ConvState::Empty
    } else {
        ConvState::Ready
    };
    view.empty_message = EMPTY.into();
    if let Some(question) = &feed.question {
        view.question = question_card(question, feed.open_questions, now);
    }
    if let Some(result) = &feed.result {
        // review.tsx `rv-result-meta` reads the task's acceptance (the overlay's).
        let acceptance = task_view.and_then(|view| review::acceptance(view));
        view.result = result_card(result, feed.question.is_some(), acceptance);
        if feed.question.is_none() {
            view.effect = REWORK_EFFECT.into();
        }
    }
    let status = task_view.and_then(|view| {
        view.overlay
            .as_ref()
            .and_then(|o| o.status)
            .or(view.task.status)
    });
    view.team = capsule(
        &workers,
        feed.question.is_some(),
        status,
        authoring && feed.question.is_none(),
    );
    // session.tsx `ConversationStatus`: a live task keeps its status slot.
    view.status_slot = task_view.is_some_and(|view| composer_mode(view) == ComposerMode::Live);
    let (header, warn) = header_status(feed.question.is_some(), authoring, status);
    view.header_status = header.into();
    view.header_warn = warn;
    ConversationModel {
        items: items(&feed),
        view,
        facts_ready: task_view.is_some_and(|view| view.overlay.is_some()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shell::seed;
    use slint::Model;
    use workspace_client_core::{bootstrap::Event, diff::KeyedRows, store::StoreChanges};

    #[test]
    fn continuous_plan_keeps_finished_reports_and_links_only_visible_changes() {
        let plan: TaskPlan = serde_json::from_value(serde_json::json!({
            "nodes": [
                {"id":"check", "title":"Review", "who":"reviewer", "completed":true, "reportId":"r_0123456789ab"},
                {"id":"fix", "title":"Repair", "who":"worker", "repairOf":["check"], "reason":"Finding", "workerId":"w"},
                {"id":"again", "title":"Recheck", "who":"reviewer", "dependencies":["fix"], "workerId":"pending"}
            ],
            "history":[{"reason":"Finding", "removed":["Old work"], "added":["fix","gone"]}]
        })).unwrap();
        let working = Worker {
            id: "w".into(),
            role: "worker".into(),
            status: WorkerStatus::Working,
            goal: "Repair".into(),
            runtime_attempt_id: None,
            role_label: None,
            now: None,
            waits_for: None,
            result: None,
        };
        let waiting = Worker {
            id: "pending".into(),
            status: WorkerStatus::Pending,
            waits_for: Some("a prerequisite".into()),
            ..working.clone()
        };
        let view = plan_view(&plan, &[&working, &waiting], &plan);
        assert_eq!(view.progress, "1 of 3 done");
        assert_eq!(view.steps.row_data(0).unwrap().report, "r_0123456789ab");
        let fix = view.steps.row_data(1).unwrap();
        assert_eq!(fix.status, "Running");
        assert_eq!(
            view.steps
                .row_data(0)
                .unwrap()
                .followups
                .row_data(0)
                .unwrap()
                .id,
            "fix"
        );
        assert_eq!(fix.repairs.row_data(0).unwrap().label, "Step 1");
        assert_eq!(fix.reason, "Finding");
        let check = view.steps.row_data(2).unwrap();
        assert_eq!(check.status, "Waiting for a prerequisite");
        assert_eq!(check.dependencies.row_data(0).unwrap().id, "fix");
        let history = view.history.row_data(0).unwrap();
        assert_eq!(history.removed, "Old work");
        assert_eq!(history.added.row_count(), 1);
        assert_eq!(history.added.row_data(0).unwrap().label, "Step 2");
    }

    fn client(seed: &seed::Seed) -> ClientIndex {
        let mut client = ClientIndex::new("local", None);
        for event in seed.events() {
            client.accept(&event);
        }
        client
    }

    #[test]
    fn the_seeded_conversation_lists_messages_steps_and_workers_in_order() {
        let model = conversation(&client(&seed::demo()), "t3", 1, 0);
        assert_eq!(model.view.state, ConvState::Ready);
        let rows: Vec<(ConvItemKind, String)> = model
            .items
            .iter()
            .map(|item| (item.kind, item.text.to_string()))
            .collect();
        assert_eq!(
            rows,
            [
                (ConvItemKind::Owner, "Add an archived flag to tasks and keep old rows readable by both readers.".into()),
                (ConvItemKind::Coordinator, "I will check the current schema and its migrations first, then propose the change.".into()),
                (ConvItemKind::Steps, "3 steps".into()),
                (ConvItemKind::Coordinator, "The tasks table has two readers. Before the migration is written I need one decision from you.".into()),
                (ConvItemKind::Worker, "Explorer".into()),
                (ConvItemKind::Worker, "Implementer".into()),
            ]
        );
        assert_eq!(
            model.items[2].detail,
            "Read crates/store/migrations/0012_tasks.sql"
        );
        let implementer = &model.items[5];
        assert_eq!(implementer.status_label, "Waiting for you");
        assert_eq!(implementer.status, StatusKind::Warning);
        assert_eq!(implementer.meta, "Waiting for the schema decision");
        assert_eq!(model.items[4].status_label, "Finished");
        assert_eq!(model.items[4].status, StatusKind::Okay);
        // `.conversation-author`: each coordinator message carries its recorded clock
        // time; only the newest keeps its Copy shown.
        let replies: Vec<_> = model
            .items
            .iter()
            .filter(|item| item.kind == ConvItemKind::Coordinator)
            .collect();
        assert!(replies.iter().all(|item| item.time.len() == 5));
        assert_eq!(
            replies.iter().map(|item| item.latest).collect::<Vec<_>>(),
            [false, true]
        );
        assert!(!model.items[0].latest);
    }

    #[test]
    fn the_open_question_and_the_current_result_close_the_feed() {
        let hour = 3_600_000;
        let model = conversation(&client(&seed::demo()), "t3", 1, 0);
        let question = &model.view.question;
        assert!(question.present);
        assert_eq!(question.from, "Question from the coordinator");
        assert_eq!(question.count, "");
        let options: Vec<_> = question
            .options
            .iter()
            .map(|o| (o.label.to_string(), o.recommended))
            .collect();
        assert_eq!(options[0], ("Keep them in the tasks table".into(), true));
        assert_eq!(options.len(), 3);
        // The result invariant: with a question waiting, the result is held and folded.
        let result = &model.view.result;
        assert!(result.present && result.previous);
        assert_eq!(result.fold, "Previous result v1, read-only.");
        assert_eq!(result.heading, "Result v1");
        let open: Vec<_> = result
            .open_checks
            .iter()
            .map(|c| (c.name.to_string(), c.outcome.to_string(), c.status))
            .collect();
        assert_eq!(
            open,
            [(
                "Store tests".to_string(),
                "Not run".to_string(),
                StatusKind::Idle
            )]
        );
        let passed: Vec<_> = result
            .passed_checks
            .iter()
            .map(|c| (c.name.to_string(), c.status))
            .collect();
        assert_eq!(
            passed,
            [("Schema readers mapped".to_string(), StatusKind::Okay)]
        );
        // The capsule says the coordinator waits for the answer, with the team counter;
        // sending while the question waits says nothing about rework.
        let team = &model.view.team;
        assert!(team.present);
        assert_eq!(
            (team.tone, team.who.as_str(), team.what.as_str()),
            (CapsuleTone::Waiting, "Coordinator", WAITING)
        );
        assert_eq!(team.count, "0 of 2");
        assert_eq!(model.view.effect, "");
        // A live task keeps its 48 px status slot above the question.
        assert!(model.view.status_slot);
        assert_eq!(model.view.placeholder, PLACEHOLDER);
        assert_eq!(model.view.send_reason, SEND_REASON);
        assert_eq!(model.view.route_label, NO_ROUTE);
        // How long it has waited, said as Needs you says it (`waiting 5h`).
        assert_eq!(home::waiting(Some(0), true, 5 * hour), "waiting 5h");
    }

    #[test]
    fn a_question_says_who_asked_it_as_the_webview_does() {
        let mut question: Question = serde_json::from_value(serde_json::json!({
            "id": "q", "from": "", "text": "Which?", "options": [], "withdrawn": false
        }))
        .unwrap();
        assert_eq!(question_source(&question), "Question · author unavailable");
        question.from = "unknown".into();
        assert_eq!(question_source(&question), "Question · author unavailable");
        question.from = "runtime".into();
        assert_eq!(question_source(&question), "System question");
        question.from = "coordinator".into();
        assert_eq!(question_source(&question), "Question from the coordinator");
        question.from = "worker-code-reviewer".into();
        assert_eq!(question_source(&question), "Question from Code reviewer");
        question.from = "devops-engineer".into();
        assert_eq!(question_source(&question), "Question from Devops engineer");
        assert_eq!(state_words("Finished"), "finished");
        assert_eq!(state_words("CI failed"), "CI failed");
    }

    fn check(name: &str, outcome: CheckOutcome) -> Check {
        Check {
            name: name.into(),
            kind: None,
            outcome,
            detail: String::new(),
            blocking: None,
            receipt: None,
            running: None,
            technical_reason: None,
            source: None,
            command: None,
            output: None,
        }
    }

    fn record(checks: Vec<Check>) -> ResultRecord {
        ResultRecord {
            version: 2,
            kind: None,
            source_version: None,
            warnings: None,
            at: None,
            digest: "d".into(),
            summary: "Done.".into(),
            checks,
            acceptance_available: None,
            automatic_ready: None,
            criteria: None,
            open_checks: None,
            criteria_partial: None,
        }
    }

    #[test]
    fn without_a_waiting_question_the_result_is_the_card_and_an_unrun_check_never_passes() {
        let result = record(
            [
                ("Lint", CheckOutcome::Passed),
                ("Store tests", CheckOutcome::NotRun),
                ("Build", CheckOutcome::Failed),
                ("Device run", CheckOutcome::Unverified),
            ]
            .into_iter()
            .map(|(name, outcome)| check(name, outcome))
            .collect(),
        );
        let card = result_card(&result, false, None);
        assert!(card.present && !card.previous);
        assert_eq!(card.meta, "Runtime result");
        assert_eq!(card.action_reason, RESULT_ACTION_REASON);
        let open: Vec<_> = card
            .open_checks
            .iter()
            .map(|c| {
                (
                    c.name.to_string(),
                    c.outcome.to_string(),
                    c.icon.to_string(),
                )
            })
            .collect();
        assert_eq!(
            open,
            [
                ("Build".into(), "Failed".into(), "x-circle".into()),
                ("Store tests".into(), "Not run".into(), "circle".into()),
                ("Device run".into(), "Unverified".into(), "help".into()),
            ]
        );
        assert!(card
            .open_checks
            .iter()
            .all(|c| c.status != StatusKind::Okay));
        let passed: Vec<_> = card
            .passed_checks
            .iter()
            .map(|c| c.name.to_string())
            .collect();
        assert_eq!(passed, ["Lint"]);
        assert_eq!(
            card.passed_checks.row_data(0).unwrap().end,
            "Not attributed"
        );
    }

    #[test]
    fn the_result_card_carries_its_scope_acceptance_and_why_a_check_did_not_run() {
        let mut fixture = check("synthetic-fixture", CheckOutcome::NotRun);
        fixture.detail = "native_verification_sandbox_unavailable".into();
        fixture.technical_reason = Some("native_verification_sandbox_unavailable".into());
        fixture.source = Some("runtime".into());
        fixture.command = Some(vec!["cargo".into(), "test".into()]);
        let mut result = record(vec![fixture]);
        result.criteria = Some(
            serde_json::from_value(serde_json::json!([
                {"id": "a", "statement": "Measure iOS devices.", "status": "open"},
                {"id": "b", "statement": "Build 47 on one iPhone.", "status": "reported_done", "evidence": "Ran it."}
            ]))
            .unwrap(),
        );
        result.open_checks = Some(
            serde_json::from_value(serde_json::json!([
                {"name": "Android speed", "detail": "Android device unavailable."},
                {"name": "iOS speed"}
            ]))
            .unwrap(),
        );
        let acceptance: Acceptance = serde_json::from_value(serde_json::json!({
            "version": "1", "digest": "d", "automatic": true
        }))
        .unwrap();
        let card = result_card(&result, false, Some(&acceptance));
        assert_eq!(card.meta, "Accepted automatically");
        let rows = |model: &ModelRc<ConvCheck>| -> Vec<(String, String, String)> {
            model
                .iter()
                .map(|c| (c.name.to_string(), c.detail.to_string(), c.end.to_string()))
                .collect()
        };
        assert_eq!(
            rows(&card.open_criteria),
            [(
                "Measure iOS devices.".into(),
                String::new(),
                "Still open or unassessed".into()
            )]
        );
        assert_eq!(
            rows(&card.closed_criteria),
            [(
                "Build 47 on one iPhone.".into(),
                "Ran it.".into(),
                "Reported done".into()
            )]
        );
        assert_eq!(
            rows(&card.remaining),
            [
                (
                    "Android speed".into(),
                    "Android device unavailable.".into(),
                    String::new()
                ),
                ("iOS speed".into(), String::new(), String::new()),
            ]
        );
        let not_run = card.open_checks.row_data(0).unwrap();
        assert_eq!(
            not_run.detail,
            "native_verification_sandbox_unavailable Could not check: native_verification_sandbox_unavailable"
        );
        assert_eq!(not_run.end, "Not run, recorded by runtime");
        assert_eq!(not_run.command, "cargo test");
        assert_eq!(card.partial_note, "");
        let by_you: Acceptance = serde_json::from_value(serde_json::json!({
            "version": 1, "digest": "d"
        }))
        .unwrap();
        assert_eq!(
            result_card(&result, false, Some(&by_you)).meta,
            "Accepted by you"
        );
    }

    #[test]
    fn the_capsule_names_the_coordinator_or_the_lead_worker() {
        let worker = |id: &str, status: WorkerStatus| -> Worker {
            serde_json::from_value(serde_json::json!({
                "id": id, "role": "developer", "status": status, "goal": "Build it"
            }))
            .unwrap()
        };
        let done = worker("w1", WorkerStatus::Completed);
        let finished_team = capsule(&[&done], false, Some(TaskStatus::Done), false);
        assert_eq!(
            (
                finished_team.tone,
                finished_team.what.as_str(),
                finished_team.count.as_str()
            ),
            (CapsuleTone::Idle, "finished", "1 finished")
        );
        let working = worker("w2", WorkerStatus::Working);
        let at_work = capsule(&[&done, &working], false, Some(TaskStatus::Working), false);
        assert_eq!(at_work.tone, CapsuleTone::Working);
        assert_eq!(at_work.count, "1 of 2");
        let coordinator = capsule(&[], false, Some(TaskStatus::Working), false);
        assert_eq!(
            (coordinator.who.as_str(), coordinator.what.as_str()),
            ("Coordinator", "working")
        );
        assert!(!capsule(&[], false, Some(TaskStatus::Done), false).present);
        let deciding = capsule(&[], false, Some(TaskStatus::Working), true);
        assert_eq!(deciding.what, "deciding the next step");
        // The phone title band says the waiting question first, then the live state.
        assert_eq!(
            header_status(true, false, Some(TaskStatus::Working)),
            (HEADER_WAITING, true)
        );
        assert_eq!(
            header_status(false, false, Some(TaskStatus::Working)),
            ("Working", false)
        );
        assert_eq!(
            header_status(false, false, Some(TaskStatus::NeedsYou)),
            ("Needs you", true)
        );
        assert_eq!(
            header_status(false, false, Some(TaskStatus::Done)),
            ("", false)
        );
    }

    #[test]
    fn a_conversation_not_read_yet_loads_and_one_with_nothing_said_is_empty() {
        let mut demo = seed::demo();
        let client_before = client(&demo);
        // t1 has an execution but no history page yet.
        assert_eq!(
            conversation(&client_before, "t1", 1, 0).view.state,
            ConvState::Loading
        );
        // An accepted page with no rows is a read conversation with nothing said.
        demo.conversations
            .push((seed::execution("alpha", "t1"), Vec::new(), None));
        let model = conversation(&client(&demo), "t1", 1, 0);
        assert_eq!(model.view.state, ConvState::Empty);
        assert_eq!(model.view.empty_message, EMPTY);
        assert!(!model.view.question.present && !model.view.result.present);
        assert_eq!(
            (model.view.team.tone, model.view.team.what.as_str()),
            (CapsuleTone::Working, "working")
        );
        // A task nobody has read is loading too.
        assert_eq!(
            conversation(&client_before, "nope", 1, 0).view.state,
            ConvState::Loading
        );
    }

    #[test]
    fn a_later_page_appends_rows_in_place() {
        let demo = seed::demo();
        let mut client = client(&demo);
        let key = seed::execution("alpha", "t3");
        let rows = demo.conversations[0].1.clone();
        let mut later = rows.clone();
        later.push(seed::row("m7", "user", "Keep them in the tasks table."));
        // The store sends the page's row changes relative to what it held before.
        let mut held = KeyedRows::default();
        held.reconcile(rows.into_iter().map(|row| (row.key.clone(), row)))
            .unwrap();
        let changes = held
            .reconcile(later.into_iter().map(|row| (row.key.clone(), row)))
            .unwrap();
        assert!(client.accept(&Event::Store(Box::new(StoreChanges {
            history: Some((key, changes)),
            ..StoreChanges::default()
        }))));
        assert!(!client.out_of_step());
        let model = conversation(&client, "t3", 1, 0);
        let keys: Vec<_> = model
            .items
            .iter()
            .map(|item| item.key.to_string())
            .collect();
        assert_eq!(
            keys,
            [
                "h:m1",
                "h:m2",
                "steps:h:m3",
                "h:m6",
                "a:w1-attempt",
                "a:w2-attempt",
                "h:m7"
            ]
        );
        // The session sent earlier stays: the question card is still there.
        assert!(model.view.question.present);
    }
}

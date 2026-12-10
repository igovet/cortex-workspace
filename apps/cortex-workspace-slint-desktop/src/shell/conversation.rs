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

use super::client::ClientIndex;
use slint::{ModelRc, SharedString, VecModel};
use workspace_client_core::{
    model::{CheckOutcome, Decision, Question, ResultRecord, TaskStatus, Worker, WorkerStatus},
    store::session_model::{worker_label, worker_state},
    views::conversation::{conversation_feed, ConversationFeed, FeedEntry},
};
use workspace_slint_ui::{
    ConvCheck, ConvItem, ConvItemKind, ConvOption, ConvQuestion, ConvResult, ConvState, ConvStatus,
    ConvTeam, ConvView, StatusKind,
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
/// The composer's route words when the task has no recorded route (the webview's
/// `Unavailable · Unavailable`).
pub const NO_ROUTE: &str = "Unavailable · Unavailable";
/// The team head's words while a question waits (session.tsx `ws-team-question`).
pub const WAITING: &str = "Waiting for your answer";
/// The one compact block of a conversation with nothing in it yet.
pub const EMPTY: &str = "Nothing has been said in this task yet.";
/// A task whose work has not started has no conversation to read.
pub const NOT_STARTED: &str = "This task has not started yet.";

/// The rows and the facts of the Conversation page of `task`.
#[derive(Clone, Debug, PartialEq)]
pub struct ConversationModel {
    pub items: Vec<ConvItem>,
    pub view: ConvView,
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

/// The feed rows, without motion (the page's list model adds it).
pub fn items(feed: &ConversationFeed) -> Vec<ConvItem> {
    feed.entries
        .iter()
        .map(|entry| match entry {
            FeedEntry::Owner { key, text } => ConvItem {
                key: key.as_str().into(),
                kind: ConvItemKind::Owner,
                text: text.as_str().into(),
                ..ConvItem::default()
            },
            FeedEntry::Coordinator { key, text, .. } => ConvItem {
                key: key.as_str().into(),
                kind: ConvItemKind::Coordinator,
                text: text.as_str().into(),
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

fn question_card(question: &Question, open: usize, workers: &[&Worker]) -> ConvQuestion {
    let from = match question.worker_id.as_ref() {
        Some(id) => workers
            .iter()
            .find(|worker| &worker.id == id)
            .map(|worker| worker_label(worker))
            .unwrap_or_else(|| "A worker".into()),
        None if question.from == "coordinator" || question.from.is_empty() => "Coordinator".into(),
        None => question.from.clone(),
    };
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
        from: format!("{from} asks").into(),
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

/// The result as the page shows it: held (`held`, a decision waits) as the folded
/// previous result, else the card with the checks that did not pass (failed first)
/// and the passed ones.
fn result_card(result: &ResultRecord, held: bool) -> ConvResult {
    let row = |check: &workspace_client_core::model::Check| {
        let (status, word, icon) = outcome(check.outcome);
        ConvCheck {
            name: check.name.as_str().into(),
            status,
            outcome: word.into(),
            icon: icon.into(),
            detail: check.detail.as_str().into(),
        }
    };
    let mut open: Vec<_> = result
        .checks
        .iter()
        .filter(|c| c.outcome != CheckOutcome::Passed)
        .collect();
    open.sort_by_key(|c| c.outcome != CheckOutcome::Failed);
    let open: Vec<ConvCheck> = open.into_iter().map(row).collect();
    let passed: Vec<ConvCheck> = result
        .checks
        .iter()
        .filter(|c| c.outcome == CheckOutcome::Passed)
        .map(row)
        .collect();
    ConvResult {
        present: true,
        previous: held,
        fold: format!("Previous result v{}, read-only.", result.version).into(),
        meta: "Runtime result".into(),
        heading: format!("Result v{}", result.version).into(),
        summary: result.summary.as_str().into(),
        open_checks: ModelRc::new(VecModel::from(open)),
        passed_checks: ModelRc::new(VecModel::from(passed)),
    }
}

fn finished(worker: &Worker) -> bool {
    matches!(
        worker.status,
        WorkerStatus::Completed | WorkerStatus::Failed | WorkerStatus::Cancelled
    )
}

/// The composer's head (session.tsx `TeamBar`): while a question waits, its words;
/// otherwise the lead worker (the one waiting for the owner, else the one working,
/// else the latest) with what it does now, and the team count.
fn team(workers: &[&Worker], question: bool) -> ConvTeam {
    if workers.is_empty() && !question {
        return ConvTeam::default();
    }
    let mut team = ConvTeam {
        present: true,
        count_reason: TEAM_REASON.into(),
        ..ConvTeam::default()
    };
    if question {
        team.waiting = WAITING.into();
    }
    let lead = workers
        .iter()
        .find(|w| w.status == WorkerStatus::WaitingYou)
        .or_else(|| workers.iter().find(|w| w.status == WorkerStatus::Working))
        .or_else(|| workers.last());
    if let Some(worker) = lead {
        let face = worker_state(worker);
        team.name = worker_label(worker).into();
        team.state = face.label.as_str().into();
        team.tone = tone_kind(face.tone);
        team.icon = face.icon.into();
        team.working = face.tone == "st-run";
        team.line = match (&worker.waits_for, &worker.now) {
            (Some(wait), _) => format!("Waits for {wait}"),
            _ if finished(worker) => worker
                .result
                .as_ref()
                .map(|r| r.summary.clone())
                .unwrap_or_else(|| worker.goal.clone()),
            (_, Some(now)) => now.clone(),
            _ => worker.goal.clone(),
        }
        .into();
    }
    if !workers.is_empty() {
        let working = workers
            .iter()
            .filter(|w| w.status == WorkerStatus::Working)
            .count();
        team.count = if workers.iter().any(|w| !finished(w)) {
            format!("{working} of {}", workers.len())
        } else {
            let count =
                |status: WorkerStatus| workers.iter().filter(|w| w.status == status).count();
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
        .into();
    }
    team
}

/// The live status line at the end of the feed: what the task waits for now. A waiting
/// question is said in the composer's head instead (session.tsx `questionInDock`).
fn status_line(status: Option<TaskStatus>, open_question: bool) -> ConvStatus {
    let (label, status, working) = match status {
        _ if open_question => ("", StatusKind::Idle, false),
        Some(TaskStatus::Working) => ("Working", StatusKind::Running, true),
        Some(TaskStatus::NeedsYou) => ("Needs you", StatusKind::Warning, false),
        Some(TaskStatus::Stopping) => ("Stopping", StatusKind::Idle, true),
        Some(TaskStatus::Paused) => ("Paused", StatusKind::Idle, false),
        _ => ("", StatusKind::Idle, false),
    };
    ConvStatus {
        label: label.into(),
        status,
        working,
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
/// is passed through to the page (it changes when another conversation is shown).
pub fn conversation(client: &ClientIndex, task: &str, open_serial: i32) -> ConversationModel {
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
        };
    };
    let Some(read) = client.conversation(&execution).filter(|c| c.read) else {
        view.state = ConvState::Loading;
        return ConversationModel {
            items: Vec::new(),
            view,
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
    let session = read.session.as_deref();
    let filtered = session.filter(|_| authoring).cloned().map(|mut session| {
        session
            .decisions
            .retain(|d| !matches!(d, Decision::Question(q) if q.worker_id.is_none()));
        session
    });
    let feed = conversation_feed(&rows, filtered.as_ref().or(session), result);
    let workers: Vec<&Worker> = read
        .session
        .iter()
        .flat_map(|session| session.workers.iter())
        .collect();
    view.state = if feed.is_empty() {
        ConvState::Empty
    } else {
        ConvState::Ready
    };
    view.empty_message = EMPTY.into();
    if let Some(question) = &feed.question {
        view.question = question_card(question, feed.open_questions, &workers);
    }
    if let Some(result) = &feed.result {
        view.result = result_card(result, feed.question.is_some());
    }
    view.team = team(&workers, feed.question.is_some());
    let status = task_view.and_then(|view| {
        view.overlay
            .as_ref()
            .and_then(|o| o.status)
            .or(view.task.status)
    });
    view.status = if authoring && feed.question.is_none() {
        ConvStatus {
            label: "The coordinator is deciding the next step".into(),
            status: StatusKind::Warning,
            working: false,
        }
    } else {
        status_line(status, feed.question.is_some())
    };
    ConversationModel {
        items: items(&feed),
        view,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shell::seed;
    use slint::Model;
    use workspace_client_core::{bootstrap::Event, diff::KeyedRows, store::StoreChanges};

    fn client(seed: &seed::Seed) -> ClientIndex {
        let mut client = ClientIndex::new("local", None);
        for event in seed.events() {
            client.accept(&event);
        }
        client
    }

    #[test]
    fn the_seeded_conversation_lists_messages_steps_and_workers_in_order() {
        let model = conversation(&client(&seed::demo()), "t3", 1);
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
    }

    #[test]
    fn the_open_question_and_the_current_result_close_the_feed() {
        let model = conversation(&client(&seed::demo()), "t3", 1);
        let question = &model.view.question;
        assert!(question.present);
        assert_eq!(question.from, "Coordinator asks");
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
        // The waiting question is said in the composer's head, not as a status line.
        assert_eq!(model.view.status.label, "");
        let team = &model.view.team;
        assert!(team.present);
        assert_eq!(team.waiting, WAITING);
        assert_eq!(
            (team.name.as_str(), team.state.as_str()),
            ("Implementer", "Waiting for you")
        );
        assert_eq!(team.count, "0 of 2");
        assert_eq!(model.view.placeholder, PLACEHOLDER);
        assert_eq!(model.view.send_reason, SEND_REASON);
        assert_eq!(model.view.route_label, NO_ROUTE);
    }

    #[test]
    fn without_a_waiting_question_the_result_is_the_card_and_an_unrun_check_never_passes() {
        let result = workspace_client_core::model::ResultRecord {
            version: 2,
            kind: None,
            source_version: None,
            warnings: None,
            at: None,
            digest: "d".into(),
            summary: "Done.".into(),
            checks: [
                ("Lint", CheckOutcome::Passed),
                ("Store tests", CheckOutcome::NotRun),
                ("Build", CheckOutcome::Failed),
                ("Device run", CheckOutcome::Unverified),
            ]
            .into_iter()
            .map(|(name, outcome)| workspace_client_core::model::Check {
                name: name.into(),
                kind: None,
                outcome,
                detail: String::new(),
                blocking: None,
                receipt: None,
                running: None,
                technical_reason: None,
            })
            .collect(),
            acceptance_available: None,
            automatic_ready: None,
        };
        let card = result_card(&result, false);
        assert!(card.present && !card.previous);
        assert_eq!(card.meta, "Runtime result");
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
    }

    #[test]
    fn a_conversation_not_read_yet_loads_and_one_with_nothing_said_is_empty() {
        let mut demo = seed::demo();
        let client_before = client(&demo);
        // t1 has an execution but no history page yet.
        assert_eq!(
            conversation(&client_before, "t1", 1).view.state,
            ConvState::Loading
        );
        // An accepted page with no rows is a read conversation with nothing said.
        demo.conversations
            .push((seed::execution("alpha", "t1"), Vec::new(), None));
        let model = conversation(&client(&demo), "t1", 1);
        assert_eq!(model.view.state, ConvState::Empty);
        assert_eq!(model.view.empty_message, EMPTY);
        assert!(!model.view.question.present && !model.view.result.present);
        assert_eq!(model.view.status.label, "Working");
        assert!(model.view.status.working);
        // A task nobody has read is loading too.
        assert_eq!(
            conversation(&client_before, "nope", 1).view.state,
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
        let model = conversation(&client, "t3", 1);
        let keys: Vec<_> = model
            .items
            .iter()
            .map(|item| item.key.to_string())
            .collect();
        assert_eq!(
            keys,
            ["h:m1", "h:m2", "steps:h:m3", "h:m6", "h:m7", "w:w1", "w:w2"]
        );
        // The session sent earlier stays: the question card is still there.
        assert!(model.view.question.present);
    }
}

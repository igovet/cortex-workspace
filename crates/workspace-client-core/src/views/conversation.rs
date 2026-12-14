//! The task conversation as the native screens show it (session.tsx `Conversation`):
//! the retained rows in their recorded order, with each run of the runtime's own
//! `tool` and `system` rows folded into one step entry and each recorded worker
//! dispatch shown where it was recorded (history.ts `worker_attempt`), then the open
//! question and the task's current result, which the webview keeps after every
//! retained row (`.conversation-actions`).
//!
//! The session's worker list is a roster snapshot, not recorded activity: it only
//! supplies the current face of a dispatched attempt and never adds a feed entry.
//!
//! Only order, grouping and identity live here; the screens choose the words.

use crate::model::{
    ConversationKey, ConversationRow, Decision, Question, ResultRecord, TaskSession, Worker,
    WorkerAttempt, WorkerStatus,
};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

/// A recorded time as `HH:MM` on the clock of `zone` (selectors.ts `clock`).
pub fn clock_in<Tz: chrono::TimeZone>(
    at: chrono::DateTime<chrono::FixedOffset>,
    zone: &Tz,
) -> String {
    use chrono::Timelike;
    let local = at.with_timezone(zone);
    format!("{:02}:{:02}", local.hour(), local.minute())
}

/// An RFC 3339 recorded time on this computer's own clock, or nothing when it cannot
/// be read.
pub fn clock(at: &str) -> Option<String> {
    chrono::DateTime::parse_from_rfc3339(at)
        .ok()
        .map(|at| clock_in(at, &chrono::Local))
}

/// A time in epoch milliseconds on this computer's own clock.
pub fn clock_ms(at: i64) -> Option<String> {
    chrono::DateTime::from_timestamp_millis(at)
        .map(|at| clock_in(at.fixed_offset(), &chrono::Local))
}

/// One entry of the conversation feed. `key` is stable for the shown identity, so a
/// list can animate only what was inserted, removed or moved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FeedEntry {
    /// What the owner said: a `user` row (`said`).
    Owner { key: String, text: String },
    /// A coordinator message: an `assistant` row (`cortex`). `at` is its recorded time.
    Coordinator {
        key: String,
        text: String,
        at: Option<String>,
    },
    /// A run of consecutive runtime rows (`tool`, `system` and kinds the screens do not
    /// show on their own), folded: how many there are and the latest one's text (`fold`).
    Steps {
        key: String,
        count: usize,
        last: String,
    },
    /// A recorded worker attempt, where its dispatch was recorded. `worker` is the
    /// roster's worker when it is on this very attempt, otherwise what the dispatch
    /// recorded (session.tsx `attemptWorker`).
    Worker { key: String, worker: Worker },
}

impl FeedEntry {
    pub fn key(&self) -> &str {
        match self {
            Self::Owner { key, .. }
            | Self::Coordinator { key, .. }
            | Self::Steps { key, .. }
            | Self::Worker { key, .. } => key,
        }
    }
}

/// The whole conversation of one execution, as read so far.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ConversationFeed {
    pub entries: Vec<FeedEntry>,
    /// The first open question (the one the question card shows) and how many are open.
    pub question: Option<Question>,
    pub open_questions: usize,
    /// The task's current published result.
    pub result: Option<ResultRecord>,
}

impl ConversationFeed {
    /// Nothing to show yet: no rows, workers, question or result.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty() && self.question.is_none() && self.result.is_none()
    }
}

fn row_key(key: &ConversationKey) -> String {
    match key {
        ConversationKey::History(id) => format!("h:{id}"),
        ConversationKey::LegacySequence(sequence) => format!("s:{sequence:?}"),
    }
}

/// A question still waiting for the owner: not answered, withdrawn, replaced or suspended.
pub fn open_question(decision: &Decision) -> Option<&Question> {
    match decision {
        Decision::Question(question)
            if question.answer.is_none()
                && !question.withdrawn
                && question.replaced_by.is_none()
                && question.suspended != Some(true) =>
        {
            Some(question)
        }
        _ => None,
    }
}

fn text_of(row: &ConversationRow) -> Option<&str> {
    row.text
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty())
}

/// The worker an attempt row shows: the roster's worker only when it is on this exact
/// attempt (session.tsx `attemptWorker`), otherwise the dispatch's own record, ended as
/// its latest outcome says.
fn attempt_worker(attempt: &WorkerAttempt, ended: Option<&str>, roster: &[Worker]) -> Worker {
    if let Some(worker) = roster.iter().find(|worker| {
        worker.id == attempt.worker_id
            && worker.runtime_attempt_id.as_deref() == Some(attempt.attempt_id.as_str())
    }) {
        return worker.clone();
    }
    Worker {
        id: attempt.worker_id.clone(),
        runtime_attempt_id: Some(attempt.attempt_id.clone()),
        role: "worker".into(),
        role_label: attempt.role_label.clone(),
        status: match ended {
            Some("completed") => WorkerStatus::Completed,
            Some("failed") => WorkerStatus::Failed,
            Some("interrupted") => WorkerStatus::Cancelled,
            _ => WorkerStatus::Unknown,
        },
        goal: String::new(),
        now: None,
        waits_for: None,
        result: None,
    }
}

/// Builds the feed from the retained rows (in the store's order), the execution's
/// session (its roster and decisions) and the task's current result.
pub fn conversation_feed(
    rows: &[Arc<ConversationRow>],
    session: Option<&TaskSession>,
    result: Option<&ResultRecord>,
) -> ConversationFeed {
    let roster = session.map_or(&[][..], |session| session.workers.as_slice());
    // history.ts `outcomes`: a later row that only updates a dispatch carries its outcome.
    let mut outcomes: HashMap<(&str, &str), &WorkerAttempt> = HashMap::new();
    for attempt in rows.iter().filter_map(|row| row.attempt.as_ref()) {
        if attempt.update_only {
            outcomes.insert(
                (attempt.worker_id.as_str(), attempt.attempt_id.as_str()),
                attempt,
            );
        }
    }
    let mut dispatched = HashSet::new();
    let mut entries = Vec::new();
    for row in rows {
        if let Some(attempt) = &row.attempt {
            // One entry per attempt, at its dispatch; an update moves nothing.
            if attempt.update_only || !dispatched.insert(attempt.attempt_id.as_str()) {
                continue;
            }
            let ended = outcomes
                .get(&(attempt.worker_id.as_str(), attempt.attempt_id.as_str()))
                .unwrap_or(&attempt)
                .terminal_status
                .as_deref();
            entries.push(FeedEntry::Worker {
                key: format!("a:{}", attempt.attempt_id),
                worker: attempt_worker(attempt, ended, roster),
            });
            continue;
        }
        let key = row_key(&row.key);
        match row.kind.as_str() {
            "user" | "assistant" => {
                // A message without text says nothing; it neither shows nor ends a fold.
                let Some(text) = text_of(row) else { continue };
                entries.push(if row.kind == "user" {
                    FeedEntry::Owner {
                        key,
                        text: text.to_owned(),
                    }
                } else {
                    FeedEntry::Coordinator {
                        key,
                        text: text.to_owned(),
                        at: row.recorded_at.clone(),
                    }
                });
            }
            _ => {
                let text = text_of(row).unwrap_or_default().to_owned();
                if let Some(FeedEntry::Steps { count, last, .. }) = entries.last_mut() {
                    *count += 1;
                    if !text.is_empty() {
                        *last = text;
                    }
                } else {
                    entries.push(FeedEntry::Steps {
                        key: format!("steps:{key}"),
                        count: 1,
                        last: text,
                    });
                }
            }
        }
    }
    let mut question = None;
    let mut open_questions = 0;
    if let Some(session) = session {
        for decision in &session.decisions {
            if let Some(open) = open_question(decision) {
                open_questions += 1;
                question.get_or_insert_with(|| open.clone());
            }
        }
    }
    ConversationFeed {
        entries,
        question,
        open_questions,
        result: result.cloned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{QuestionAnswer, QuestionOption, WorkerStatus};
    use serde_json::json;

    #[test]
    fn a_recorded_time_reads_as_hours_and_minutes_on_the_given_clock() {
        let at = chrono::DateTime::parse_from_rfc3339("2026-12-01T10:05:00Z").unwrap();
        let plus_two = chrono::FixedOffset::east_opt(2 * 3600).unwrap();
        assert_eq!(clock_in(at, &plus_two), "12:05");
        assert_eq!(clock_in(at, &chrono::Utc), "10:05");
        assert!(clock("not a time").is_none());
        assert_eq!(clock("2026-12-01T10:05:00Z").map(|t| t.len()), Some(5));
        assert_eq!(clock_ms(0).map(|t| t.len()), Some(5));
    }

    fn row(id: &str, kind: &str, text: Option<&str>) -> Arc<ConversationRow> {
        Arc::new(ConversationRow {
            key: ConversationKey::History(id.into()),
            revision: None,
            kind: kind.into(),
            text: text.map(str::to_owned),
            recorded_at: Some("2026-12-01T10:00:00Z".into()),
            attempt: None,
        })
    }

    /// A runtime `system` row recording a worker dispatch (`workerDispatch`).
    fn dispatch(
        id: &str,
        worker: &str,
        attempt: &str,
        ended: Option<&str>,
        update_only: bool,
    ) -> Arc<ConversationRow> {
        Arc::new(ConversationRow {
            key: ConversationKey::History(id.into()),
            revision: None,
            kind: "system".into(),
            text: None,
            recorded_at: Some("2026-12-01T10:00:00Z".into()),
            attempt: Some(WorkerAttempt {
                worker_id: worker.into(),
                attempt_id: attempt.into(),
                role_label: Some("Developer".into()),
                terminal_status: ended.map(str::to_owned),
                update_only,
            }),
        })
    }

    fn on_attempt(mut worker: Worker, attempt: &str) -> Worker {
        worker.runtime_attempt_id = Some(attempt.into());
        worker
    }

    fn worker(id: &str, status: WorkerStatus) -> Worker {
        Worker {
            id: id.into(),
            runtime_attempt_id: None,
            role: "worker-general".into(),
            role_label: None,
            status,
            goal: format!("Goal of {id}"),
            now: None,
            waits_for: None,
            result: None,
        }
    }

    fn question(id: &str) -> Question {
        Question {
            id: id.into(),
            from: "coordinator".into(),
            worker_id: None,
            text: format!("Question {id}?"),
            description: None,
            options: vec![QuestionOption {
                label: "Yes".into(),
                sub: None,
                option_id: Some("yes".into()),
                recommended: Some(true),
            }],
            answer: None,
            withdrawn: false,
            suspended: None,
            at: None,
            held: None,
            options_only: None,
            batch_id: None,
            topic: None,
            replaced_by: None,
        }
    }

    fn session(workers: Vec<Worker>, decisions: Vec<Decision>) -> TaskSession {
        serde_json::from_value::<TaskSession>(json!({
            "execution": {
                "task": { "project": { "machineId": "local", "projectId": "p" }, "taskId": "t" },
                "executionId": "e",
            },
            "rows": [],
            "workers": [],
            "decisions": [],
        }))
        .map(|mut session| {
            session.workers = workers;
            session.decisions = decisions;
            session
        })
        .expect("a session")
    }

    fn keys(feed: &ConversationFeed) -> Vec<&str> {
        feed.entries.iter().map(FeedEntry::key).collect()
    }

    #[test]
    fn rows_keep_their_order_and_runtime_runs_fold_into_one_step_entry() {
        let rows = [
            row("1", "user", Some("Please fix the form")),
            row("2", "assistant", Some("Looking at it")),
            row("3", "tool", Some("Read src/form.rs")),
            row("4", "system", None),
            row("5", "tool", Some("Edited src/form.rs")),
            row("6", "assistant", Some("Done, see the result")),
            row("7", "tool", Some("Ran tests")),
        ];
        let feed = conversation_feed(&rows, None, None);
        assert_eq!(keys(&feed), ["h:1", "h:2", "steps:h:3", "h:6", "steps:h:7"]);
        assert_eq!(
            feed.entries[2],
            FeedEntry::Steps {
                key: "steps:h:3".into(),
                count: 3,
                last: "Edited src/form.rs".into(),
            }
        );
        assert!(
            matches!(&feed.entries[0], FeedEntry::Owner { text, .. } if text == "Please fix the form")
        );
        assert!(matches!(
            &feed.entries[1],
            FeedEntry::Coordinator { at: Some(_), .. }
        ));
    }

    #[test]
    fn empty_messages_show_nothing_and_do_not_split_a_fold() {
        let rows = [
            row("1", "tool", Some("One")),
            row("2", "assistant", Some("   ")),
            row("3", "tool", Some("Two")),
        ];
        let feed = conversation_feed(&rows, None, None);
        assert_eq!(keys(&feed), ["steps:h:1"]);
        assert!(
            matches!(&feed.entries[0], FeedEntry::Steps { count: 2, last, .. } if last == "Two")
        );
        assert!(conversation_feed(&[], None, None).is_empty());
    }

    #[test]
    fn a_roster_without_recorded_attempts_adds_no_worker_entry() {
        // The seeded question's shape: a finished worker in the session's roster, but
        // no dispatch among the rows. The roster is not activity: no feed entry.
        let session = session(
            vec![worker("w1", WorkerStatus::Completed)],
            vec![Decision::Question(question("q1"))],
        );
        let rows = [
            row("1", "user", Some("Go")),
            row("2", "tool", Some("Read a file")),
            row("3", "assistant", Some("One question first")),
        ];
        let feed = conversation_feed(&rows, Some(&session), None);
        assert_eq!(keys(&feed), ["h:1", "steps:h:2", "h:3"]);
        assert!(!feed
            .entries
            .iter()
            .any(|entry| matches!(entry, FeedEntry::Worker { .. })));
        // The question still reaches its card.
        assert_eq!(feed.question.as_ref().map(|q| q.id.as_str()), Some("q1"));
    }

    #[test]
    fn recorded_attempts_show_where_they_were_dispatched_once_each() {
        let session = session(
            vec![
                on_attempt(worker("w1", WorkerStatus::Completed), "a1"),
                on_attempt(worker("w2", WorkerStatus::Working), "a3"),
                // On the roster, never dispatched in these rows.
                worker("w3", WorkerStatus::Completed),
            ],
            Vec::new(),
        );
        let rows = [
            row("1", "user", Some("Go")),
            row("2", "tool", Some("Planned")),
            dispatch("3", "w1", "a1", None, false),
            row("4", "tool", Some("Waited")),
            dispatch("5", "w2", "a2", None, false),
            dispatch("6", "w2", "a2", Some("failed"), true),
            dispatch("7", "w2", "a3", None, false),
            // A repeated dispatch of the same attempt adds nothing.
            dispatch("8", "w1", "a1", None, false),
            row("9", "assistant", Some("Both are on it")),
        ];
        let feed = conversation_feed(&rows, Some(&session), None);
        assert_eq!(
            keys(&feed),
            [
                "h:1",
                "steps:h:2",
                "a:a1",
                "steps:h:4",
                "a:a2",
                "a:a3",
                "h:9"
            ]
        );
        let workers: Vec<(&str, Option<&str>, WorkerStatus)> = feed
            .entries
            .iter()
            .filter_map(|entry| match entry {
                FeedEntry::Worker { worker, .. } => Some((
                    worker.id.as_str(),
                    worker.runtime_attempt_id.as_deref(),
                    worker.status,
                )),
                _ => None,
            })
            .collect();
        assert_eq!(
            workers,
            [
                // The roster's worker on this exact attempt keeps its live face.
                ("w1", Some("a1"), WorkerStatus::Completed),
                // An earlier attempt of a worker now on another: its recorded outcome.
                ("w2", Some("a2"), WorkerStatus::Failed),
                ("w2", Some("a3"), WorkerStatus::Working),
            ]
        );
        let FeedEntry::Worker {
            worker: earlier, ..
        } = &feed.entries[4]
        else {
            panic!("an attempt entry");
        };
        assert_eq!(earlier.role_label.as_deref(), Some("Developer"));
    }

    #[test]
    fn an_attempt_of_another_execution_identity_is_not_matched_to_the_roster() {
        // Same worker id, but the roster is on a different attempt: the row shows the
        // dispatch's own record, not the roster's status.
        let session = session(
            vec![on_attempt(worker("w1", WorkerStatus::WaitingYou), "other")],
            Vec::new(),
        );
        let feed = conversation_feed(
            &[dispatch("1", "w1", "a1", Some("completed"), false)],
            Some(&session),
            None,
        );
        assert!(matches!(
            &feed.entries[..],
            [FeedEntry::Worker { key, worker }]
                if key == "a:a1" && worker.status == WorkerStatus::Completed && worker.goal.is_empty()
        ));
    }

    #[test]
    fn workers_follow_the_rows_and_only_open_questions_reach_the_card() {
        let mut answered = question("q1");
        answered.answer = Some(QuestionAnswer {
            text: "Yes".into(),
            at: None,
            attachments: None,
        });
        let mut withdrawn = question("q2");
        withdrawn.withdrawn = true;
        let mut suspended = question("q3");
        suspended.suspended = Some(true);
        let session = session(
            vec![
                worker("w1", WorkerStatus::Completed),
                worker("w2", WorkerStatus::WaitingYou),
            ],
            vec![
                Decision::Question(answered),
                Decision::Question(withdrawn),
                Decision::Question(suspended),
                Decision::Question(question("q4")),
                Decision::Question(question("q5")),
            ],
        );
        let session = TaskSession {
            workers: vec![
                on_attempt(worker("w1", WorkerStatus::Completed), "a1"),
                on_attempt(worker("w2", WorkerStatus::WaitingYou), "a2"),
            ],
            ..session
        };
        let feed = conversation_feed(
            &[
                row("1", "user", Some("Go")),
                dispatch("2", "w1", "a1", None, false),
                dispatch("3", "w2", "a2", None, false),
            ],
            Some(&session),
            None,
        );
        assert_eq!(keys(&feed), ["h:1", "a:a1", "a:a2"]);
        assert_eq!(feed.question.as_ref().map(|q| q.id.as_str()), Some("q4"));
        assert_eq!(feed.open_questions, 2);
        assert!(feed.result.is_none());
    }

    #[test]
    fn a_rebuilt_feed_keeps_the_keys_of_unchanged_entries() {
        let first = conversation_feed(
            &[row("1", "user", Some("Go")), row("2", "tool", Some("a"))],
            None,
            None,
        );
        let later = conversation_feed(
            &[
                row("1", "user", Some("Go")),
                row("2", "tool", Some("a")),
                row("3", "tool", Some("b")),
                row("4", "assistant", Some("Ok")),
            ],
            None,
            None,
        );
        // The fold grows in place: its identity is its first row, so only the reply is new.
        assert_eq!(keys(&first), ["h:1", "steps:h:2"]);
        assert_eq!(keys(&later), ["h:1", "steps:h:2", "h:4"]);
    }
}

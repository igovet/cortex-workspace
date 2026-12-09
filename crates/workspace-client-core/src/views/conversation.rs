//! The task conversation as the native screens show it (session.tsx `Conversation`):
//! the retained rows in their recorded order, with each run of the runtime's own
//! `tool` and `system` rows folded into one step entry, then the execution's workers,
//! then the open question and the task's current result, which the webview keeps after
//! every retained row (`.conversation-actions`).
//!
//! Only order, grouping and identity live here; the screens choose the words.

use crate::model::{
    ConversationKey, ConversationRow, Decision, Question, ResultRecord, TaskSession, Worker,
};
use std::sync::Arc;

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
    /// A worker of the execution, in the order the session lists them.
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

/// Builds the feed from the retained rows (in the store's order), the execution's
/// session (workers and decisions) and the task's current result.
pub fn conversation_feed(
    rows: &[Arc<ConversationRow>],
    session: Option<&TaskSession>,
    result: Option<&ResultRecord>,
) -> ConversationFeed {
    let mut entries = Vec::new();
    for row in rows {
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
        entries.extend(session.workers.iter().map(|worker| FeedEntry::Worker {
            key: format!("w:{}", worker.id),
            worker: worker.clone(),
        }));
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

    fn row(id: &str, kind: &str, text: Option<&str>) -> Arc<ConversationRow> {
        Arc::new(ConversationRow {
            key: ConversationKey::History(id.into()),
            revision: None,
            kind: kind.into(),
            text: text.map(str::to_owned),
            recorded_at: Some("2026-12-01T10:00:00Z".into()),
        })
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
        let feed = conversation_feed(&[row("1", "user", Some("Go"))], Some(&session), None);
        assert_eq!(keys(&feed), ["h:1", "w:w1", "w:w2"]);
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

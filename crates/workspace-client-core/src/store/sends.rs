use crate::{
    diff::{ChangeSet, KeyedRows},
    model::{DraftTicket, MutationReceipt, SprintKey, TaskKey, WorkerId},
};
use std::collections::{HashMap, HashSet};
use workspace_protocol::core::MutationOutcome;

pub const SENT_HOLD_MS: u64 = 60_000;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum SendPlace {
    Task(TaskKey),
    Queue(TaskKey),
    Worker { task: TaskKey, worker: WorkerId },
    Sprint(SprintKey),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SendState {
    Sending,
    Sent { until_ms: u64 },
    Failed(String),
    Unconfirmed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SendAttachment {
    pub name: String,
    /// App-supplied reference, not a path to open on the service.
    pub reference: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SendRow {
    pub key: String,
    pub request_id: String,
    pub place: SendPlace,
    pub text: String,
    pub attachments: Vec<SendAttachment>,
    pub state: SendState,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SendIntent {
    pub place: SendPlace,
    pub command: String,
    pub target: String,
    pub text: String,
    pub attachments: Vec<SendAttachment>,
    /// Grouped answers can acknowledge several independent captured drafts.
    pub drafts: Vec<DraftTicket>,
    /// Answers count as presses but do not add an owner-message row.
    pub answer: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SendCandidate {
    pub id: String,
    pub text: String,
    pub saved_request: Option<String>,
    /// Position in the displayed timeline, when applicable.
    pub index: Option<usize>,
}

#[derive(Default)]
pub struct SendRecords {
    pub candidates: Vec<SendCandidate>,
    /// All native timeline rows, in order (not just owner messages).
    pub timeline: Vec<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum SendEffect {
    Dispatch {
        request_id: String,
        intent: SendIntent,
    },
    Park(DraftTicket),
    Acknowledge(DraftTicket),
    ReturnToComposer {
        place: SendPlace,
        text: String,
        attachments: Vec<SendAttachment>,
    },
}

struct Entry {
    row: SendRow,
    intent: SendIntent,
    known: HashSet<String>,
    after: Option<String>,
}

#[derive(Default)]
pub struct Sends {
    entries: Vec<Entry>,
    presses: HashMap<SendPlace, u64>,
    claimed: HashMap<SendPlace, HashSet<String>>,
    shown: KeyedRows<String, SendRow>,
}

impl Sends {
    pub fn begin(
        &mut self,
        request_id: String,
        intent: SendIntent,
        records: &SendRecords,
    ) -> Vec<SendEffect> {
        if request_id.is_empty()
            || self
                .entries
                .iter()
                .any(|e| e.row.key == request_id || e.row.request_id == request_id)
        {
            return Vec::new();
        }
        let (known, after) = fence(records);
        self.press(&intent.place);
        self.entries.push(Entry {
            row: SendRow {
                key: request_id.clone(),
                request_id: request_id.clone(),
                place: intent.place.clone(),
                text: intent.text.clone(),
                attachments: intent.attachments.clone(),
                state: SendState::Sending,
            },
            intent: intent.clone(),
            known,
            after,
        });
        dispatch(request_id, intent)
    }

    pub fn settle(
        &mut self,
        receipt: &MutationReceipt,
        message: Option<&str>,
        now_ms: u64,
    ) -> Vec<SendEffect> {
        let Some(entry) = self.entries.iter_mut().find(|e| {
            e.row.request_id == receipt.request_id
                && e.intent.command == receipt.command
                && e.intent.target == receipt.target
                && matches!(e.row.state, SendState::Sending | SendState::Unconfirmed)
        }) else {
            return Vec::new();
        };
        match receipt.outcome {
            MutationOutcome::Recorded => {
                entry.row.state = SendState::Sent {
                    until_ms: now_ms.saturating_add(SENT_HOLD_MS),
                };
                entry
                    .intent
                    .drafts
                    .drain(..)
                    .filter(|ticket| {
                        ticket
                            .binding
                            .as_ref()
                            .is_none_or(|binding| binding.owner_epoch == receipt.owner_epoch)
                    })
                    .map(SendEffect::Acknowledge)
                    .collect()
            }
            MutationOutcome::Refused => {
                entry.row.state = SendState::Failed(
                    message
                        .filter(|m| !m.is_empty())
                        .unwrap_or("The message was not sent.")
                        .into(),
                );
                Vec::new()
            }
            MutationOutcome::Pending | MutationOutcome::Unknown => {
                entry.row.state = SendState::Unconfirmed;
                Vec::new()
            }
        }
    }

    pub fn connection_lost(&mut self, request_id: &str) {
        if let Some(entry) = self
            .entries
            .iter_mut()
            .find(|e| e.row.request_id == request_id && e.row.state == SendState::Sending)
        {
            entry.row.state = SendState::Unconfirmed;
        }
    }

    pub fn retry(
        &mut self,
        key: &str,
        request_id: String,
        records: &SendRecords,
    ) -> Vec<SendEffect> {
        if request_id.is_empty()
            || self
                .entries
                .iter()
                .any(|e| e.row.key == request_id || e.row.request_id == request_id)
        {
            return Vec::new();
        }
        let Some(entry) = self
            .entries
            .iter_mut()
            .find(|e| e.row.key == key && matches!(e.row.state, SendState::Failed(_)))
        else {
            return Vec::new();
        };
        (entry.known, entry.after) = fence(records);
        entry.row.request_id.clone_from(&request_id);
        entry.row.state = SendState::Sending;
        let intent = entry.intent.clone();
        self.press(&intent.place);
        dispatch(request_id, intent)
    }

    pub fn edit(&mut self, key: &str) -> Option<SendEffect> {
        let index = self
            .entries
            .iter()
            .position(|e| e.row.key == key && matches!(e.row.state, SendState::Failed(_)))?;
        let entry = self.entries.remove(index);
        Some(SendEffect::ReturnToComposer {
            place: entry.row.place,
            text: entry.row.text,
            attachments: entry.row.attachments,
        })
    }

    pub fn pressed(&self, places: &[SendPlace]) -> u64 {
        places.iter().fold(0u64, |n, place| {
            n.saturating_add(self.presses.get(place).copied().unwrap_or_default())
        })
    }

    fn press(&mut self, place: &SendPlace) {
        let n = self.presses.entry(place.clone()).or_default();
        *n = n.saturating_add(1);
    }

    pub fn shown(&self) -> &KeyedRows<String, SendRow> {
        &self.shown
    }

    /// Exact saved IDs take precedence over a legacy text match. A record
    /// already on screen at the press (or before the last line) cannot settle it.
    pub fn reconcile(
        &mut self,
        records: &HashMap<SendPlace, SendRecords>,
        now_ms: u64,
    ) -> ChangeSet<String, SendRow> {
        let mut used = self.claimed.clone();
        let mut matched = HashMap::new();
        for exact in [true, false] {
            for entry in &self.entries {
                let key = &entry.row.key;
                if entry.intent.answer || matched.contains_key(key) {
                    continue;
                }
                let place = &entry.row.place;
                let Some(records) = records.get(place) else {
                    continue;
                };
                let used = used.entry(place.clone()).or_default();
                let after = entry
                    .after
                    .as_ref()
                    .and_then(|last| records.timeline.iter().position(|row| row == last));
                let candidate = records.candidates.iter().find(|candidate| {
                    !used.contains(&candidate.id)
                        && !entry.known.contains(&candidate.id)
                        && after.is_none_or(|last| candidate.index.is_none_or(|index| index > last))
                        && if exact {
                            candidate.saved_request.as_ref() == Some(&entry.row.request_id)
                        } else {
                            candidate.saved_request.is_none()
                                && candidate.text.trim() == entry.row.text.trim()
                        }
                });
                if let Some(candidate) = candidate {
                    used.insert(candidate.id.clone());
                    matched.insert(key.clone(), candidate.id.clone());
                }
            }
        }
        self.entries.retain(|entry| {
            let time_up =
                matches!(entry.row.state, SendState::Sent { until_ms } if until_ms <= now_ms);
            let resolved = matches!(
                entry.row.state,
                SendState::Sent { .. } | SendState::Failed(_)
            );
            if let Some(id) = matched.get(&entry.row.key).filter(|_| resolved) {
                self.claimed
                    .entry(entry.row.place.clone())
                    .or_default()
                    .insert(id.clone());
                return false;
            }
            !time_up
        });
        self.shown
            .reconcile(
                self.entries
                    .iter()
                    .filter(|e| !e.intent.answer && !matched.contains_key(&e.row.key))
                    .map(|e| (e.row.key.clone(), e.row.clone())),
            )
            .expect("unique send keys")
    }
}

fn fence(records: &SendRecords) -> (HashSet<String>, Option<String>) {
    (
        records
            .candidates
            .iter()
            .map(|candidate| candidate.id.clone())
            .collect(),
        records
            .timeline
            .iter()
            .rev()
            .find(|id| !id.starts_with("facts:"))
            .cloned(),
    )
}

fn dispatch(request_id: String, intent: SendIntent) -> Vec<SendEffect> {
    let mut effects: Vec<_> = intent
        .drafts
        .iter()
        .cloned()
        .map(SendEffect::Park)
        .collect();
    effects.push(SendEffect::Dispatch { request_id, intent });
    effects
}

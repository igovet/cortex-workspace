use crate::{
    diff::{ChangeSet, DiffError, KeyedRows},
    model::{ConversationKey, HistoryId, HistoryRow},
};
use std::collections::{HashMap, HashSet};

pub type StableProjection<K, T> = KeyedRows<K, T>;

/// Authoritative history IDs always win. Sequence fallback is used only
/// where unambiguous in both sets; otherwise the caller must resync.
pub fn history_keys(
    previous: &[HistoryRow],
    incoming: &[HistoryRow],
) -> Result<Vec<ConversationKey>, &'static str> {
    let count_legacy = |rows: &[HistoryRow]| {
        let mut counts = HashMap::new();
        for row in rows.iter().filter(|row| row.history_id.is_empty()) {
            *counts.entry(row.sequence).or_insert(0usize) += 1;
        }
        counts
    };
    let old = count_legacy(previous);
    let next = count_legacy(incoming);
    let mut keys = HashSet::with_capacity(incoming.len());
    incoming
        .iter()
        .map(|row| {
            let key = if !row.history_id.is_empty() {
                ConversationKey::History(HistoryId::from(row.history_id.as_str()))
            } else if next[&row.sequence] == 1 && old.get(&row.sequence).copied().unwrap_or(0) <= 1
            {
                ConversationKey::LegacySequence(row.sequence)
            } else {
                return Err("ambiguous_history_sequence");
            };
            keys.insert(key.clone())
                .then_some(key)
                .ok_or("duplicate_history_id")
        })
        .collect()
}

/// Apply a loaded history window without comparing or serializing unrelated rows.
pub type HistoryChanges<T> = ChangeSet<ConversationKey, T>;
pub type HistoryDiffError = DiffError<ConversationKey>;

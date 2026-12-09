//! Toolkit-independent views of confirmed Workspace state.

pub mod archive;
pub mod board;
pub mod conversation;
pub mod git_actions;
pub mod phone_words;
pub mod project_picker;
pub mod report_titles;
pub mod review;
pub mod settings;
pub mod sprint;
pub mod sprint_blockers;
pub mod status_text;
pub mod task_actions;

use crate::diff::{ChangeSet, DiffError, KeyedRows};

/// Reconcile a derived list without replacing rows whose displayed data did not change.
pub fn reconcile_rows<K: Clone + Eq + std::hash::Hash, T: PartialEq>(
    rows: &mut KeyedRows<K, T>,
    next: impl IntoIterator<Item = T>,
    key: impl Fn(&T) -> K,
) -> Result<ChangeSet<K, T>, DiffError<K>> {
    rows.reconcile(next.into_iter().map(|row| (key(&row), row)))
}

use std::{collections::HashMap, hash::Hash};

/// Identical source keys can occur when the TypeScript presentation derives a
/// row ID from a legacy ordinal. Retain the words and distinguish occurrences.
fn reconcile_occurrences<K: Clone + Eq + Hash + std::fmt::Debug, T: PartialEq>(
    rows: &mut KeyedRows<(K, usize), T>,
    next: impl IntoIterator<Item = T>,
    key: impl Fn(&T) -> K,
) -> ChangeSet<(K, usize), T> {
    let mut counts = HashMap::new();
    rows.reconcile(next.into_iter().map(|row| {
        let key = key(&row);
        let count = counts.entry(key.clone()).or_insert(0);
        let id = (key, *count);
        *count += 1;
        (id, row)
    }))
    .expect("occurrence keys are unique")
}

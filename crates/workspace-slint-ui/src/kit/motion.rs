//! Identity-driven list motion for `ui/kit/motion/list-item.slint`.
//!
//! [`MotionListModel`] is a Slint model that compares each new list with the one
//! it shows by row identity and tells every row which transition, if any, it
//! should run: rows that appear are `entering`, rows that disappear stay in
//! place as `leaving` until their exit has finished, and rows whose order among
//! the surviving rows changed are recreated with `moved_from`. A refresh with
//! the same identities in the same order only updates row data, so nothing
//! animates. The model only issues fine-grained notifications, so the rows that
//! did not move keep their component instances (and any transition in flight).

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};

use slint::{Model, ModelNotify, ModelTracker, SharedString};

/// What a row should animate. Map it onto the row struct's `entering`,
/// `leaving` and `moved-from` fields for `KitListItemMotion`.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct RowMotion {
    /// Inserted after the list's first content: reveal when created.
    pub entering: bool,
    /// Removed: keep mounted while the exit runs, then call
    /// [`MotionListModel::finish_exit`].
    pub leaving: bool,
    /// Moved: the old position relative to the new one, in rows.
    pub moved_from: f32,
}

struct Entry<T> {
    key: SharedString,
    item: T,
    motion: RowMotion,
}

type KeyFn<T> = Box<dyn Fn(&T) -> SharedString>;
type ApplyFn<T> = Box<dyn Fn(&T, RowMotion) -> T>;

/// A list model whose rows carry their insert, remove and reorder motion.
pub struct MotionListModel<T> {
    entries: RefCell<Vec<Entry<T>>>,
    started: Cell<bool>,
    key: KeyFn<T>,
    apply: ApplyFn<T>,
    notify: ModelNotify,
}

impl<T: Clone + PartialEq + 'static> MotionListModel<T> {
    /// `key` returns a row's identity; `apply` returns the row with the given
    /// motion written into its motion fields.
    pub fn new(
        key: impl Fn(&T) -> SharedString + 'static,
        apply: impl Fn(&T, RowMotion) -> T + 'static,
    ) -> Self {
        Self {
            entries: RefCell::new(Vec::new()),
            started: Cell::new(false),
            key: Box::new(key),
            apply: Box::new(apply),
            notify: ModelNotify::default(),
        }
    }

    /// Replace the displayed list. Rows of the first call are settled; later
    /// calls animate what changed by identity. A repeated key keeps its first
    /// occurrence only.
    pub fn set_items(&self, items: Vec<T>) {
        let mut seen = HashSet::new();
        let items: Vec<(SharedString, T)> = items
            .into_iter()
            .map(|item| ((self.key)(&item), item))
            .filter(|(key, _)| seen.insert(key.clone()))
            .collect();

        if !self.started.replace(true) {
            let count = items.len();
            *self.entries.borrow_mut() = items
                .into_iter()
                .map(|(key, item)| Entry {
                    key,
                    item,
                    motion: RowMotion::default(),
                })
                .collect();
            if count > 0 {
                self.notify.row_added(0, count);
            }
            return;
        }

        let old_index: HashMap<SharedString, usize> = self
            .entries
            .borrow()
            .iter()
            .enumerate()
            .map(|(index, entry)| (entry.key.clone(), index))
            .collect();
        // Rows shown before and still present, in the new order, with their old index.
        let persisting: Vec<usize> = items
            .iter()
            .filter_map(|(key, _)| old_index.get(key).copied())
            .collect();
        let stationary: HashSet<usize> = longest_increasing(&persisting).into_iter().collect();
        let new_keys: HashSet<&SharedString> = items.iter().map(|(key, _)| key).collect();

        // Moved rows get new component instances: remove them first, last index
        // first. Every notification is sent with the model consistent and unborrowed.
        let mut moved: HashMap<SharedString, (usize, Entry<T>)> = HashMap::new();
        let mut moved_old: Vec<usize> = persisting
            .iter()
            .copied()
            .filter(|old| !stationary.contains(old))
            .collect();
        moved_old.sort_unstable_by(|a, b| b.cmp(a));
        for old in moved_old {
            let entry = self.entries.borrow_mut().remove(old);
            self.notify.row_removed(old, 1);
            moved.insert(entry.key.clone(), (old, entry));
        }

        // The remaining rows keep their instances and their relative order.
        let mut kept: Vec<(Entry<T>, Option<(T, RowMotion)>)> =
            std::mem::take(&mut *self.entries.borrow_mut())
                .into_iter()
                .map(|entry| {
                    let before = Some((entry.item.clone(), entry.motion));
                    (entry, before)
                })
                .collect();
        let new_items: HashMap<SharedString, T> = items
            .iter()
            .map(|(key, item)| (key.clone(), item.clone()))
            .collect();
        for (entry, _) in kept.iter_mut() {
            if new_keys.contains(&entry.key) {
                entry.item = new_items[&entry.key].clone();
                entry.motion = RowMotion::default();
            } else {
                entry.motion = RowMotion {
                    leaving: true,
                    ..RowMotion::default()
                };
            }
        }

        // Merge: new rows in the new order; a leaving row stays before the
        // stationary row that followed it.
        let mut result: Vec<(Entry<T>, Option<(T, RowMotion)>)> = Vec::new();
        let mut kept = kept.into_iter();
        // Rows drawn at full height above the current one when the motion starts
        // (new rows start collapsed).
        let mut start_index = 0usize;
        for (key, item) in &items {
            let is_stationary = old_index
                .get(key)
                .is_some_and(|old| stationary.contains(old));
            if is_stationary {
                while let Some((entry, before)) = kept.next() {
                    let done = entry.key == *key;
                    start_index += 1;
                    result.push((entry, before));
                    if done {
                        break;
                    }
                }
            } else if let Some((old, entry)) = moved.remove(key) {
                let was_leaving = entry.motion.leaving;
                let motion = if was_leaving {
                    RowMotion {
                        entering: true,
                        ..RowMotion::default()
                    }
                } else {
                    RowMotion {
                        moved_from: old as f32 - start_index as f32,
                        ..RowMotion::default()
                    }
                };
                if !was_leaving {
                    start_index += 1;
                }
                result.push((
                    Entry {
                        key: key.clone(),
                        item: item.clone(),
                        motion,
                    },
                    None,
                ));
            } else {
                result.push((
                    Entry {
                        key: key.clone(),
                        item: item.clone(),
                        motion: RowMotion {
                            entering: true,
                            ..RowMotion::default()
                        },
                    },
                    None,
                ));
            }
        }
        result.extend(kept);

        // The kept rows first (already shown in this order), then each new
        // instance at its final index, in increasing order.
        let mut changed = Vec::new();
        let mut added = Vec::new();
        let mut shown = Vec::with_capacity(result.len());
        for (index, (entry, before)) in result.into_iter().enumerate() {
            match before {
                None => added.push((index, entry)),
                Some((item, motion)) => {
                    if item != entry.item || motion != entry.motion {
                        changed.push(index);
                    }
                    shown.push(entry);
                }
            }
        }
        *self.entries.borrow_mut() = shown;
        for (index, entry) in added {
            self.entries.borrow_mut().insert(index, entry);
            self.notify.row_added(index, 1);
        }
        for index in changed {
            self.notify.row_changed(index);
        }
    }

    /// Drop a leaving row once its exit has completed (`KitListItemMotion.exited`).
    /// Returns false when the row is not leaving (it came back or is gone).
    pub fn finish_exit(&self, key: &str) -> bool {
        let mut entries = self.entries.borrow_mut();
        let Some(index) = entries
            .iter()
            .position(|entry| entry.key == key && entry.motion.leaving)
        else {
            return false;
        };
        entries.remove(index);
        drop(entries);
        self.notify.row_removed(index, 1);
        true
    }

    /// Show `items` as they are, without animating (for example a new list
    /// replacing an unrelated one). Later calls of `set_items` animate again.
    pub fn reset_items(&self, items: Vec<T>) {
        self.started.set(false);
        let count = self.entries.borrow().len();
        self.entries.borrow_mut().clear();
        if count > 0 {
            self.notify.row_removed(0, count);
        }
        self.set_items(items);
    }

    /// The identities currently shown, leaving rows included.
    pub fn keys(&self) -> Vec<SharedString> {
        self.entries
            .borrow()
            .iter()
            .map(|entry| entry.key.clone())
            .collect()
    }

    /// The motion of the row with this identity.
    pub fn motion(&self, key: &str) -> Option<RowMotion> {
        self.entries
            .borrow()
            .iter()
            .find(|entry| entry.key == key)
            .map(|entry| entry.motion)
    }
}

impl<T: Clone + PartialEq + 'static> Model for MotionListModel<T> {
    type Data = T;

    fn row_count(&self) -> usize {
        self.entries.borrow().len()
    }

    fn row_data(&self, row: usize) -> Option<T> {
        self.entries
            .borrow()
            .get(row)
            .map(|entry| (self.apply)(&entry.item, entry.motion))
    }

    fn model_tracker(&self) -> &dyn ModelTracker {
        &self.notify
    }

    fn as_any(&self) -> &dyn core::any::Any {
        self
    }
}

/// Positions (values) forming one longest strictly increasing subsequence.
fn longest_increasing(values: &[usize]) -> Vec<usize> {
    let mut tails: Vec<usize> = Vec::new(); // index into values
    let mut previous: Vec<Option<usize>> = vec![None; values.len()];
    for (i, &value) in values.iter().enumerate() {
        let at = tails.partition_point(|&t| values[t] < value);
        previous[i] = at.checked_sub(1).map(|p| tails[p]);
        if at == tails.len() {
            tails.push(i);
        } else {
            tails[at] = i;
        }
    }
    let mut out = Vec::with_capacity(tails.len());
    let mut cursor = tails.last().copied();
    while let Some(i) = cursor {
        out.push(values[i]);
        cursor = previous[i];
    }
    out.reverse();
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn model() -> MotionListModel<(SharedString, RowMotion)> {
        MotionListModel::new(
            |row: &(SharedString, RowMotion)| row.0.clone(),
            |row, motion| (row.0.clone(), motion),
        )
    }

    fn rows(keys: &[&str]) -> Vec<(SharedString, RowMotion)> {
        keys.iter()
            .map(|key| (SharedString::from(*key), RowMotion::default()))
            .collect()
    }

    fn shown(model: &MotionListModel<(SharedString, RowMotion)>) -> Vec<(String, RowMotion)> {
        (0..model.row_count())
            .map(|i| {
                let (key, motion) = model.row_data(i).unwrap();
                (key.to_string(), motion)
            })
            .collect()
    }

    #[test]
    fn longest_increasing_keeps_the_most_rows_in_place() {
        assert_eq!(longest_increasing(&[0, 1, 2]), vec![0, 1, 2]);
        assert_eq!(longest_increasing(&[2, 0, 1]), vec![0, 1]);
        assert_eq!(longest_increasing(&[]), Vec::<usize>::new());
    }

    #[test]
    fn first_items_are_settled_and_a_same_refresh_changes_nothing() {
        let model = model();
        model.set_items(rows(&["a", "b"]));
        model.set_items(rows(&["a", "b"]));
        assert!(
            shown(&model)
                .iter()
                .all(|(_, m)| *m == RowMotion::default())
        );
    }

    #[test]
    fn insert_remove_and_reorder_are_marked_by_identity() {
        let model = model();
        model.set_items(rows(&["a", "b", "c"]));
        model.set_items(rows(&["a", "x", "c"]));
        let now = shown(&model);
        let keys: Vec<&str> = now.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(keys, ["a", "x", "b", "c"]);
        assert!(now[1].1.entering);
        assert!(now[2].1.leaving);
        assert_eq!(now[3].1, RowMotion::default());

        assert!(model.finish_exit("b"));
        assert!(!model.finish_exit("b"));
        model.set_items(rows(&["c", "a", "x"]));
        let now = shown(&model);
        let keys: Vec<&str> = now.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(keys, ["c", "a", "x"]);
        // c moved from the third row to the first; a and x stay in place.
        assert_eq!(now[0].1.moved_from, 2.0);
        assert_eq!(now[1].1, RowMotion::default());
        assert_eq!(now[2].1, RowMotion::default());
    }

    #[test]
    fn a_leaving_row_that_comes_back_stops_leaving() {
        let model = model();
        model.set_items(rows(&["a", "b"]));
        model.set_items(rows(&["a"]));
        assert!(model.motion("b").unwrap().leaving);
        model.set_items(rows(&["a", "b"]));
        assert_eq!(model.motion("b"), Some(RowMotion::default()));
        assert!(!model.finish_exit("b"));
    }
}

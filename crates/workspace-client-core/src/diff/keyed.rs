use std::{
    borrow::Borrow,
    collections::{HashMap, HashSet},
    fmt,
    hash::Hash,
    sync::Arc,
};

/// An operation's indices refer to the current list after preceding operations.
/// A move's destination is an insertion index **after** removing its source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RowOp<K, T> {
    Remove { key: K, index: usize },
    Insert { key: K, index: usize, row: Arc<T> },
    Move { key: K, from: usize, to: usize },
    Update { key: K, index: usize, row: Arc<T> },
}

/// Sequential operations against the previous projection, not a reset.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChangeSet<K, T> {
    operations: Vec<RowOp<K, T>>,
}

impl<K, T> ChangeSet<K, T> {
    pub fn operations(&self) -> &[RowOp<K, T>] {
        &self.operations
    }

    pub fn is_empty(&self) -> bool {
        self.operations.is_empty()
    }
}

impl<K, T> Default for ChangeSet<K, T> {
    fn default() -> Self {
        Self {
            operations: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiffError<K> {
    DuplicateKey(K),
}

impl<K: fmt::Debug> fmt::Display for DiffError<K> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::DuplicateKey(key) => write!(formatter, "duplicate row key: {key:?}"),
        }
    }
}

impl<K: fmt::Debug> std::error::Error for DiffError<K> {}

/// An ordered projection with one immutable allocation per current row.
#[derive(Debug)]
pub struct KeyedRows<K, T> {
    rows: Vec<(K, Arc<T>)>,
    positions: HashMap<K, usize>,
}

impl<K, T> Default for KeyedRows<K, T> {
    fn default() -> Self {
        Self {
            rows: Vec::new(),
            positions: HashMap::new(),
        }
    }
}

impl<K, T> KeyedRows<K, T> {
    pub fn rows(&self) -> &[(K, Arc<T>)] {
        &self.rows
    }
}

impl<K: Eq + Hash, T> KeyedRows<K, T> {
    pub fn get(&self, key: &K) -> Option<&Arc<T>> {
        self.positions.get(key).map(|&index| &self.rows[index].1)
    }
}

impl<K: Clone + Eq + Hash, T: PartialEq> KeyedRows<K, T> {
    /// Reconcile one complete projection. Duplicate keys leave the old list
    /// untouched. Equal rows keep their previous Arc, even when reordered.
    pub fn reconcile(
        &mut self,
        incoming: impl IntoIterator<Item = (K, T)>,
    ) -> Result<ChangeSet<K, T>, DiffError<K>> {
        self.reconcile_rows(incoming)
    }

    /// Reconcile a derived projection that already shares row allocations.
    pub fn reconcile_shared(
        &mut self,
        incoming: impl IntoIterator<Item = (K, Arc<T>)>,
    ) -> Result<ChangeSet<K, T>, DiffError<K>> {
        self.reconcile_rows(incoming)
    }

    fn reconcile_rows<V: Borrow<T> + Into<Arc<T>>>(
        &mut self,
        incoming: impl IntoIterator<Item = (K, V)>,
    ) -> Result<ChangeSet<K, T>, DiffError<K>> {
        let incoming: Vec<_> = incoming.into_iter().collect();
        let same_order = incoming.len() == self.rows.len()
            && incoming.iter().zip(&self.rows).all(|(a, b)| a.0 == b.0);
        let mut changes = ChangeSet::default();
        if same_order {
            // The installed key list is unique. Most refreshes keep its order.
            for (index, ((key, value), (_, row))) in
                incoming.into_iter().zip(&mut self.rows).enumerate()
            {
                if value.borrow() != row.as_ref() {
                    let replacement = value.into();
                    *row = Arc::clone(&replacement);
                    changes.operations.push(RowOp::Update {
                        key,
                        index,
                        row: replacement,
                    });
                }
            }
            return Ok(changes);
        }

        let mut keys = HashSet::with_capacity(incoming.len());
        for (key, _) in &incoming {
            if !keys.insert(key) {
                return Err(DiffError::DuplicateKey(key.clone()));
            }
        }

        let mut ordered = Vec::with_capacity(self.rows.len());
        for (index, (key, _)) in self.rows.iter().enumerate() {
            if keys.contains(key) {
                ordered.push(key.clone());
            } else {
                changes.operations.push(RowOp::Remove {
                    key: key.clone(),
                    index,
                });
            }
        }
        changes.operations.reverse();

        let retained: Vec<_> = incoming
            .iter()
            .enumerate()
            .filter_map(|(index, (key, _))| {
                self.positions.get(key).map(|&old_index| (index, old_index))
            })
            .collect();
        let anchors = ordered_anchors(&retained, incoming.len());

        // Reorder only retained keys. Work right to left so each moved key
        // can be placed immediately before its retained successor.
        let mut successor = None;
        for &(index, _) in retained.iter().rev() {
            let key = &incoming[index].0;
            if !anchors[index] {
                let position = |rows: &[K], key: &K| {
                    rows.iter()
                        .position(|candidate| candidate == key)
                        .expect("retained key in the operation plan")
                };
                let from = position(&ordered, key);
                ordered.remove(from);
                let to = successor.map_or(ordered.len(), |next| position(&ordered, next));
                ordered.insert(to, key.clone());
                if from != to {
                    changes.operations.push(RowOp::Move {
                        key: key.clone(),
                        from,
                        to,
                    });
                }
            }
            successor = Some(key);
        }

        // Fill holes in ascending order, then update at final indices.
        let mut final_rows = Vec::with_capacity(incoming.len());
        let mut updates = Vec::new();
        for (index, (key, value)) in incoming.into_iter().enumerate() {
            let row = match self.get(&key) {
                Some(old) if value.borrow() == old.as_ref() => Arc::clone(old),
                Some(_) => {
                    let row = value.into();
                    updates.push(RowOp::Update {
                        key: key.clone(),
                        index,
                        row: Arc::clone(&row),
                    });
                    row
                }
                None => {
                    let row = value.into();
                    changes.operations.push(RowOp::Insert {
                        key: key.clone(),
                        index,
                        row: Arc::clone(&row),
                    });
                    row
                }
            };
            final_rows.push((key, row));
        }
        changes.operations.extend(updates);
        self.positions = final_rows
            .iter()
            .enumerate()
            .map(|(index, (key, _))| (key.clone(), index))
            .collect();
        self.rows = final_rows;
        Ok(changes)
    }
}

/// Mark one deterministic longest increasing subsequence of old row positions.
fn ordered_anchors(retained: &[(usize, usize)], new_len: usize) -> Vec<bool> {
    let mut tails = Vec::<usize>::new();
    let mut predecessor = vec![None; retained.len()];
    for (i, &(_, old_index)) in retained.iter().enumerate() {
        let length = tails.partition_point(|&j| retained[j].1 < old_index);
        predecessor[i] = length.checked_sub(1).map(|j| tails[j]);
        if length == tails.len() {
            tails.push(i);
        } else {
            tails[length] = i;
        }
    }
    let mut anchors = vec![false; new_len];
    let mut at = tails.last().copied();
    while let Some(i) = at {
        anchors[retained[i].0] = true;
        at = predecessor[i];
    }
    anchors
}

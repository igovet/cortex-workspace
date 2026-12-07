use super::{ChangeSet, DiffError, KeyedRows, Notifier, RowOp};
use std::{cell::RefCell, rc::Rc, sync::Arc};

fn replay<K: PartialEq + Clone + std::fmt::Debug, T>(
    rows: &mut Vec<(K, Arc<T>)>,
    changes: &ChangeSet<K, T>,
) {
    for operation in changes.operations() {
        match operation {
            RowOp::Remove { key, index } => assert_eq!(&rows.remove(*index).0, key),
            RowOp::Insert { key, index, row } => {
                assert!(!rows.iter().any(|(existing, _)| existing == key));
                rows.insert(*index, (key.clone(), Arc::clone(row)));
            }
            RowOp::Move { key, from, to } => {
                let entry = rows.remove(*from);
                assert_eq!(&entry.0, key);
                rows.insert(*to, entry);
            }
            RowOp::Update { key, index, row } => {
                assert_eq!(&rows[*index].0, key);
                rows[*index].1 = Arc::clone(row);
            }
        }
    }
}

#[test]
fn unchanged_read_keeps_rows_and_sends_no_notification() {
    type Record = (u32, String);
    let read = r#"[[1,"one"],[2,"two"]]"#;
    let parse = || serde_json::from_str::<Vec<Record>>(read).unwrap();
    let mut rows = KeyedRows::default();
    let calls = Rc::new(RefCell::new(Vec::new()));
    let output = Rc::clone(&calls);
    let mut notifier = Notifier::new(move |changes: &ChangeSet<u32, String>| {
        output.borrow_mut().push(changes.operations().len());
    });

    notifier.notify(&rows.reconcile(parse()).unwrap());
    assert_eq!(*calls.borrow(), [2]);
    let first = rows.rows().to_vec();
    let backing = rows.rows().as_ptr();
    let no_change = rows.reconcile(parse()).unwrap();
    assert!(no_change.is_empty());
    assert_eq!(rows.rows().as_ptr(), backing);
    notifier.notify(&no_change);
    assert_eq!(*calls.borrow(), [2]);
    for ((_, before), (_, after)) in first.iter().zip(rows.rows()) {
        assert!(Arc::ptr_eq(before, after));
    }

    let second = rows
        .reconcile([(1, "changed".into()), (2, "two".into())])
        .unwrap();
    assert!(matches!(
        second.operations(),
        [RowOp::Update {
            key: 1,
            index: 0,
            ..
        }]
    ));
    assert!(!Arc::ptr_eq(&first[0].1, rows.get(&1).unwrap()));
    assert!(Arc::ptr_eq(&first[1].1, rows.get(&2).unwrap()));
    notifier.notify(&second);
    assert_eq!(*calls.borrow(), [2, 1]);
}

#[test]
fn mixed_operations_replay_in_order_and_keep_reordered_identity() {
    let mut rows = KeyedRows::default();
    rows.reconcile([(1, "one"), (2, "two"), (3, "three"), (4, "four")])
        .unwrap();
    let mut adapter = rows.rows().to_vec();
    let before = Arc::clone(rows.get(&4).unwrap());
    let changes = rows
        .reconcile([(4, "four"), (1, "new one"), (5, "five")])
        .unwrap();
    assert!(matches!(
        changes.operations(),
        [
            RowOp::Remove { key: 3, index: 2 },
            RowOp::Remove { key: 2, index: 1 },
            RowOp::Move { .. },
            RowOp::Insert {
                key: 5,
                index: 2,
                ..
            },
            RowOp::Update {
                key: 1,
                index: 1,
                ..
            },
        ]
    ));
    replay(&mut adapter, &changes);
    assert_eq!(&adapter, rows.rows());
    assert!(Arc::ptr_eq(&before, &adapter[0].1));
    for ((_, applied), (_, installed)) in adapter.iter().zip(rows.rows()) {
        assert!(Arc::ptr_eq(applied, installed));
    }
}

#[test]
fn duplicates_leave_previous_rows_and_index_untouched() {
    let mut rows = KeyedRows::default();
    rows.reconcile([(1, "one"), (2, "two")]).unwrap();
    let before = Arc::clone(rows.get(&1).unwrap());
    assert_eq!(
        rows.reconcile([(1, "changed"), (1, "duplicate")]),
        Err(DiffError::DuplicateKey(1))
    );
    assert!(Arc::ptr_eq(&before, rows.get(&1).unwrap()));
    assert_eq!(rows.rows().len(), 2);
    assert_eq!(rows.get(&2).unwrap().as_ref(), &"two");
}

#[test]
fn prepend_and_removal_do_not_move_retained_rows() {
    let mut rows = KeyedRows::default();
    let allocation = Arc::new("one");
    rows.reconcile_shared([(1, Arc::clone(&allocation)), (2, Arc::new("two"))])
        .unwrap();
    let changes = rows.reconcile([(0, "zero"), (1, "one")]).unwrap();
    assert!(matches!(
        changes.operations(),
        [
            RowOp::Remove { key: 2, index: 1 },
            RowOp::Insert {
                key: 0,
                index: 0,
                ..
            }
        ]
    ));
    assert!(Arc::ptr_eq(&allocation, rows.get(&1).unwrap()));
}

#[test]
fn permutation_moves_match_the_longest_ordered_subsequence() {
    fn verify(order: &mut [usize], start: usize) {
        if start < order.len() {
            for i in start..order.len() {
                order.swap(start, i);
                verify(order, start + 1);
                order.swap(start, i);
            }
            return;
        }

        let mut rows = KeyedRows::default();
        rows.reconcile((0..order.len()).map(|key| (key, key)))
            .unwrap();
        let mut adapter = rows.rows().to_vec();
        let changes = rows.reconcile(order.iter().map(|&key| (key, key))).unwrap();
        replay(&mut adapter, &changes);
        assert!(adapter.iter().map(|(key, _)| key).eq(order.iter()));
        let mut lengths = vec![1; order.len()];
        for i in 0..order.len() {
            for j in 0..i {
                if order[j] < order[i] {
                    lengths[i] = lengths[i].max(lengths[j] + 1);
                }
            }
        }
        let minimum_moves = order.len() - lengths.into_iter().max().unwrap_or_default();
        assert_eq!(changes.operations().len(), minimum_moves, "{order:?}");
        assert!(changes
            .operations()
            .iter()
            .all(|op| matches!(op, RowOp::Move { .. })));
    }

    verify(&mut [0, 1, 2, 3, 4], 0);
}

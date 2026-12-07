// Reuse the framed fixture peer to exercise the actual background parser and store.
include!("store_view_data.rs");

#[test]
fn repeated_recorded_board_has_no_row_changes_and_keeps_identity() {
    let peer = Peer::new();
    let (client, mut inbox, mut store) = setup(&peer);
    let read = || ClientRequest::Board { project: project() };
    let notifications = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let observed = notifications.clone();
    let mut notifier = workspace_client_core::diff::Notifier::new(
        move |_: &workspace_client_core::diff::ChangeSet<SprintId, Sprint>| {
            observed.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        },
    );
    let first = apply(&client, &mut inbox, &mut store, read());
    assert!(first.rows_changed());
    notifier.notify(&first.board.unwrap().sprints);
    assert_eq!(notifications.load(std::sync::atomic::Ordering::SeqCst), 1);
    let key = project();
    let id = SprintId::from("planning");
    let held = store.snapshot().projects[&key]
        .sprints
        .get(&id)
        .unwrap()
        .clone();
    let second = apply(&client, &mut inbox, &mut store, read());
    assert!(!second.rows_changed());
    if let Some(board) = second.board {
        notifier.notify(&board.sprints);
    }
    assert_eq!(notifications.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert!(Arc::ptr_eq(
        &held,
        store.snapshot().projects[&key].sprints.get(&id).unwrap()
    ));
}

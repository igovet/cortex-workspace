use super::*;
use crate::shell::seed::{self, demo, task};
use workspace_client_core::{client::SubmitError, model::WorkerStatus};

fn seeded(seed: &Seed) -> ClientIndex {
    let mut client = ClientIndex::new("local", None);
    for event in seed.events() {
        client.accept(&event);
    }
    client
}

/// One board's task changes, relative to the rows the test keeps for it.
fn board(
    seed: &Seed,
    project: &str,
    rows: &mut KeyedRows<TaskId, Task>,
    tasks: Vec<Task>,
) -> Event {
    Event::Store(Box::new(StoreChanges {
        board: Some(BoardChanges {
            project: seed.key(project),
            tasks: rows
                .reconcile(tasks.into_iter().map(|task| (task.id.clone(), task)))
                .unwrap(),
            sprints: ChangeSet::default(),
            overlays: ChangeSet::default(),
            metadata_changed: false,
        }),
        ..StoreChanges::default()
    }))
}

fn connection(state: ConnectionState) -> Event {
    Event::State(StartupState::Connection(ConnectionInfo {
        state,
        reason: None,
        path: None,
    }))
}

#[test]
fn seeded_boards_build_the_shared_index() {
    let client = seeded(&demo());
    assert!(client.connected() && client.loaded() && client.settled());
    assert!(!client.out_of_step());
    assert_eq!(client.project_count(), 2);
    let projects = client.projects();
    assert_eq!(
        projects
            .iter()
            .map(|p| p.project.name.as_str())
            .collect::<Vec<_>>(),
        ["Alpha", "Beta"]
    );
    assert_eq!(projects[0].views.len(), 4);
    assert_eq!(projects[0].sprints.len(), 1);
    assert!(projects[0].confirmed && !projects[0].offline);
    let home = client.home();
    assert_eq!(home.working.len(), 2, "t1 and t2 work");
    assert_eq!(
        home.attention.len(),
        2,
        "t3 needs the owner, t5 waits for review"
    );
    assert_eq!(client.inbox().len(), 2);
    assert_eq!(
        client.task("t3").unwrap().title(),
        "Answer the schema question"
    );
    assert_eq!(client.machine().unwrap().name, "This computer");
}

#[test]
fn a_live_worker_session_reaches_task_selectors_without_a_board_refresh() {
    let mut seed = demo();
    seed.conversations[0]
        .2
        .as_mut()
        .expect("demo conversation session")
        .workers[1]
        .status = WorkerStatus::Working;

    let mut client = seeded(&seed);
    let view = client.task("t3").expect("schema task");
    assert_eq!(view.running, 1);
    assert!(!client.unseen(&seed.key("alpha"), "t:t3"));

    // A session-only update must invalidate the selector mirror as soon as the
    // reviewer disappears; the next board reply is not required to clear it.
    let execution = seed::execution("alpha", "t3");
    let mut settled = client
        .conversation(&execution)
        .and_then(|conversation| conversation.session.as_deref())
        .expect("installed session")
        .clone();
    settled.workers.clear();
    client.accept(&Event::Store(Box::new(StoreChanges {
        session: Some(std::sync::Arc::new(settled)),
        ..StoreChanges::default()
    })));
    assert_eq!(client.task("t3").expect("schema task").running, 0);
    assert!(!client.unseen(&seed.key("alpha"), "t:t3"));
}

#[test]
fn a_session_answer_retires_the_board_question_without_another_snapshot() {
    let mut client = seeded(&demo());
    let execution = seed::execution("alpha", "t3");
    assert!(client.task("t3").unwrap().owner_decision.is_some());
    let mut session = client
        .conversation(&execution)
        .unwrap()
        .session
        .as_deref()
        .unwrap()
        .clone();
    session.decisions.clear();
    client.accept(&Event::Store(Box::new(StoreChanges {
        decisions_changed: Some(execution),
        session: Some(Arc::new(session)),
        ..StoreChanges::default()
    })));
    assert!(client.task("t3").unwrap().owner_decision.is_none());
}

#[test]
fn reconnect_and_execution_replacement_discard_the_worker_mirror() {
    let mut seed = demo();
    seed.conversations[0].2.as_mut().unwrap().workers[1].status = WorkerStatus::Working;
    let mut client = seeded(&seed);
    let execution = seed::execution("alpha", "t3");
    let project = &execution.task.project;
    let tasks = &seed.boards[0].1;
    client.accept(&Event::MachineReadsStarted {
        new_connection: true,
    });
    client.accept(&seed.board_update("alpha", tasks));
    assert_eq!(client.task("t3").unwrap().running, 0);
    assert!(client.conversation(&execution).unwrap().session.is_none());
    assert!(!client.unseen(project, "t:t3"));

    client.accept(&Event::Store(Box::new(StoreChanges {
        session: seed.conversations[0].2.clone().map(Arc::new),
        ..StoreChanges::default()
    })));
    assert_eq!(client.task("t3").unwrap().running, 1);
    let mut replaced = tasks.clone();
    replaced[2].execution_id = Some("new-run".into());
    client.accept(&seed.board_update("alpha", &replaced));
    client.accept(&Event::Store(Box::new(StoreChanges {
        session: seed.conversations[0].2.clone().map(Arc::new),
        ..StoreChanges::default()
    })));
    assert_eq!(client.task("t3").unwrap().running, 0);
    assert!(client.snapshot().projects[project].session(&execution).is_none());
    assert!(client.conversation(&execution).is_none());
}

#[test]
fn boards_are_asked_for_once_per_connection() {
    let seed = demo();
    let mut client = ClientIndex::new("local", None);
    let events = seed.events();
    // The connection, the machine and the project list.
    for event in &events[..3] {
        client.accept(event);
    }
    let wanted = client.take_wanted_boards();
    assert_eq!(wanted, [seed.key("alpha"), seed.key("beta")]);
    assert!(client.take_wanted_boards().is_empty(), "asked for once");
    client.board_not_requested(seed.key("beta"));
    assert_eq!(
        client.take_wanted_boards(),
        [seed.key("beta")],
        "a full queue asks again"
    );

    client.accept(&connection(ConnectionState::Disconnected));
    assert!(
        client.take_wanted_boards().is_empty(),
        "nothing is read while offline"
    );
    client.accept(&connection(ConnectionState::Connected));
    client.accept(&Event::MachineReadsStarted {
        new_connection: true,
    });
    assert_eq!(
        client.take_wanted_boards().len(),
        2,
        "a new connection reads every board again"
    );
}

#[test]
fn the_list_settles_once_every_board_is_read_or_nothing_more_will_come() {
    let seed = demo();
    let mut client = ClientIndex::new("local", None);
    let events = seed.events();
    for event in &events[..4] {
        client.accept(event);
    }
    assert!(client.loaded());
    assert!(!client.settled(), "the boards are still being read");
    client.accept(&events[4]);
    assert!(!client.settled(), "one board of two");
    client.accept(&events[5]);
    assert!(client.settled());

    let mut offline = ClientIndex::new("local", None);
    offline.accept(&connection(ConnectionState::Disconnected));
    assert!(offline.settled() && offline.unreachable());

    let mut failed = ClientIndex::new("local", None);
    for event in &events[..4] {
        failed.accept(event);
    }
    failed.accept(&Event::RequestFailed(ClientError::Unavailable {
        reason: "board read failed".into(),
    }));
    assert!(failed.settled());
    assert_eq!(failed.read_issue(), Some("board read failed"));
}

#[test]
fn offline_refresh_preserves_read_failures_until_reconnect() {
    let mut client = seeded(&demo());
    client.accept(&connection(ConnectionState::Disconnected));
    client.accept(&Event::RequestFailed(ClientError::Disconnected));
    assert!(client.unreachable());
    assert_eq!(client.read_issue(), None);

    client.accept(&Event::RequestFailed(ClientError::Refused {
        code: "busy".into(),
        message: "Store busy".into(),
    }));
    client.accept(&Event::RequestFailed(ClientError::Disconnected));
    assert_eq!(client.read_issue(), Some("Store busy"));
    client.accept(&connection(ConnectionState::Connected));
    client.accept(&Event::MachineReadsStarted {
        new_connection: true,
    });
    assert!(!client.unreachable());
    assert_eq!(client.read_issue(), None);
    client.accept(&Event::MachineReadsFinished {
        registry_read: true,
    });
    assert!(client.loaded());
}

#[test]
fn rows_out_of_step_are_noticed() {
    let mut list: Vec<(&str, Arc<u8>)> = Vec::new();
    let mut keyed = KeyedRows::default();
    assert!(apply_rows(
        &mut list,
        &keyed.reconcile([("a", 1u8), ("b", 2)]).unwrap()
    ));
    assert_eq!(list.iter().map(|(k, _)| *k).collect::<Vec<_>>(), ["a", "b"]);
    assert!(apply_rows(
        &mut list,
        &keyed.reconcile([("b", 3u8), ("a", 1)]).unwrap()
    ));
    assert_eq!(
        list.iter().map(|(k, r)| (*k, **r)).collect::<Vec<_>>(),
        [("b", 3), ("a", 1)]
    );
    // The same removal again no longer fits the list.
    let removal = keyed.reconcile([("b", 3u8)]).unwrap();
    assert!(apply_rows(&mut list, &removal));
    assert!(!apply_rows(&mut list, &removal), "index past the end");
}

#[test]
fn a_new_change_is_unseen_until_its_row_is_opened_and_the_marks_are_kept() {
    let seed = demo();
    let mut client = ClientIndex::new("local", None);
    for event in seed.events() {
        client.accept(&event);
    }
    let alpha = seed.key("alpha");
    assert!(
        !client.unseen(&alpha, "t:t1"),
        "the first read is the baseline"
    );
    let marks = client.legacy_marks().expect("marks of this machine");

    // Re-apply alpha's board with t1 now asking the owner.
    let (_, tasks, _) = &seed.boards[0];
    let mut rows = KeyedRows::default();
    rows.reconcile(tasks.iter().map(|t| (t.id.clone(), t.clone())))
        .unwrap();
    let mut changed = tasks.clone();
    changed[0] = task("t1", "alpha", "Fix the login form", "needs_you", None);
    client.accept(&board(&seed, "alpha", &mut rows, changed));
    assert!(client.unseen(&alpha, "t:t1"));
    assert!(!client.unseen(&alpha, "t:t3"), "unchanged rows stay seen");

    // Opening the task marks it seen.
    let key = client.task("t1").unwrap().key.clone();
    assert!(client.set_open(Some(VisibleRow::Task(key))));
    assert!(!client.unseen(&alpha, "t:t1"));
    let after = client.legacy_marks().unwrap();
    assert_ne!(after, marks, "the opened change is remembered");

    // A restart with the stored marks does not show the opened change again.
    let mut later = demo();
    later.boards[0].1[0] = task("t1", "alpha", "Fix the login form", "needs_you", None);
    let mut restored = ClientIndex::new("local", Some(&after));
    for event in later.events() {
        restored.accept(&event);
    }
    assert!(!restored.unseen(&alpha, "t:t1"));
    // Without the stored marks the same state is the new baseline, also seen.
    let fresh = seeded(&later);
    assert!(!fresh.unseen(&alpha, "t:t1"));
}

#[test]
fn a_lost_follow_retries_once_until_a_page_arrives() {
    let mut client = seeded(&demo());
    let execution = seed::execution("alpha", "t1");
    for id in [1, 2, 3] {
        assert!(client.want_follow(&execution));
        client.accept(&Event::HistoryReady(SubscriptionId(id), execution.clone()));
        if id == 2 {
            let mut page = Seed::new("local");
            page.conversations.push((
                execution.clone(),
                vec![seed::row("m1", "user", "First words")],
                None,
            ));
            for event in page.conversation_events() {
                client.accept(&event);
            }
        }
        client.accept(&Event::HistoryEnded(
            SubscriptionId(id),
            Some(ClientError::Disconnected),
        ));
    }
    assert!(!client.want_follow(&execution));
}

#[test]
fn resync_reopens_only_the_follow_that_ended() {
    let mut client = seeded(&demo());
    let execution = seed::execution("alpha", "t1");
    assert!(client.want_follow(&execution));
    client.accept(&Event::HistoryReady(SubscriptionId(1), execution.clone()));
    client.accept(&Event::Store(Box::new(StoreChanges {
        effects: vec![StoreEffect::Refresh {
            scope: ReadScope::Project(execution.task.project.clone()),
            reason: RefreshReason::ResyncRequired,
        }],
        ..StoreChanges::default()
    })));
    assert!(!client.want_follow(&execution));
    client.accept(&Event::HistoryEnded(SubscriptionId(1), None));
    assert!(client.want_follow(&execution));
    client.accept(&Event::HistoryReady(SubscriptionId(2), execution.clone()));
    client.accept(&Event::HistoryEnded(SubscriptionId(1), None));
    assert_eq!(client.following(), Some(&execution));
}

/// A quick A then B switch: the transport answers A's follow, ends A's stream when B's
/// follow replaces it, then answers B. A's stream and its end never stand in for B.
#[test]
fn a_stale_stream_and_its_end_never_stand_in_for_the_task_on_view() {
    let mut client = seeded(&demo());
    let (a, b) = (
        seed::execution("alpha", "t1"),
        seed::execution("alpha", "t2"),
    );
    assert!(client.want_follow(&a));
    assert!(
        client.want_follow(&b),
        "B replaces A before A's stream is ready"
    );
    client.accept(&Event::HistoryReady(SubscriptionId(1), a.clone()));
    assert_eq!(client.take_frame_pull(), None, "A's stream is not B's");
    client.accept(&Event::HistoryEnded(SubscriptionId(1), None));
    assert_eq!(client.following(), Some(&b), "A's end does not end B");
    client.accept(&Event::HistoryReady(SubscriptionId(2), b.clone()));
    assert_eq!(
        client.take_frame_pull(),
        Some(SubscriptionId(2)),
        "B's first frame is pulled"
    );
    assert!(!client.want_follow(&b), "B is followed once");

    // B's first page renders.
    let rows = vec![seed::row("m1", "user", "First words")];
    let mut page = Seed::new("local");
    page.conversations.push((b.clone(), rows, None));
    for event in page.conversation_events() {
        client.accept(&event);
    }
    assert!(client
        .conversation(&b)
        .is_some_and(|c| c.read && c.rows.len() == 1));
    assert_eq!(
        client.take_frame_pull(),
        Some(SubscriptionId(2)),
        "the next frame follows"
    );
    client.accept(&Event::HistoryEnded(SubscriptionId(2), None));
    assert_eq!(client.following(), None, "B's own end ends it");
    assert_eq!(client.take_frame_pull(), None);
}

/// A, B and back to A before any stream is ready: A's first stream (bound for a moment),
/// its end, B's stream and its end, then A's new stream, which replaces the ended one.
#[test]
fn the_latest_stream_of_the_execution_on_view_replaces_an_ended_one() {
    let mut client = seeded(&demo());
    let (a, b) = (
        seed::execution("alpha", "t1"),
        seed::execution("alpha", "t2"),
    );
    assert!(client.want_follow(&a));
    assert!(client.want_follow(&b));
    assert!(client.want_follow(&a));
    client.accept(&Event::HistoryReady(SubscriptionId(1), a.clone()));
    assert_eq!(client.take_frame_pull(), Some(SubscriptionId(1)));
    client.accept(&Event::HistoryEnded(SubscriptionId(1), None));
    assert_eq!(client.following(), None);
    client.accept(&Event::HistoryReady(SubscriptionId(2), b.clone()));
    client.accept(&Event::HistoryEnded(SubscriptionId(2), None));
    assert_eq!(client.take_frame_pull(), None);
    client.accept(&Event::HistoryReady(SubscriptionId(3), a.clone()));
    assert_eq!(client.following(), Some(&a));
    assert_eq!(client.take_frame_pull(), Some(SubscriptionId(3)));
}

/// A follow or a frame the transport did not take is asked again after the next answer,
/// never at once (no request loop while the transport is full).
#[test]
fn a_follow_or_frame_not_admitted_is_asked_again_after_the_next_answer() {
    let seed = demo();
    let mut client = seeded(&seed);
    let a = seed::execution("alpha", "t1");
    assert!(client.want_follow(&a));
    client.accept(&Event::FollowNotAdmitted(a.clone(), SubmitError::Full));
    assert!(!client.want_follow(&a), "not at once");
    client.accept(&seed.events()[0]);
    assert!(client.want_follow(&a), "after an answer");

    client.accept(&Event::HistoryReady(SubscriptionId(4), a.clone()));
    assert_eq!(client.take_frame_pull(), Some(SubscriptionId(4)));
    client.accept(&Event::FrameNotAdmitted(
        SubscriptionId(4),
        SubmitError::Full,
    ));
    assert_eq!(client.take_frame_pull(), None, "not at once");
    client.accept(&Event::Settings(Ok(seed::settings_reply())));
    assert_eq!(
        client.take_frame_pull(),
        Some(SubscriptionId(4)),
        "after an answer"
    );
    client.accept(&Event::FollowNotAdmitted(
        seed::execution("alpha", "t2"),
        SubmitError::Full,
    ));
    assert_eq!(
        client.following(),
        Some(&a),
        "another execution's refusal changes nothing"
    );
}

#[test]
fn a_machine_without_projects_is_loaded_and_settled() {
    let client = seeded(&Seed::new("local"));
    assert!(client.loaded() && client.settled());
    assert_eq!(client.project_count(), 0);
    assert!(client.projects().is_empty());
    let _ = seed::project("x", "X");
}

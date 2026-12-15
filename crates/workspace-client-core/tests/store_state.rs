use serde_json::json;
use std::{cell::RefCell, collections::HashMap, rc::Rc, sync::Arc};
use workspace_client_core::{
    diff::{Notifier, RowOp},
    model::*,
    store::{
        facts_order::*, live_graph::*, plan_graph::*, selectors::*, sends::*, session_model::*,
        sidebar_seen::*, stable::history_keys, unseen::*, *,
    },
};
use workspace_protocol::{
    core::{MutationOutcome, MutationReceipt, Protocol},
    events::{DeltaBatch, DeltaOperation, EntityChange, EntityKind, PublicEntity, StreamKey},
    read::{QueryReply, ReadPage, ReadReply},
    sidebar::{Mark, Snapshot},
};

fn version(n: i64) -> Version {
    Version::new(n).unwrap()
}

fn key() -> ProjectKey {
    ProjectKey {
        machine_id: "local".into(),
        project_id: "p".into(),
    }
}

fn task_key() -> TaskKey {
    TaskKey {
        project: key(),
        task_id: "a".into(),
    }
}

fn read(scope: ReadScope, order: u64) -> ReadIdentity {
    ReadIdentity {
        scope,
        order,
        connection_generation: 1,
        service_generation: Some("generation".into()),
        version: None,
        high_watermark: None,
    }
}

fn project() -> Project {
    Project {
        id: "p".into(),
        machine_id: "local".into(),
        name: "Project".into(),
        repository: "/example".into(),
        open_branch: Some("main".into()),
        default_branch: Some("main".into()),
        activated: Some(true),
        issue: None,
        issue_cause: None,
    }
}

fn local_machine() -> Machine {
    Machine {
        id: "local".into(),
        name: "This machine".into(),
        kind: MachineKind::Local,
        connection: ConnectionInfo {
            state: ConnectionState::Connected,
            reason: None,
            path: None,
        },
        capabilities: None,
        facts: None,
    }
}

fn store() -> WorkspaceStore {
    let mut store = WorkspaceStore::default();
    store
        .register_projects(&key().machine_id, vec![project()])
        .unwrap();
    store
        .apply(StoreInput::Machine {
            read: read(ReadScope::Machine("local".into()), 1),
            machine: Box::new(local_machine()),
        })
        .unwrap();
    store
}

fn native_task(id: &str, title: &str, ver: i64) -> TaskProjection {
    serde_json::from_value(json!({
        "taskId":id, "description":"A saved task", "title":title, "titleAvailability":"available",
        "version":ver.to_string(), "executionId":null, "phase":"not_started","runtimeState":null,
        "executionState":"not_started","waitReason":null,"lastConfirmedAt":null,"coordinatorRoute":null,"warnings":[]
    })).unwrap()
}

fn board(
    store: &mut WorkspaceStore,
    order: u64,
    watermark: i64,
    tasks: Vec<TaskProjection>,
) -> StoreChanges {
    let reply = ReadReply {
        protocol: Protocol::default(),
        generation: "generation".into(),
        project_id: "p".into(),
        version: version(watermark),
        high_watermark: version(watermark),
        data: QueryReply::Board(ReadPage {
            items: tasks,
            next_cursor: None,
            high_watermark: version(watermark),
            tail_cursor: None,
            prev_cursor: None,
            decision_revision: None,
        }),
    };
    let reply = workspace_protocol::read::BoardSnapshotReply {
        projection: reply,
        board_product: json!({"tasks":{},"sprints":[]}),
    };
    reply.validate().unwrap();
    // Two independent decodes stand in for the channel's already parsed results.
    let parsed = serde_json::from_slice(&serde_json::to_vec(&reply).unwrap()).unwrap();
    store
        .apply(StoreInput::Projection {
            read: read(ReadScope::Project(key()), order),
            update: Box::new(ProjectionUpdate::Board(parsed)),
        })
        .unwrap()
}

#[test]
fn dependency_owner_input_stops_the_sidebar_working_indicator() {
    let mut store = store();
    let mut task = native_task("a", "Dependency", 1);
    task.phase = "execution".into();
    task.runtime_state = Some("EXECUTING".into());
    task.execution_state = "running".into();
    task.orchestration_waits = serde_json::from_value(json!([{
        "revision": "1", "reason": "dependency_handoff_owner_input",
        "nextActor": "owner", "resumeWhen": "owner_message"
    }]))
    .unwrap();
    board(&mut store, 1, 1, vec![task]);
    let mut index = WorkspaceIndex::default();
    index.reconcile(store.snapshot());
    let view = index.task(&task_key()).unwrap();
    assert_eq!(view.running, 0);
    assert_eq!(side_word(view), "Waiting");
    let card = card_fact(view);
    assert_eq!(card.text, "Send an update to unblock the dependency");
    assert_eq!(card.icon, "question");
}

/// The seeded Done card (board.tsx `Card` / selectors.ts `cardFact`): a completed run
/// whose product record says `done` reads Done, not the runtime's "Runtime result"
/// phase (port.ts `overlayTask` drops the phase once the product owns the status). A
/// completed run with no product status still reads its phase.
#[test]
fn product_done_status_replaces_the_runtime_result_phase_on_the_card() {
    let mut store = store();
    let completed = |id: &str, title: &str| {
        let mut task = native_task(id, title, 1);
        task.execution_id = Some(format!("{id}-execution"));
        task.phase = "result".into();
        task.runtime_state = Some("COMPLETED".into());
        task.execution_state = "completed".into();
        task
    };
    let reply = workspace_protocol::read::BoardSnapshotReply {
        projection: ReadReply {
            protocol: Protocol::default(),
            generation: "generation".into(),
            project_id: "p".into(),
            version: version(1),
            high_watermark: version(1),
            data: QueryReply::Board(ReadPage {
                items: vec![completed("a", "Done task"), completed("b", "Review task")],
                next_cursor: None,
                high_watermark: version(1),
                tail_cursor: None,
                prev_cursor: None,
                decision_revision: None,
            }),
        },
        board_product: json!({"tasks":{"a":{"status":"done"}},"sprints":[]}),
    };
    reply.validate().unwrap();
    let parsed = serde_json::from_slice(&serde_json::to_vec(&reply).unwrap()).unwrap();
    store
        .apply(StoreInput::Projection {
            read: read(ReadScope::Project(key()), 1),
            update: Box::new(ProjectionUpdate::Board(parsed)),
        })
        .unwrap();
    let mut index = WorkspaceIndex::default();
    index.reconcile(store.snapshot());
    let done = index.task(&task_key()).unwrap();
    assert_eq!(done.column, ColumnId::Done);
    let card = card_fact(done);
    assert_eq!(card.text, "Done");
    assert_ne!(card.text, "Runtime result");
    let review = index
        .task(&TaskKey {
            project: key(),
            task_id: "b".into(),
        })
        .unwrap();
    assert_eq!(review.column, ColumnId::Review);
    assert_eq!(card_fact(review).text, "Runtime result");
}

#[test]
fn runtime_activity_wait_clears_after_the_board_confirms_execution_again() {
    let mut store = store();
    let mut task = native_task("a", "Awaiting execution", 1);
    task.phase = "execution".into();
    task.runtime_state = Some("EXECUTING".into());
    task.execution_state = "running".into();
    task.warnings.push("execution_activity_unconfirmed".into());
    let mut index = WorkspaceIndex::default();
    board(&mut store, 1, 1, vec![task.clone()]);
    index.reconcile(store.snapshot());
    let view = index.task(&task_key()).unwrap();
    assert_eq!(side_word(view), "Waiting");
    assert_eq!(card_fact(view).text, "Waiting for runtime activity");

    task.version = version(2);
    task.warnings
        .push("activity_waiting_for_worker_session".into());
    board(&mut store, 2, 2, vec![task.clone()]);
    index.reconcile(store.snapshot());
    let specific = index.task(&task_key()).unwrap();
    assert_eq!(
        card_fact(specific).text,
        "Waiting for the runtime to start the worker session"
    );

    task.version = version(3);
    task.warnings.clear();
    board(&mut store, 3, 3, vec![task]);
    index.reconcile(store.snapshot());
    let resumed = index.task(&task_key()).unwrap();
    assert_eq!(side_word(resumed), "Working");
    assert!(resumed.resource_wait.is_none());
}

#[test]
fn machine_board_push_obeys_generation_and_skips_duplicate_reconnect_reads() {
    let mut store = store();
    assert!(store.set_connection_generation(&key().machine_id, 2));
    let mut push = |connection_generation, reason| {
        store
            .apply_board_push(StoreInput::Invalidate {
                scope: ReadScope::Project(key()),
                connection_generation,
                reason,
            })
            .unwrap()
            .effects
    };
    assert!(push(1, RefreshReason::Invalidated).is_empty());
    assert!(push(2, RefreshReason::Reconnected).is_empty());
    assert!(matches!(push(2, RefreshReason::Invalidated).as_slice(),
        [StoreEffect::Refresh { scope: ReadScope::Project(project), .. }] if project == &key()));
}

#[test]
fn current_worker_evidence_overrides_a_same_version_or_history_only_activity_warning() {
    let mut store = store();
    let mut task = native_task("a", "Active review", 1);
    task.execution_id = Some("run".into());
    task.phase = "execution".into();
    task.runtime_state = Some("EXECUTING".into());
    task.execution_state = "running".into();
    task.warnings.push("execution_activity_unconfirmed".into());
    board(&mut store, 1, 1, vec![task.clone()]);

    let execution = ExecutionKey {
        task: task_key(),
        execution_id: "run".into(),
    };
    store
        .apply_session(
            &read(ReadScope::Execution(execution.clone()), 2),
            TaskSession {
                plan: None,
                execution,
                rows: Vec::new(),
                workers: vec![Worker {
                    id: "reviewer".into(),
                    runtime_attempt_id: Some("attempt-1".into()),
                    role: "code-reviewer".into(),
                    role_label: Some("Code reviewer".into()),
                    status: WorkerStatus::Working,
                    goal: "Review the current revision".into(),
                    now: None,
                    waits_for: None,
                    result: None,
                }],
                decisions: Vec::new(),
            },
        )
        .unwrap();

    // A same-version board refresh must retain the session evidence.
    board(&mut store, 2, 1, vec![task.clone()]);
    let mut index = WorkspaceIndex::default();
    index.reconcile(store.snapshot());
    let view = index.task(&task_key()).unwrap();
    assert_eq!(view.running, 1);
    assert_eq!(side_word(view), "Working");
    assert_ne!(card_fact(view).text, "Waiting for runtime activity");

    // A history-only delta advances the task projection and repeats the
    // conservative warning, but must not make the active worker disappear.
    task.version = version(2);
    let delta_changes = delta(&mut store, 2, task.clone(), 1);
    assert!(delta_changes.rows_changed());
    index.reconcile(store.snapshot());
    let view = index.task(&task_key()).unwrap();
    assert_eq!(view.running, 1);
    assert_eq!(side_word(view), "Working");
    assert_ne!(card_fact(view).text, "Waiting for runtime activity");

    // A replacement session has yet to bind. An old working row cannot override this.
    task.version = version(3);
    task.warnings
        .push("activity_waiting_for_worker_session".into());
    board(&mut store, 3, 3, vec![task]);
    index.reconcile(store.snapshot());
    let view = index.task(&task_key()).unwrap();
    assert_eq!(view.running, 0);
    assert_eq!(side_word(view), "Waiting");
    let key_run = ExecutionKey {
        task: task_key(),
        execution_id: "run".into(),
    };
    let roster = store.snapshot().projects[&key()].session(&key_run).unwrap();
    assert_eq!(
        view.display_session(roster).workers[0].status,
        WorkerStatus::Unknown
    );
    assert_eq!(roster.workers[0].status, WorkerStatus::Working);

    // Completion may arrive before the last roster refresh.
    let mut ended = native_task("a", "Active review", 4);
    ended.execution_id = Some("run".into());
    ended.phase = "result".into();
    ended.runtime_state = Some("COMPLETED".into());
    ended.execution_state = "completed".into();
    board(&mut store, 4, 4, vec![ended]);
    index.reconcile(store.snapshot());
    assert_eq!(index.task(&task_key()).unwrap().running, 0);

    let execution = ExecutionKey {
        task: task_key(),
        execution_id: "run".into(),
    };
    assert!(store.snapshot().projects[&key()]
        .session(&execution)
        .is_some());
    assert!(store.set_connection_generation(&key().machine_id, 2));
    assert!(store.snapshot().projects[&key()]
        .session(&execution)
        .is_none());
}

#[test]
fn a_superseded_execution_worker_cannot_override_the_current_activity_wait() {
    let mut store = store();
    let mut task = native_task("a", "Reassigned", 1);
    task.execution_id = Some("old-run".into());
    task.phase = "execution".into();
    task.runtime_state = Some("EXECUTING".into());
    task.execution_state = "running".into();
    task.warnings.push("execution_activity_unconfirmed".into());
    board(&mut store, 1, 1, vec![task.clone()]);

    let old_execution = ExecutionKey {
        task: task_key(),
        execution_id: "old-run".into(),
    };
    store
        .apply_session(
            &read(ReadScope::Execution(old_execution.clone()), 2),
            TaskSession {
                plan: None,
                execution: old_execution,
                rows: Vec::new(),
                workers: vec![Worker {
                    id: "old-worker".into(),
                    runtime_attempt_id: None,
                    role: "reviewer".into(),
                    role_label: None,
                    status: WorkerStatus::Working,
                    goal: "Old execution".into(),
                    now: None,
                    waits_for: None,
                    result: None,
                }],
                decisions: Vec::new(),
            },
        )
        .unwrap();

    // The task starts a new execution while the old worker read is still in
    // the store.  Session pruning must prevent the old worker from masking the
    // current execution's activity warning.
    task.version = version(2);
    task.execution_id = Some("new-run".into());
    board(&mut store, 3, 2, vec![task]);
    let mut index = WorkspaceIndex::default();
    index.reconcile(store.snapshot());
    let view = index.task(&task_key()).unwrap();
    assert_eq!(view.running, 0);
    assert_eq!(side_word(view), "Waiting");
    assert_eq!(card_fact(view).text, "Waiting for runtime activity");
}

#[test]
fn same_confirmed_board_keeps_identity_and_notifies_only_the_changed_row() {
    let mut store = store();
    let mut index = WorkspaceIndex::default();
    let notifications = Rc::new(RefCell::new(Vec::new()));
    let recorded = notifications.clone();
    let mut sink = Notifier::new(
        move |changes: &workspace_client_core::diff::ChangeSet<TaskId, Task>| {
            recorded.borrow_mut().push(changes.operations().len());
        },
    );
    let first = board(
        &mut store,
        1,
        2,
        vec![native_task("a", "A", 1), native_task("b", "B", 2)],
    );
    first.board.unwrap().notify_tasks(&mut sink);
    let first_a = store.snapshot().projects[&key()]
        .tasks
        .get(&TaskId::from("a"))
        .unwrap()
        .clone();
    assert!(store.snapshot().projects[&key()].confirmed());
    index.reconcile(store.snapshot());
    let first_view = index.task(&task_key()).unwrap().clone();

    let duplicate = board(
        &mut store,
        2,
        2,
        vec![native_task("a", "A", 1), native_task("b", "B", 2)],
    );
    assert!(!duplicate.rows_changed());
    duplicate.board.unwrap().notify_tasks(&mut sink);
    assert!(index.reconcile(store.snapshot()).views.is_empty());

    let changed = board(
        &mut store,
        3,
        3,
        vec![native_task("a", "A", 1), native_task("b", "B new", 3)],
    );
    let diff = changed.board.unwrap();
    assert!(
        matches!(diff.tasks.operations(), [RowOp::Update { key, index: 1, .. }] if key.as_str() == "b")
    );
    diff.notify_tasks(&mut sink);
    assert_eq!(&*notifications.borrow(), &[2, 1]);
    assert!(Arc::ptr_eq(
        &first_a,
        store.snapshot().projects[&key()]
            .tasks
            .get(&TaskId::from("a"))
            .unwrap()
    ));
    assert_eq!(
        index.reconcile(store.snapshot()).views.operations().len(),
        1
    );
    assert!(Arc::ptr_eq(&first_view, index.task(&task_key()).unwrap()));
}

fn delta(store: &mut WorkspaceStore, from: i64, row: TaskProjection, base: i64) -> StoreChanges {
    let batch = DeltaBatch {
        generation: "generation".into(),
        stream_key: StreamKey::Project {
            project_id: "p".into(),
        },
        from_sequence: version(from),
        through_sequence: version(from),
        changes: vec![EntityChange {
            kind: EntityKind::Task,
            id: row.task_id.clone(),
            base_version: version(base),
            new_version: row.version,
            operation: DeltaOperation::Upsert(PublicEntity::TaskProjection(row)),
        }],
    };
    store
        .apply(StoreInput::Projection {
            read: read(ReadScope::Project(key()), 4),
            update: Box::new(ProjectionUpdate::Delta(batch)),
        })
        .unwrap()
}

#[test]
fn contiguous_delta_waits_for_board_and_cursor_gap_keeps_confirmed_rows() {
    let mut store = store();
    let scope = ReadScope::Project(key());
    assert_eq!(store.demand(scope.clone()).len(), 2);
    assert!(store.demand(scope.clone()).is_empty());
    assert!(!delta(&mut store, 2, native_task("a", "Patched", 2), 1).rows_changed());
    board(&mut store, 1, 1, vec![native_task("a", "A", 1)]);
    let staged = store.drain_staged_deltas(&key());
    assert_eq!(staged.len(), 1);
    assert_eq!(
        staged[0]
            .as_ref()
            .unwrap()
            .board
            .as_ref()
            .unwrap()
            .tasks
            .operations()
            .len(),
        1
    );
    assert_eq!(
        store.snapshot().projects[&key()]
            .tasks
            .get(&TaskId::from("a"))
            .unwrap()
            .title
            .as_deref(),
        Some("Patched")
    );
    let gap = delta(&mut store, 4, native_task("a", "Not installed", 4), 2);
    assert!(!gap.rows_changed());
    assert!(
        matches!(&gap.effects[..], [StoreEffect::Refresh { scope: got, reason: RefreshReason::ResyncRequired }] if got == &scope)
    );
    assert_eq!(store.snapshot().projects[&key()].status, StoreStatus::Stale);
    assert_eq!(
        store.snapshot().projects[&key()]
            .tasks
            .get(&TaskId::from("a"))
            .unwrap()
            .title
            .as_deref(),
        Some("Patched")
    );
    assert!(!board(&mut store, 0, 0, Vec::new()).rows_changed());
    store.finish_read(&scope, Err("Unavailable".into()));
    assert_eq!(store.snapshot().projects[&key()].tasks.rows().len(), 1);
}

fn facts(rows: &[(&str, &str)]) -> ProjectFacts {
    ProjectFacts {
        repository: ReadState::Unread,
        tasks: rows
            .iter()
            .map(|(id, reason)| TaskOverlay {
                task_id: TaskId::from(*id),
                execution_id: None,
                checkout: None,
                target_branch: None,
                status: None,
                result: None,
                acceptance: None,
                git: None,
                pending_result: None,
                comments: None,
                recorded_edit_paths: None,
                presentation: TaskPresentation::default(),
                review: Some(ReviewFacts {
                    accept: false,
                    reason: Some((*reason).into()),
                    pending: None,
                    acknowledge_open_checks: None,
                    unblock_action: None,
                    workspace_changed: None,
                    next_actor: None,
                    owner_actions: None,
                    asks: None,
                }),
            })
            .collect(),
    }
}

#[test]
fn late_project_facts_preserve_newer_scoped_facts_and_absence() {
    let mut order = FactsReadOrder::default();
    let mut base = facts(&[("a", "old"), ("b", "old")]);
    let a = read(ReadScope::Task(task_key()), 5);
    let mut b_key = task_key();
    b_key.task_id = "b".into();
    let b = read(ReadScope::Task(b_key.clone()), 5);
    base = order
        .install(Some(&base), &a, facts(&[("a", "new")]))
        .unwrap()
        .aggregate;
    let applied = order.install(Some(&base), &b, facts(&[])).unwrap();
    assert_eq!(applied.authority, FactsAuthority::Task(b_key));
    let merged = order
        .install(
            Some(&applied.aggregate),
            &read(ReadScope::Project(key()), 4),
            facts(&[("a", "late"), ("b", "late"), ("c", "read")]),
        )
        .unwrap()
        .aggregate;
    assert_eq!(
        merged
            .tasks
            .iter()
            .map(|row| row.task_id.as_str())
            .collect::<Vec<_>>(),
        ["a", "c"]
    );
    assert_eq!(
        merged.tasks[0].review.as_ref().unwrap().reason.as_deref(),
        Some("new")
    );
    assert!(order
        .install(Some(&merged), &a, facts(&[("b", "foreign")]))
        .is_none());
}

#[test]
fn an_execution_read_without_an_overlay_preserves_confirmed_facts() {
    let execution = ExecutionKey {
        task: task_key(),
        execution_id: "first".into(),
    };
    let mut order = FactsReadOrder::default();
    let mut confirmed = facts(&[("a", "confirmed")]);
    confirmed.tasks[0].execution_id = Some(execution.execution_id.clone());
    let scope = ReadScope::Execution(execution);
    let merged = order
        .install(Some(&confirmed), &read(scope.clone(), 5), facts(&[]))
        .unwrap();
    assert_eq!(merged.aggregate, confirmed);
    assert!(order
        .install(Some(&merged.aggregate), &read(scope, 4), facts(&[]))
        .is_none());
}

fn history(id: &str, sequence: i64) -> HistoryRow {
    serde_json::from_value(json!({
        "historyId":id, "sequence":sequence.to_string(), "revision":sequence.to_string(),
        "kind":"said", "text":"Example", "toolStatus":null, "recordedAt":"2026-01-01T00:00:00Z", "availability":"available"
    })).unwrap()
}

#[test]
fn history_identity_prefers_explicit_ids_and_refuses_ambiguous_legacy_sequences() {
    let previous = [history("", 1), history("", 1)];
    assert_eq!(
        history_keys(&previous, &[history("", 1)]),
        Err("ambiguous_history_sequence")
    );
    assert_eq!(
        history_keys(&previous, &[history("e", 1)]).unwrap(),
        [ConversationKey::History("e".into())]
    );
    assert_eq!(
        history_keys(&[], &[history("e", 1), history("e", 2)]),
        Err("duplicate_history_id")
    );
}

fn seen_row(row: &str, label: &str, open: bool) -> SeenRow {
    SeenRow {
        row: row.into(),
        code: Some(SeenCode(state_code(&[Some(label)]))),
        open,
        finished: true,
        finished_members: Vec::new(),
    }
}

fn seen_input(open_task: bool, open_member: bool) -> UnseenInput {
    UnseenInput {
        project: key(),
        settled: true,
        visible: true,
        rows: vec![
            seen_row("t:a", "result", open_task),
            seen_row("m:a", "member", open_member),
        ],
    }
}

fn read_correlation(effects: Vec<SidebarEffect>) -> u64 {
    match effects.as_slice() {
        [SidebarEffect::Read { correlation, .. }] => *correlation,
        _ => panic!("expected scoped read, got {effects:?}"),
    }
}

fn mark_correlation(effects: Vec<SidebarEffect>, rows: &[&str]) -> u64 {
    match effects.as_slice() {
        [SidebarEffect::Mark {
            correlation,
            baseline: None,
            marks,
            ..
        }] => {
            assert_eq!(
                marks.iter().map(|m| m.row.as_str()).collect::<Vec<_>>(),
                rows
            );
            *correlation
        }
        _ => panic!("expected exact marks, got {effects:?}"),
    }
}

#[test]
fn a_new_peer_does_not_clear_badges_and_a_lost_mark_reads_before_retry() {
    let mut state = UnseenState::default();
    assert!(state.update(seen_input(false, false)).is_empty());
    state.set_availability("local".into(), SidebarAvailability::Shared);
    state.update(seen_input(false, false));
    assert!(state.poll(0, false).is_empty());
    let correlation = read_correlation(state.poll(0, true));
    state.settle(
        &key(),
        correlation,
        Ok(Snapshot {
            initialized: true,
            marks: Vec::new(),
        }),
        0,
    );
    assert!(
        state.poll(0, true).is_empty(),
        "a second peer skips baseline"
    );
    let task = UnseenKey {
        project: key(),
        row: "t:a".into(),
    };
    let member = UnseenKey {
        project: key(),
        row: "m:a".into(),
    };
    assert!(state.rows().get(&task).unwrap().unseen);
    assert!(state.rows().get(&member).unwrap().unseen);

    state.update(seen_input(false, true));
    let correlation = mark_correlation(state.poll(0, false), &["m:a"]);
    state.settle(&key(), correlation, Err("lost reply"), 0);
    assert!(state.poll(2999, true).is_empty());
    assert!(state.poll(3000, false).is_empty());
    let correlation = read_correlation(state.poll(3000, true));
    let summary = Mark {
        row: "m:a".into(),
        code: state_code(&[Some("member")]),
    };
    state.settle(
        &key(),
        correlation,
        Ok(Snapshot {
            initialized: true,
            marks: vec![summary],
        }),
        3000,
    );
    assert!(state.poll(3000, true).is_empty());
    assert!(state.rows().get(&task).unwrap().unseen);
    assert!(!state.rows().get(&member).unwrap().unseen);
    state.update(seen_input(true, false));
    mark_correlation(state.poll(3000, false), &["t:a"]);
    assert!(!state.rows().get(&task).unwrap().unseen);
    assert!(state.rows().get(&task).unwrap().keep);
}

#[test]
fn baseline_waits_for_a_settled_visible_project_and_codes_match_utf16_reference() {
    assert_eq!(
        state_code(&[Some("🚀"), Some("x"), None]),
        "019502d3c1ddc9ec"
    );
    assert_eq!(
        state_code(&[Some("🚀"), Some("x"), Some("")]),
        "e1896873d7eb47ec"
    );
    let mut state = UnseenState::default();
    state.set_availability("local".into(), SidebarAvailability::Shared);
    let mut input = seen_input(false, false);
    input.settled = false;
    state.update(input);
    assert!(state.poll(0, true).is_empty());
    state.update(seen_input(false, false));
    let correlation = read_correlation(state.poll(0, true));
    state.settle(
        &key(),
        correlation,
        Ok(Snapshot {
            initialized: false,
            marks: Vec::new(),
        }),
        0,
    );
    assert!(state.poll(0, false).is_empty());
    let effects = state.poll(0, true);
    let [SidebarEffect::Mark {
        baseline: Some(baseline),
        marks,
        ..
    }] = effects.as_slice()
    else {
        panic!("expected baseline")
    };
    assert_eq!(
        baseline.iter().map(|m| m.row.as_str()).collect::<Vec<_>>(),
        ["t:a"]
    );
    assert!(marks.is_empty());
}

fn receipt(id: &str, outcome: MutationOutcome) -> MutationReceipt {
    MutationReceipt {
        request_id: id.into(),
        command: "test-send".into(),
        target: "a".into(),
        outcome,
        entity_version: version(3),
        owner_epoch: version(1),
        event_cursor: None,
        recorded_at: "2026-01-01T00:00:00Z".into(),
        code: None,
    }
}

#[test]
fn a_refused_send_retries_in_place_and_only_the_latest_confirmed_receipt_acknowledges() {
    let mut sends = Sends::default();
    let place = SendPlace::Task(task_key());
    let ticket = DraftTicket {
        task: task_key(),
        execution_id: None,
        question_id: None,
        requirement_revision: None,
        binding: None,
        version: DraftVersion(7),
    };
    let intent = SendIntent {
        place: place.clone(),
        command: "test-send".into(),
        target: "a".into(),
        text: "same words".into(),
        attachments: Vec::new(),
        drafts: vec![ticket.clone()],
        answer: false,
    };
    let mut old = SendRecords::default();
    old.timeline.push("before".into());
    old.candidates.push(SendCandidate {
        id: "before".into(),
        text: "same words".into(),
        saved_request: None,
        index: Some(0),
    });
    assert!(
        matches!(sends.begin("first".into(), intent, &old).first(), Some(SendEffect::Park(draft)) if draft == &ticket)
    );
    sends.settle(
        &receipt("first", MutationOutcome::Refused),
        Some("Try again"),
        0,
    );
    sends.reconcile(&HashMap::from([(place.clone(), old)]), 0);
    assert!(
        matches!(&sends.shown().rows()[0].1.state, SendState::Failed(reason) if reason == "Try again")
    );
    sends.retry("first", "retry".into(), &SendRecords::default());
    assert!(sends
        .settle(&receipt("first", MutationOutcome::Recorded), None, 1)
        .is_empty());
    let effects = sends.settle(&receipt("retry", MutationOutcome::Recorded), None, 1);
    assert_eq!(effects, [SendEffect::Acknowledge(ticket)]);
    assert_eq!(sends.pressed(&[place.clone()]), 2);
    sends.reconcile(&HashMap::new(), 2);
    assert_eq!(sends.shown().rows()[0].0, "first");
    let records = HashMap::from([(
        place,
        SendRecords {
            timeline: vec!["new".into()],
            candidates: vec![SendCandidate {
                id: "new".into(),
                text: "changed".into(),
                saved_request: Some("retry".into()),
                index: Some(0),
            }],
        },
    )]);
    assert!(matches!(
        sends.reconcile(&records, 3).operations(),
        [RowOp::Remove { .. }]
    ));
}

fn plan(deps: &[&[&str]]) -> Vec<PlanItem> {
    deps.iter()
        .enumerate()
        .map(|(i, deps)| PlanItem {
            key: format!("k{}", i + 1),
            title: Some(format!("Title {}", i + 1)),
            description: "Description".into(),
            depends_on: deps.iter().map(|key| (*key).into()).collect(),
            acceptance: None,
            complexity: None,
        })
        .collect()
}

#[test]
fn layout_ignores_title_changes_keeps_cycles_bounded_and_merges_collapsed_edges() {
    let items = plan(&[&[], &["k1"], &["k1"], &["k2", "k3"], &["k4"]]);
    let graph = layout(&items, []);
    assert_eq!(graph.band_count, 1);
    assert_eq!(
        graph.layers.iter().map(|layer| layer.x).collect::<Vec<_>>(),
        [28.0, 276.0, 524.0, 772.0]
    );
    let mut renamed = items.clone();
    renamed[1].title = Some("Changed title".into());
    assert_eq!(layout(&renamed, []), graph);
    let folded = layout(&items, [1]);
    assert_eq!(
        folded.edges.iter().filter(|edge| edge.count() == 2).count(),
        2
    );
    let cyclic = layout(&plan(&[&["k2"], &["k1"], &["k3"], &["k1", "missing"]]), []);
    assert!(cyclic.edges.iter().any(|edge| edge.back));
    assert!(cyclic.edges.iter().all(|edge| edge.from != edge.to));
    assert_eq!(search_keys(&items, "#2"), Some(vec!["k2".into()]));
}

#[test]
fn a_large_plan_wraps_and_a_large_layer_uses_bounded_lanes() {
    let empty: [&[&str]; 200] = [&[]; 200];
    let mut flat = plan(&empty);
    let graph = layout(&flat, []);
    assert_eq!(graph.layers[0].lanes, 8);
    assert_eq!(
        graph
            .tasks
            .iter()
            .take(9)
            .map(|t| t.lane)
            .collect::<Vec<_>>(),
        [0, 1, 2, 3, 4, 5, 6, 7, 0]
    );
    for (i, row) in flat.iter_mut().enumerate().skip(1) {
        row.depends_on = vec![format!("k{i}")];
    }
    let long = layout(&flat, []);
    assert!(long.band_count > 1 && long.width < 200.0 * 248.0 / 2.0);
    assert_eq!(long.edges.len(), 199);
}

#[test]
fn a_worker_with_failed_checks_does_not_read_as_finished() {
    let mut worker = Worker {
        id: "worker".into(),
        runtime_attempt_id: None,
        role: "code-reviewer".into(),
        role_label: None,
        status: WorkerStatus::Completed,
        goal: "Review".into(),
        now: None,
        waits_for: None,
        result: None,
    };
    assert_eq!(worker_state(&worker).label, "Finished");
    assert_eq!(worker_label(&worker), "Code reviewer");
    let checks = vec![Check {
        name: "check".into(),
        kind: None,
        outcome: CheckOutcome::Unverified,
        detail: String::new(),
        blocking: None,
        receipt: None,
        running: None,
        technical_reason: None,
        source: None,
        command: None,
        output: None,
    }];
    assert_eq!(
        verification_face(false, true, &checks).label,
        "Not all confirmed"
    );
    worker.result = Some(ResultRecord {
        version: 1,
        kind: None,
        source_version: None,
        warnings: None,
        at: None,
        digest: "digest".into(),
        summary: String::new(),
        checks: vec![Check {
            outcome: CheckOutcome::Failed,
            ..checks[0].clone()
        }],
        acceptance_available: None,
        automatic_ready: None,
        criteria: None,
        open_checks: None,
        criteria_partial: None,
    });
    assert_eq!(worker_state(&worker).label, "1 check failed");
}

#[test]
fn product_membership_is_installed_atomically_and_a_bad_board_leaves_it_alone() {
    let mut store = store();
    board(&mut store, 1, 1, vec![native_task("a", "A", 1)]);
    let make = |member: &str| {
        let reply = ReadReply {
            protocol: Protocol::default(),
            generation: "generation".into(),
            project_id: "p".into(),
            version: version(2),
            high_watermark: version(2),
            data: QueryReply::Board(ReadPage {
                items: vec![native_task("a", "A", 1)],
                next_cursor: None,
                high_watermark: version(2),
                tail_cursor: None,
                prev_cursor: None,
                decision_revision: None,
            }),
        };
        let product = json!({"tasks":{"a":{"title":"Saved title","dependencies":[]}},"hasGit":true,"sprints":[{
            "id":"sp_test","projectId":"p","title":null,"description":"A sprint",
            "runMode":"hybrid","planning":"created","taskIds":[member],"queueState":"idle",
            "materializedVersion":1,"history":[],"plan":null,"targetBranch":"main",
            "conversation":[],"pauseReason":null
        }]});
        StoreInput::Projection {
            read: read(ReadScope::Project(key()), 2),
            update: Box::new(ProjectionUpdate::Board(
                workspace_protocol::read::BoardSnapshotReply {
                    projection: reply,
                    board_product: product,
                },
            )),
        }
    };
    assert!(matches!(
        store.apply(make("missing")),
        Err(StoreError::InvalidRead("unread_sprint_members"))
    ));
    assert!(store.snapshot().projects[&key()].sprints.rows().is_empty());
    assert_eq!(
        store.snapshot().projects[&key()].tasks.rows()[0]
            .1
            .title
            .as_deref(),
        Some("A")
    );
    let changes = store.apply(make("a")).unwrap().board.unwrap();
    assert_eq!(changes.tasks.operations().len(), 1);
    assert_eq!(changes.sprints.operations().len(), 1);
    let held = &store.snapshot().projects[&key()];
    assert_eq!(held.has_git(), Some(true));
    assert_eq!(
        held.tasks.rows()[0].1.sprint_id.as_ref().unwrap().as_str(),
        "sp_test"
    );
    assert_eq!(held.tasks.rows()[0].1.title.as_deref(), Some("Saved title"));

    let receipt_only = store
        .apply(StoreInput::Receipt {
            read: read(ReadScope::Project(key()), 4),
            receipt: receipt("not-a-read", MutationOutcome::Recorded),
        })
        .unwrap();
    assert!(!receipt_only.rows_changed());
    assert!(matches!(
        &receipt_only.effects[..],
        [StoreEffect::Receipt(_)]
    ));
}

#[test]
fn older_board_preserves_a_newer_scoped_acceptance() {
    let mut store = store();
    let mut row = native_task("a", "A", 1);
    row.execution_id = Some("run".into());
    row.phase = "result".into();
    row.runtime_state = Some("COMPLETED".into());
    row.execution_state = "completed".into();
    board(&mut store, 1, 1, vec![row.clone()]);
    let acceptance = Acceptance {
        version: AcceptanceVersion::Exact("3".into()),
        digest: "confirmed-digest".into(),
        display_version: Some(1),
        at: None,
        automatic: Some(false),
        open: None,
    };
    store
        .apply(StoreInput::Facts(ScopedProjectFacts {
            plan: None,
            read: read(ReadScope::Task(task_key()), 5),
            workers: None,
            facts: ProjectFacts {
                repository: ReadState::Unread,
                tasks: vec![TaskOverlay {
                    task_id: "a".into(),
                    execution_id: Some("run".into()),
                    checkout: None,
                    target_branch: None,
                    status: None,
                    result: None,
                    acceptance: Some(acceptance.clone()),
                    review: None,
                    git: None,
                    pending_result: None,
                    comments: None,
                    recorded_edit_paths: None,
                    presentation: TaskPresentation::default(),
                }],
            },
        }))
        .unwrap();
    board(&mut store, 4, 2, vec![row]);
    let overlay = &store.snapshot().projects[&key()].overlays.rows()[0].1;
    assert_eq!(overlay.acceptance.as_ref(), Some(&acceptance));
}

#[test]
fn scoped_workers_preserve_history_and_decisions_but_never_cross_executions() {
    let mut store = store();
    let mut task = native_task("a", "A", 1);
    task.execution_id = Some("first".into());
    board(&mut store, 1, 1, vec![task.clone()]);
    let execution = |id: &str| ExecutionKey {
        task: task_key(),
        execution_id: id.into(),
    };
    let (first, second) = (execution("first"), execution("second"));
    let decision = Decision::Permission(Permission {
        id: "p1".into(),
        text: "May I continue?".into(),
        operation: None,
        paths: None,
        withdrawn: false,
    });
    let changes = store
        .apply(StoreInput::Conversation(ConversationUpdate {
            read: read(ReadScope::Execution(first.clone()), 6),
            page: ReadPage {
                items: vec![history("first-note", 1)],
                next_cursor: None,
                prev_cursor: None,
                tail_cursor: None,
                decision_revision: Some("first-revision".into()),
                high_watermark: version(1),
            },
            decisions: Some(vec![decision.clone()]),
        }))
        .unwrap();
    assert_eq!(changes.decisions_changed.as_ref(), Some(&first));

    let facts = |execution: &ExecutionKey, order, id: &str| {
        StoreInput::Facts(ScopedProjectFacts {
            plan: None,
            read: read(ReadScope::Execution(execution.clone()), order),
            facts: ProjectFacts {
                repository: ReadState::Unread,
                tasks: Vec::new(),
            },
            workers: Some(vec![Worker {
                id: id.into(),
                runtime_attempt_id: None,
                role: "general".into(),
                role_label: None,
                status: WorkerStatus::Completed,
                goal: "Inspect the specimen".into(),
                now: None,
                waits_for: None,
                result: None,
            }]),
        })
    };
    // This older worker read is independent of the newer decision snapshot.
    let installed = store.apply(facts(&first, 4, "finished")).unwrap();
    assert!(installed.rows_changed());
    assert!(installed.decisions_changed.is_none());
    let session = installed.session.unwrap();
    assert_eq!(session.decisions, [decision]);
    assert_eq!(session.workers[0].id.as_str(), "finished");
    let StoreInput::Facts(mut changed) = facts(&first, 5, "finished") else {
        unreachable!()
    };
    changed.plan = Some(serde_json::from_value(json!({"nodes":[
        {"id":"original", "who":"general", "title":"Inspect", "completed":true, "reportId":"report"},
        {"id":"repair", "who":"general", "title":"Fix", "repairOf":["original"]}
    ]})).unwrap());
    let changed = store.apply(StoreInput::Facts(changed)).unwrap();
    let changed = changed.session.unwrap();
    let plan = changed.plan.as_ref().unwrap();
    assert_eq!(plan.nodes[0].report_id.as_deref(), Some("report"));
    assert_eq!(plan.nodes[1].repair_of, ["original"]);
    assert_eq!(changed.decisions, session.decisions);
    let held = &store.snapshot().projects[&key()];
    assert_eq!(held.history(&first).unwrap().rows.rows().len(), 1);
    assert!(!store
        .apply(facts(&first, 3, "older"))
        .unwrap()
        .rows_changed());

    task.version = version(2);
    task.execution_id = Some("second".into());
    board(&mut store, 7, 2, vec![task]);
    let held = &store.snapshot().projects[&key()];
    assert!(held.session(&first).is_none());
    assert!(held.session(&second).is_none());
    // Newer order alone cannot grant authority to a superseded execution.
    assert!(!store
        .apply(facts(&first, 8, "late"))
        .unwrap()
        .rows_changed());
    let installed = store.apply(facts(&second, 9, "current")).unwrap();
    let session = installed.session.unwrap();
    assert_eq!(session.execution, second);
    assert!(session.decisions.is_empty());
    assert_eq!(session.workers[0].id.as_str(), "current");

    // The same execution key can survive a service restart. Even an
    // identical board must notify mirrors that the session disappeared.
    let mut restarted = read(ReadScope::Project(key()), 10);
    restarted.service_generation = Some("restarted".into());
    let task = store.snapshot().projects[&key()].tasks.rows()[0].1.clone();
    let changes = store
        .apply(StoreInput::Projection {
            read: restarted,
            update: Box::new(ProjectionUpdate::Project(ProjectSlice {
                project: project(),
                tasks: vec![(*task).clone()],
                sprints: Vec::new(),
            })),
        })
        .unwrap();
    assert_eq!(changes.reset_conversations, Some(key()));
    assert!(changes.rows_changed());
    assert!(store.snapshot().projects[&key()].session(&second).is_none());
}

#[test]
fn registry_and_connection_fence_late_or_removed_projects() {
    let mut store = store();
    let scope = ReadScope::Machine("local".into());
    let registration = store
        .apply_registry(&read(scope.clone(), 20), Vec::new())
        .unwrap();
    assert!(matches!(registration.operations(), [RowOp::Remove { .. }]));
    assert!(store
        .apply_registry(&read(scope.clone(), 19), vec![project()])
        .unwrap()
        .is_empty());
    assert!(!store.snapshot().projects.contains_key(&key()));
    assert!(store.set_connection_generation(&key().machine_id, 2));
    assert!(store
        .apply_registry(&read(scope.clone(), 21), vec![project()])
        .unwrap()
        .is_empty());
    let mut second = read(scope, 1);
    second.connection_generation = 2;
    assert!(matches!(
        store
            .apply_registry(&second, vec![project()])
            .unwrap()
            .operations(),
        [RowOp::Insert { .. }]
    ));
}

#[test]
fn a_history_prepend_keeps_the_existing_row_and_a_late_page_cannot_move_the_forward_cursor() {
    let mut store = store();
    let mut task = native_task("a", "A", 1);
    task.execution_id = Some("run".into());
    task.phase = "execution".into();
    task.execution_state = "running".into();
    task.runtime_state = Some("EXECUTING".into());
    board(&mut store, 1, 1, vec![task]);
    let execution = ExecutionKey {
        task: task_key(),
        execution_id: "run".into(),
    };
    let page = |order, items, tail: &str, earlier: Option<&str>, high| {
        StoreInput::Conversation(ConversationUpdate {
            read: read(ReadScope::Execution(execution.clone()), order),
            decisions: None,
            page: ReadPage {
                items,
                next_cursor: None,
                tail_cursor: Some(tail.into()),
                prev_cursor: earlier.map(str::to_owned),
                decision_revision: None,
                high_watermark: version(high),
            },
        })
    };
    store
        .apply(page(
            10,
            vec![history("second", 2)],
            "forward-2",
            Some("earlier"),
            2,
        ))
        .unwrap();
    let row = || ConversationKey::History("second".into());
    let held = store.snapshot().projects[&key()]
        .history(&execution)
        .unwrap()
        .rows
        .get(&row())
        .unwrap()
        .clone();
    let changes = store
        .apply(page(9, vec![history("first", 1)], "past", None, 1))
        .unwrap()
        .history
        .unwrap()
        .1;
    assert!(matches!(
        changes.operations(),
        [RowOp::Insert { index: 0, .. }]
    ));
    let window = store.snapshot().projects[&key()]
        .history(&execution)
        .unwrap();
    assert!(Arc::ptr_eq(&held, window.rows.get(&row()).unwrap()));
    assert_eq!(window.tail_cursor.as_deref(), Some("forward-2"));
    assert_eq!(window.earlier_cursor, None);
}

#[test]
fn a_recorded_worker_dispatch_keeps_its_attempt_identity_in_the_retained_row() {
    let mut store = store();
    let mut task = native_task("a", "A", 1);
    task.execution_id = Some("run".into());
    task.phase = "execution".into();
    task.execution_state = "running".into();
    task.runtime_state = Some("EXECUTING".into());
    board(&mut store, 1, 1, vec![task]);
    let execution = ExecutionKey {
        task: task_key(),
        execution_id: "run".into(),
    };
    let dispatch: HistoryRow = serde_json::from_value(json!({
        "historyId":"dispatch", "sequence":"2", "revision":"2", "kind":"system", "text":null,
        "toolStatus":null, "recordedAt":"2026-01-01T00:00:00Z", "availability":"available",
        "workerDispatch": {"workerId":"w1", "attemptId":"a1", "roleLabel":"Developer", "terminalStatus":"completed"}
    }))
    .unwrap();
    store
        .apply(StoreInput::Conversation(ConversationUpdate {
            read: read(ReadScope::Execution(execution.clone()), 10),
            decisions: None,
            page: ReadPage {
                items: vec![history("said", 1), dispatch],
                next_cursor: None,
                tail_cursor: Some("t".into()),
                prev_cursor: None,
                decision_revision: None,
                high_watermark: version(2),
            },
        }))
        .unwrap();
    let window = store.snapshot().projects[&key()]
        .history(&execution)
        .unwrap();
    let attempt = window
        .rows
        .get(&ConversationKey::History("dispatch".into()))
        .unwrap()
        .attempt
        .clone()
        .expect("the dispatch's attempt");
    assert_eq!(attempt.worker_id.as_str(), "w1");
    assert_eq!(attempt.attempt_id, "a1");
    assert_eq!(attempt.role_label.as_deref(), Some("Developer"));
    assert_eq!(attempt.terminal_status.as_deref(), Some("completed"));
    assert!(!attempt.update_only);
    // An ordinary row records no attempt.
    assert!(window
        .rows
        .get(&ConversationKey::History("said".into()))
        .unwrap()
        .attempt
        .is_none());
}

#[test]
fn reopening_a_stale_shared_sidebar_uses_current_marks_without_a_board_replacement() {
    let mut state = UnseenState::default();
    let mut peer = UnseenState::default();
    for state in [&mut state, &mut peer] {
        state.set_availability("local".into(), SidebarAvailability::Shared);
        state.update(seen_input(false, false));
        let correlation = read_correlation(state.poll(0, true));
        state.settle(
            &key(),
            correlation,
            Ok(Snapshot {
                initialized: true,
                marks: Vec::new(),
            }),
            0,
        );
    }
    state.update(seen_input(true, false));
    let correlation = mark_correlation(state.poll(0, true), &["t:a"]);
    let marks = vec![Mark {
        row: "t:a".into(),
        code: state_code(&[Some("result")]),
    }];
    state.settle(
        &key(),
        correlation,
        Ok(Snapshot {
            initialized: true,
            marks: marks.clone(),
        }),
        0,
    );
    peer.invalidate(&key().machine_id, Some(&key().project_id));
    let correlation = read_correlation(peer.poll(0, true));
    peer.settle(
        &key(),
        correlation,
        Ok(Snapshot {
            initialized: true,
            marks: marks.clone(),
        }),
        0,
    );
    let task = UnseenKey {
        project: key(),
        row: "t:a".into(),
    };
    assert!(!peer.rows().get(&task).unwrap().unseen);
    peer.invalidate(&key().machine_id, Some(&key().project_id));
    let correlation = read_correlation(peer.poll(0, true));
    assert!(peer
        .settle(
            &key(),
            correlation,
            Ok(Snapshot {
                initialized: true,
                marks
            }),
            0
        )
        .0
        .is_empty());
    let mut new_revision = seen_input(false, false);
    new_revision.rows[0] = seen_row("t:a", "new result", false);
    peer.update(new_revision);
    assert!(peer.rows().get(&task).unwrap().unseen);
}

#[test]
fn unsupported_live_graph_never_conveys_an_execution_order() {
    let mut state = LiveGraphState::default();
    state.install(LiveSprintGraph {
        contract_version: 2,
        sprint_id: "s".into(),
        graph_revision: "v1".into(),
        complete: true,
        members: Vec::new(),
        priority: Vec::new(),
        order: SprintOrder {
            mode: SprintRunMode::Manual,
            queue_state: QueueState::Idle,
            working: Vec::new(),
            not_started: Vec::new(),
        },
        revisions: None,
    });
    assert_eq!(state.status, GraphStatus::Unsupported);
    assert!(state.confirmed().is_none());

    let mut graph = LiveSprintGraph {
        contract_version: 1,
        sprint_id: "s".into(),
        graph_revision: "a".repeat(64),
        complete: true,
        members: Vec::new(),
        priority: Vec::new(),
        order: SprintOrder {
            mode: SprintRunMode::Manual,
            queue_state: QueueState::Idle,
            working: Vec::new(),
            not_started: Vec::new(),
        },
        revisions: None,
    };
    state.install(graph.clone());
    assert!(state.confirmed().is_some());
    graph.order.not_started = vec![SprintOrderPending {
        task_id: "a".into(),
        rank: None,
        reason: None,
        next: true,
        conditional: false,
    }];
    state.install(graph);
    assert_eq!(state.status, GraphStatus::Failed);
    assert!(state.confirmed().is_none());
}

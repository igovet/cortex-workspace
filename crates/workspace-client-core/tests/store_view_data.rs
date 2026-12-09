use serde_json::{json, Value};
use std::{
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::io::{duplex, AsyncReadExt};
use workspace_client::{
    frames::{read_frame, write_frame},
    BoxFuture, Connector, Stream,
};
use workspace_client_core::{
    client::{
        ClientError, ClientEvent, ClientInbox, ClientProfile, ClientReply, ClientRequest,
        InboxError, WorkspaceClient,
    },
    diff::RowOp,
    model::*,
    store::{selectors, WorkspaceStore},
    transport::{RuntimeClient, RuntimeConfig},
};
use workspace_protocol::read::{BoardSnapshotReply, HistoryFollowRequest};

const READS: &str = include_str!("fixtures/store/view-reads.json");

fn project() -> ProjectKey {
    ProjectKey {
        machine_id: "fixture-machine".into(),
        project_id: "fixture-project".into(),
    }
}

fn task() -> TaskKey {
    TaskKey {
        project: project(),
        task_id: "fixture-task".into(),
    }
}

fn execution() -> ExecutionKey {
    ExecutionKey {
        task: task(),
        execution_id: "fixture-execution".into(),
    }
}

#[derive(Clone)]
struct Peer(Arc<Mutex<Value>>);

impl Peer {
    fn new() -> Self {
        Self(Arc::new(Mutex::new(serde_json::from_str(READS).unwrap())))
    }

    fn set(&self, edit: impl FnOnce(&mut Value)) {
        edit(&mut self.0.lock().unwrap());
    }

    fn start(&self) -> (RuntimeClient, ClientInbox) {
        RuntimeClient::with_connector(
            project().machine_id,
            ClientProfile::Desktop,
            Arc::new(self.clone()),
            RuntimeConfig {
                startup_grace: Duration::ZERO,
                ..RuntimeConfig::default()
            },
        )
        .unwrap()
    }
}

impl Connector for Peer {
    fn connect(&self) -> BoxFuture<'_, Result<Stream, String>> {
        Box::pin(async move {
            let (client, mut server) = duplex(16 * 1024);
            let reads = self.0.clone();
            tokio::spawn(async move {
                let Ok(request) = read_frame(&mut server).await else {
                    return;
                };
                let method = request["method"].as_str().unwrap();
                let params = &request["params"];
                let (result, event) = {
                    let reads = reads.lock().unwrap();
                    let value = match method {
                        "service.capabilities" => {
                            json!({"methods":["native.board.snapshot","machine.call","native.history.follow","directories.search"]})
                        }
                        "projects.list" => {
                            json!([{"projectId":"fixture-project","activation":{},"canonicalRoot":"/fixture/project","displayName":"Fixture project"}])
                        }
                        "native.board.snapshot" => reads["board"].clone(),
                        "projects.status" => json!({
                            "ready":false,"state":"failed","reason":"fixture_failure",
                            "message":"The project could not be opened."
                        }),
                        "machine.call" => match params["op"].as_str() {
                            Some("product.facts") => json!({"ok":true,"result":reads["facts"]}),
                            Some("repo.snapshot") => json!({"ok":true,"result":reads["repo"]}),
                            Some("overview") => json!({"ok":true,"result":reads["overview"]}),
                            Some("repo.list") => json!({"ok":true,"result":reads["folders"]}),
                            _ => return,
                        },
                        "directories.search" => reads["directories"].clone(),
                        "workspace" if params["operation"] == "decisions.list" => {
                            assert_eq!(params["target"], "fixture-execution");
                            let mut page = reads["history"]["decisions"].clone();
                            if params["cursor"].is_null() {
                                page["nextCursor"] = json!("next-decision-page");
                            } else {
                                assert_eq!(params["cursor"], "next-decision-page");
                                page["items"][0]["decisionId"] = json!("decision-2");
                                page["items"][0]["questionId"] = json!("question-2");
                                if let Some(revision) = reads["second-revision"].as_str() {
                                    page["decisionRevision"] = json!(revision);
                                }
                            }
                            page
                        }
                        "workspace" if params["operation"] == "reports.read" => {
                            assert_eq!(params["limit"], 1);
                            reads["report"].clone()
                        }
                        "service.subscribe"
                        | "service.subscribe.code"
                        | "native.history.follow" => json!({"subscribed":true}),
                        _ => return,
                    };
                    (
                        value,
                        (method == "native.history.follow").then(|| reads["history"].clone()),
                    )
                };
                if write_frame(
                    &mut server,
                    &json!({"jsonrpc":"2.0","id":request["id"],"result":result}),
                )
                .await
                .is_err()
                {
                    return;
                }
                if let Some(event) = event {
                    let _ = write_frame(
                        &mut server,
                        &json!({"jsonrpc":"2.0","method":"service.event","params":event}),
                    )
                    .await;
                }
                if method.starts_with("service.subscribe") || method == "native.history.follow" {
                    let _ = server.read_u8().await;
                }
            });
            Ok(Box::new(client) as Stream)
        })
    }
}

fn next(inbox: &mut ClientInbox) -> ClientEvent {
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        match inbox.try_recv() {
            Ok(event) => return event,
            Err(InboxError::Empty) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(2))
            }
            _ => panic!("fixture client did not produce the expected reply"),
        }
    }
}

fn request(
    client: &RuntimeClient,
    inbox: &mut ClientInbox,
    intent: ClientRequest,
) -> (ReadIdentity, Result<ClientReply, ClientError>) {
    let id = client.try_submit(intent).unwrap();
    loop {
        if let ClientEvent::Reply {
            request,
            read,
            result,
        } = next(inbox)
        {
            assert_eq!(request, id);
            return (read, result);
        }
    }
}

fn apply(
    client: &RuntimeClient,
    inbox: &mut ClientInbox,
    store: &mut WorkspaceStore,
    intent: ClientRequest,
) -> workspace_client_core::store::StoreChanges {
    let ClientReply::Store(input) = request(client, inbox, intent).1.unwrap() else {
        panic!("expected store input")
    };
    store.apply(*input).unwrap()
}

fn setup(peer: &Peer) -> (RuntimeClient, ClientInbox, WorkspaceStore) {
    let (client, mut inbox) = peer.start();
    let mut store = WorkspaceStore::default();
    let key = project();
    store
        .register_projects(
            &key.machine_id,
            vec![Project {
                id: key.project_id,
                machine_id: key.machine_id.clone(),
                name: "Fixture project".into(),
                repository: "/fixture/project".into(),
                open_branch: Some("main".into()),
                default_branch: Some("main".into()),
                activated: Some(true),
                issue: None,
                issue_cause: None,
            }],
        )
        .unwrap();
    loop {
        if let ClientEvent::Connection {
            machine,
            generation,
            info,
        } = next(&mut inbox)
        {
            if info.state != ConnectionState::Connected {
                continue;
            }
            store
                .apply(StoreInput::Machine {
                    read: ReadIdentity {
                        scope: ReadScope::Machine(machine.clone()),
                        connection_generation: generation,
                        service_generation: None,
                        version: None,
                        high_watermark: None,
                        order: 0,
                    },
                    machine: Box::new(Machine {
                        id: machine,
                        kind: MachineKind::Local,
                        name: "Local".into(),
                        connection: info,
                        capabilities: None,
                        facts: None,
                    }),
                })
                .unwrap();
            break;
        }
    }
    (client, inbox, store)
}

#[test]
fn service_reads_retain_ordered_sprint_and_review_facts_with_row_stability() {
    let peer = Peer::new();
    let shape: Value = serde_json::from_str(READS).unwrap();
    let board_reply: BoardSnapshotReply = serde_json::from_value(shape["board"].clone()).unwrap();
    board_reply.validate().unwrap();
    let (client, mut inbox, mut store) = setup(&peer);
    let board = || ClientRequest::Board { project: project() };
    let facts = || ClientRequest::ProjectFacts {
        scope: ReadScope::Project(project()),
    };
    apply(&client, &mut inbox, &mut store, board());
    apply(&client, &mut inbox, &mut store, facts());

    let key = project();
    let sprint_id = SprintId::from("planning");
    let other_sprint = SprintId::from("unchanged-sprint");
    let task_id = task().task_id;
    let other_task = TaskId::from("another-task");
    let project_rows = &store.snapshot().projects[&key];
    let sprint = project_rows.sprints.get(&sprint_id).unwrap().clone();
    let other = project_rows.sprints.get(&other_sprint).unwrap().clone();
    let overlay = project_rows.overlays.get(&task_id).unwrap().clone();
    let neighbor = project_rows.overlays.get(&other_task).unwrap().clone();
    let entries = sprint.conversation.as_ref().unwrap();
    assert_eq!(
        entries.iter().map(|e| e.kind).collect::<Vec<_>>(),
        [
            SprintEntryKind::Message,
            SprintEntryKind::Question,
            SprintEntryKind::Answer,
            SprintEntryKind::Note,
            SprintEntryKind::Event,
            SprintEntryKind::Question,
        ]
    );
    assert_eq!(entries[2].at, Some(1767323045222));
    assert!(
        matches!(&entries[2].attachments.as_ref().unwrap()[0], AttachmentInput::Reference(f) if f.name == "sample.txt")
    );
    assert_eq!(
        selectors::open_planning_entry(&sprint)
            .unwrap()
            .options
            .as_deref(),
        Some(["Here".to_string()].as_slice())
    );
    assert_eq!(sprint.checkout.as_ref().unwrap().shared, Some(false));
    assert_eq!(
        overlay.result.as_ref().unwrap().kind,
        Some(ResultKind::Work)
    );
    assert_eq!(
        overlay.result.as_ref().unwrap().checks[0].kind,
        Some(CheckKind::Manual)
    );
    assert_eq!(
        neighbor.result.as_ref().unwrap().kind,
        Some(ResultKind::Answer)
    );
    assert_eq!(
        neighbor.result.as_ref().unwrap().acceptance_available,
        Some(true)
    );
    assert_eq!(
        overlay.review.as_ref().unwrap().unblock_action,
        Some(ReviewUnblockAction::RequestChanges)
    );
    let acceptance = overlay.acceptance.as_ref().unwrap();
    assert_eq!(acceptance.display_version, Some(2));
    assert_eq!(acceptance.open.as_ref().unwrap().unverified, 1);
    assert_eq!(
        overlay.presentation.workspace_digest.as_deref(),
        Some("changed-digest")
    );
    assert!(matches!(
        overlay.checkout,
        Some(Checkout::Worktree {
            cleanup_retry_ready: Some(false),
            ..
        })
    ));
    let conflict = overlay.presentation.merge.as_ref().unwrap();
    assert_eq!(conflict.git_state.as_deref(), Some("stopped"));
    assert_eq!(conflict.files.as_ref().unwrap()[0].blocks[0].choice, None);

    let (read, repository) = request(
        &client,
        &mut inbox,
        ClientRequest::RepositoryFacts {
            project: key.clone(),
        },
    );
    let ClientReply::Repository(repository) = repository.unwrap() else {
        panic!("missing repository details")
    };
    assert!(store
        .apply_repository(read, ReadState::Confirmed { value: repository })
        .unwrap());
    let project_rows = &store.snapshot().projects[&key];
    let repo = project_rows.repository_details().unwrap();
    let checkout =
        selectors::task_checkout(repo, project_rows.tasks.get(&task_id).unwrap()).unwrap();
    assert_eq!(checkout.behind_of["main"], 1);
    assert_eq!(checkout.operation.as_ref().unwrap().conflicts, ["a.txt"]);
    let review = selectors::task_changes(project_rows, &task_id).unwrap();
    assert_eq!(review.source, Some(TaskChangesSource::Recorded));
    assert_eq!(
        review.files.unwrap()[0].hunks[0].lines[1].kind,
        DiffLineKind::Add
    );
    assert_eq!(review.comments.unwrap()[0].text, "Explain this change");

    assert!(!apply(&client, &mut inbox, &mut store, board()).rows_changed());
    assert!(!apply(&client, &mut inbox, &mut store, facts()).rows_changed());
    let project_rows = &store.snapshot().projects[&key];
    assert!(Arc::ptr_eq(
        &sprint,
        project_rows.sprints.get(&sprint_id).unwrap()
    ));
    assert!(Arc::ptr_eq(
        &overlay,
        project_rows.overlays.get(&task_id).unwrap()
    ));

    peer.set(|r| {
        r["board"]["boardProduct"]["sprints"][0]["conversation"][3]["text"] = json!("Edited note")
    });
    let changed = apply(&client, &mut inbox, &mut store, board())
        .board
        .unwrap();
    assert!(matches!(
        changed.sprints.operations(),
        [RowOp::Update { .. }]
    ));
    assert!(changed.overlays.is_empty());
    assert!(Arc::ptr_eq(
        &other,
        store.snapshot().projects[&key]
            .sprints
            .get(&other_sprint)
            .unwrap()
    ));

    peer.set(|r| {
        r["facts"]["product"]["tasks"]["fixture-task"]["result"]["checks"][0]["kind"] =
            json!("policy")
    });
    let changed = apply(&client, &mut inbox, &mut store, facts())
        .board
        .unwrap();
    assert!(matches!(
        changed.overlays.operations(),
        [RowOp::Update { .. }]
    ));
    assert!(changed.sprints.is_empty());
    let project_rows = &store.snapshot().projects[&key];
    assert!(Arc::ptr_eq(
        &neighbor,
        project_rows.overlays.get(&other_task).unwrap()
    ));
    assert_eq!(
        project_rows
            .overlays
            .get(&task_id)
            .unwrap()
            .result
            .as_ref()
            .unwrap()
            .checks[0]
            .kind,
        Some(CheckKind::Policy)
    );

    // The same version's deferred shape may not erase its settled checks.
    peer.set(|r| {
        let row = &mut r["facts"]["product"]["tasks"]["fixture-task"];
        row["result"] = json!({"version":2,"sourceVersion":"7","summary":"Changed a file","kind":"work","acceptanceAvailable":false});
        row["reviewActions"] = json!({"accept":false,"pending":true,"reason":"Checking task files"});
    });
    let before = store.snapshot().projects[&key]
        .overlays
        .get(&task_id)
        .unwrap()
        .clone();
    assert!(!apply(&client, &mut inbox, &mut store, facts()).rows_changed());
    assert!(Arc::ptr_eq(
        &before,
        store.snapshot().projects[&key]
            .overlays
            .get(&task_id)
            .unwrap()
    ));

    peer.set(|r| r["facts"]["product"]["tasks"]["fixture-task"]["result"]["version"] = json!(3));
    assert!(apply(&client, &mut inbox, &mut store, facts()).rows_changed());
    let pending = store.snapshot().projects[&key]
        .overlays
        .get(&task_id)
        .unwrap();
    assert!(pending.result.is_none());
    assert_eq!(pending.pending_result.as_ref().unwrap().version, Some(3));
}

#[test]
fn decision_snapshot_is_execution_bound_and_replay_preserves_session_identity() {
    let peer = Peer::new();
    let fixture: Value = serde_json::from_str(READS).unwrap();
    workspace_protocol::validate("DecisionPage", &fixture["history"]["decisions"]).unwrap();
    workspace_protocol::validate("HistoryPage", &fixture["history"]["page"]).unwrap();
    let (client, mut inbox, mut store) = setup(&peer);
    apply(
        &client,
        &mut inbox,
        &mut store,
        ClientRequest::Board { project: project() },
    );
    let start = || ClientRequest::FollowHistory {
        execution: execution(),
        request: HistoryFollowRequest {
            project_id: "fixture-project".into(),
            task_id: "fixture-task".into(),
            execution_id: "fixture-execution".into(),
            generation: None,
            cursor: None,
            limit: 20,
        },
    };
    let open = |inbox: &mut ClientInbox| {
        let ClientReply::Subscribed(subscription) = request(&client, inbox, start()).1.unwrap()
        else {
            panic!("no history")
        };
        subscription
    };
    let subscription = open(&mut inbox);
    let updated = apply(
        &client,
        &mut inbox,
        &mut store,
        ClientRequest::NextHistoryFrame { subscription },
    );
    assert_eq!(updated.decisions_changed, Some(execution()));
    let session = store.snapshot().projects[&project()]
        .session(&execution())
        .unwrap()
        .clone();
    let Decision::Question(question) = &session.decisions[0] else {
        panic!("wrong decision kind")
    };
    assert_eq!(
        question.description.as_deref(),
        Some("Choose what to include")
    );
    assert_eq!(question.options[0].sub.as_deref(), Some("Start with one"));
    let answer = question.answer.as_ref().unwrap();
    assert_eq!(answer.at, Some(1767323046000));
    assert_eq!(answer.attachments.as_ref().unwrap()[0].size, 5);

    client.try_unsubscribe(subscription).unwrap();
    let subscription = open(&mut inbox);
    assert!(!apply(
        &client,
        &mut inbox,
        &mut store,
        ClientRequest::NextHistoryFrame { subscription }
    )
    .rows_changed());
    assert!(Arc::ptr_eq(
        &session,
        store.snapshot().projects[&project()]
            .session(&execution())
            .unwrap()
    ));

    client.try_unsubscribe(subscription).unwrap();
    peer.set(|r| r["history"]["decisions"]["items"][0]["executionId"] = json!("foreign-execution"));
    let subscription = open(&mut inbox);
    assert!(matches!(
        request(
            &client,
            &mut inbox,
            ClientRequest::NextHistoryFrame { subscription }
        )
        .1,
        Err(ClientError::InvalidMessage)
    ));

    peer.set(|r| r["history"]["decisions"]["items"][0]["executionId"] = json!("fixture-execution"));
    let paged = || ClientRequest::Decisions {
        execution: execution(),
        expected_revision: fixture["history"]["page"]["decisionRevision"]
            .as_str()
            .map(str::to_owned),
    };
    assert_eq!(
        apply(&client, &mut inbox, &mut store, paged()).decisions_changed,
        Some(execution())
    );
    let complete = store.snapshot().projects[&project()]
        .session(&execution())
        .unwrap()
        .clone();
    assert_eq!(
        complete
            .decisions
            .iter()
            .map(selectors::decision_identity)
            .collect::<Vec<_>>(),
        ["decision-1", "decision-2"]
    );
    assert!(!apply(&client, &mut inbox, &mut store, paged()).rows_changed());
    peer.set(|r| r["second-revision"] = json!("b".repeat(64)));
    assert!(matches!(
        request(&client, &mut inbox, paged()).1,
        Err(ClientError::InvalidMessage)
    ));
    assert!(Arc::ptr_eq(
        &complete,
        store.snapshot().projects[&project()]
            .session(&execution())
            .unwrap()
    ));
}

#[test]
fn machine_overview_preserves_fractional_disk_usage() {
    let peer = Peer::new();
    let (client, mut inbox, mut store) = setup(&peer);
    let machine = project().machine_id;
    let (read, reply) = request(
        &client,
        &mut inbox,
        ClientRequest::MachineOverview {
            machine: machine.clone(),
        },
    );
    let ClientReply::MachineOverview(overview) = reply.unwrap() else {
        panic!("missing overview")
    };
    store.apply_machine_overview(&read, overview).unwrap();
    let facts = store.snapshot().machines.get(&machine).unwrap();
    assert_eq!(
        serde_json::to_value(&facts.facts).unwrap()["diskMb"],
        json!(3.7)
    );
}

#[test]
fn auxiliary_reads_use_the_existing_service_shapes() {
    let peer = Peer::new();
    let (client, mut inbox, mut store) = setup(&peer);
    let key = project();
    let project_status = || ClientRequest::ProjectStatus {
        project: key.clone(),
    };
    let (read, reply) = request(&client, &mut inbox, project_status());
    let ClientReply::ProjectStatus(status) = reply.unwrap() else {
        panic!("missing project status")
    };
    assert!(status.has_issue());
    assert!(store.apply_project_status(&read, status).unwrap());
    let (read, reply) = request(&client, &mut inbox, project_status());
    let ClientReply::ProjectStatus(status) = reply.unwrap() else {
        panic!("missing project status")
    };
    assert!(!store.apply_project_status(&read, status).unwrap());
    let overview = || ClientRequest::MachineOverview {
        machine: key.machine_id.clone(),
    };
    let (read, reply) = request(&client, &mut inbox, overview());
    let ClientReply::MachineOverview(facts) = reply.unwrap() else {
        panic!("missing overview")
    };
    assert!(!store
        .apply_machine_overview(&read, facts)
        .unwrap()
        .is_empty());
    let held = store
        .snapshot()
        .machines
        .get(&key.machine_id)
        .unwrap()
        .clone();
    assert_eq!(held.facts.as_ref().unwrap().retention_days, Some(17));
    assert_eq!(held.facts.as_ref().unwrap().gh_available, Some(false));
    let (read, reply) = request(&client, &mut inbox, overview());
    let ClientReply::MachineOverview(facts) = reply.unwrap() else {
        panic!("missing overview")
    };
    assert!(store
        .apply_machine_overview(&read, facts)
        .unwrap()
        .is_empty());
    assert!(Arc::ptr_eq(
        &held,
        store.snapshot().machines.get(&key.machine_id).unwrap()
    ));

    let (_, reply) = request(
        &client,
        &mut inbox,
        ClientRequest::SearchDirectories {
            machine: key.machine_id.clone(),
            session: "fixture-search".into(),
            query: "fixture".into(),
            limit: None,
        },
    );
    let ClientReply::DirectorySearch(search) = reply.unwrap() else {
        panic!("missing search reply")
    };
    assert_eq!(search.home, "/fixture");
    assert!(search.entries[0].git);
    let (_, reply) = request(
        &client,
        &mut inbox,
        ClientRequest::ListFolders {
            project: key,
            checkout_id: "fixture-project:main".into(),
            dirs: vec![String::new()],
            overview: true,
        },
    );
    let ClientReply::FolderListing(listing) = reply.unwrap() else {
        panic!("missing listing reply")
    };
    assert_eq!(listing.overview.unwrap().entries[0].ignored, Some(true));
    assert!(matches!(
        &listing.folders[0],
        FolderRead::Listed {
            more: 7,
            exact: false,
            ..
        }
    ));

    let report = || ClientRequest::ReportTitle {
        task: task(),
        report_id: "r_0123456789ab".into(),
    };
    let (_, reply) = request(&client, &mut inbox, report());
    let ClientReply::ReportTitle(title) = reply.unwrap() else {
        panic!("missing report title")
    };
    assert_eq!(title.title, "Fixture result");
    peer.set(|r| r["report"]["reportId"] = json!("r_1123456789ab"));
    assert!(matches!(
        request(&client, &mut inbox, report()).1,
        Err(ClientError::InvalidMessage)
    ));
}

#[test]
fn task_status_facts_match_the_recorded_product_state() {
    use workspace_client_core::store::session_model::{session_model, state_chip};

    for (fields, expected, chip) in [
        (
            json!({"status":"closed_unverified","closedAs":"unconfirmed"}),
            "Closed by you · Not verified",
            Some("Closed by you · Not verified"),
        ),
        (
            json!({"status":"done","closedAs":"external"}),
            "Done outside the app",
            Some("Done outside the app"),
        ),
        (
            json!({"status":"done","closedAs":"cancel"}),
            "Cancelled",
            None,
        ),
        (
            json!({"status":"done","closedAs":"as_is"}),
            "Closed as is, not verified",
            None,
        ),
        (
            json!({"status":"done","closedAs":"as_is","acceptance":{"version":3,"digest":"observed"}}),
            "Closed as is, accepted v3",
            None,
        ),
        (json!({"status":"done","work":"merged"}), "Merged", None),
        (
            json!({"status":"done","integration":{"method":"commit","targetBranch":"main"}}),
            "Committed to main",
            Some("Committed to main"),
        ),
        (
            json!({"status":"draft"}),
            "Draft, ready to start",
            Some("Not started"),
        ),
        (json!({"status":"paused"}), "Paused by you", Some("Paused")),
        (
            json!({"status":"working","spend":{"retryNotBefore":1767323046000_i64}}),
            "Waiting to retry after an engine connection failure",
            None,
        ),
    ] {
        let peer = Peer::new();
        peer.set(|reads| {
            let board = &mut reads["board"]["boardProduct"];
            board["sprints"] = json!([]);
            let row = &mut board["tasks"]["fixture-task"];
            *row = json!({"status":"review","dependencies":[]});
            row.as_object_mut()
                .unwrap()
                .extend(fields.as_object().unwrap().clone());
        });
        let (client, mut inbox, mut store) = setup(&peer);
        apply(
            &client,
            &mut inbox,
            &mut store,
            ClientRequest::Board { project: project() },
        );
        let mut index = selectors::WorkspaceIndex::default();
        index.reconcile(store.snapshot());
        let model = session_model(&index, store.snapshot(), &task()).unwrap();
        assert_eq!(model.view.fact.text, expected, "{fields}");
        if let Some(chip) = chip {
            assert_eq!(state_chip(&model, Some(true)).fact.text, chip, "{fields}");
        }
    }
}

#[test]
fn review_inbox_reads_the_hydrated_digest_and_marks_a_missing_one_stale() {
    let peer = Peer::new();
    peer.set(|r| {
        r["board"]["boardProduct"]["tasks"]["another-task"]["workspaceDigest"] =
            json!("older-digest");
    });
    let (client, mut inbox, mut store) = setup(&peer);
    apply(
        &client,
        &mut inbox,
        &mut store,
        ClientRequest::Board { project: project() },
    );
    let facts = || ClientRequest::ProjectFacts {
        scope: ReadScope::Project(project()),
    };
    let other = TaskKey {
        project: project(),
        task_id: "another-task".into(),
    };
    let mut index = selectors::WorkspaceIndex::default();
    let ask = |index: &selectors::WorkspaceIndex| {
        selectors::inbox_items(index, None)
            .into_iter()
            .find(|row| row.key == selectors::InboxKey::Task(other.clone()))
            .unwrap()
            .ask
    };
    apply(&client, &mut inbox, &mut store, facts());
    index.reconcile(store.snapshot());
    assert_eq!(ask(&index), "Result v1 is ready, no checks reported");
    let ready = index.task(&other).unwrap();
    assert!(!ready.stale_result());
    assert_eq!(ready.fact.text, "No checks reported");
    assert_eq!(selectors::card_fact(ready).text, ask(&index));

    peer.set(|reads| {
        reads["facts"]["product"]["tasks"]["another-task"]
            .as_object_mut()
            .unwrap()
            .remove("workspaceDigest");
    });
    apply(&client, &mut inbox, &mut store, facts());
    index.reconcile(store.snapshot());
    assert!(index.task(&other).unwrap().stale_result());
    assert_eq!(
        ask(&index),
        "The result is stale: the workspace changed after it"
    );
}

#[test]
fn automatic_finish_keeps_committed_already_landed_and_legacy_distinct() {
    use workspace_client_core::store::session_model::{
        phases, session_model, state_chip, PhaseState,
    };

    for (record, committed, text, phase) in [
        (
            "committed",
            Some(true),
            "Done · Committed to main",
            "Committed",
        ),
        (
            "alreadyInTarget",
            Some(false),
            "Done · Already in main",
            "Done",
        ),
        ("committed", None, "Done", "Committed"),
    ] {
        let peer = Peer::new();
        peer.set(|r| {
            let mut settled = r["automaticFinishes"][record].as_object().unwrap().clone();
            if committed.is_none() {
                settled
                    .get_mut("integration")
                    .unwrap()
                    .as_object_mut()
                    .unwrap()
                    .remove("committed");
            }
            let board_row = r["board"]["boardProduct"]["tasks"]["fixture-task"]
                .as_object_mut()
                .unwrap();
            board_row.insert("conflict".into(), json!("none"));
            board_row.remove("merge");
            board_row.extend(settled.clone());
            let row = r["facts"]["product"]["tasks"]["fixture-task"]
                .as_object_mut()
                .unwrap();
            row.insert("conflict".into(), json!("none"));
            row.remove("merge");
            row.extend(settled);
        });
        let (client, mut inbox, mut store) = setup(&peer);
        apply(
            &client,
            &mut inbox,
            &mut store,
            ClientRequest::Board { project: project() },
        );
        let mut index = selectors::WorkspaceIndex::default();
        index.reconcile(store.snapshot());
        let board_view = index.task(&task()).unwrap();
        assert_eq!(
            board_view
                .presentation()
                .integration
                .as_ref()
                .unwrap()
                .committed,
            committed
        );
        assert_eq!(board_view.fact.text, text);

        apply(
            &client,
            &mut inbox,
            &mut store,
            ClientRequest::ProjectFacts {
                scope: ReadScope::Project(project()),
            },
        );
        index.reconcile(store.snapshot());
        let model = session_model(&index, store.snapshot(), &task()).unwrap();
        assert!(model.view.overlay.is_some());
        assert_eq!(
            model
                .view
                .presentation()
                .integration
                .as_ref()
                .unwrap()
                .committed,
            committed
        );
        assert_eq!(model.view.fact.text, text);
        assert_eq!(state_chip(&model, Some(true)).fact.text, text);
        let rows = phases(&model, None);
        let last = rows.last().unwrap();
        assert_eq!(last.label, phase);
        assert_eq!(last.state, PhaseState::Done);
    }
}

#[test]
fn draft_and_offline_row_use_saved_links_and_last_known_status() {
    use workspace_client_core::{
        store::session_model::{session_model, state_chip},
        views::sprint::word_of,
    };
    let peer = Peer::new();
    peer.set(|r| {
        let board = &mut r["board"]["boardProduct"];
        board["sprints"][0]["taskIds"] = json!(["fixture-task"]);
        board["tasks"]["fixture-task"] = json!({"status":"draft","dependencies":["another-task"]});
    });
    let (client, mut inbox, mut store) = setup(&peer);
    let intent = || ClientRequest::Board { project: project() };
    let (read, reply) = request(&client, &mut inbox, intent());
    let ClientReply::Store(input) = reply.unwrap() else {
        panic!("expected board")
    };
    store.apply(*input).unwrap();
    let mut index = selectors::WorkspaceIndex::default();
    index.reconcile(store.snapshot());
    assert_eq!(
        index.task(&task()).unwrap().fact.text,
        "Waits for Nearby task"
    );

    peer.set(|r| {
        r["board"]["boardProduct"]["tasks"]["fixture-task"]["dependencies"] = json!([]);
    });
    apply(&client, &mut inbox, &mut store, intent());
    index.reconcile(store.snapshot());
    assert_eq!(index.task(&task()).unwrap().fact.text, "Queued in Planning");

    let id = project().machine_id;
    let mut machine = (**store.snapshot().machines.get(&id).unwrap()).clone();
    machine.connection.state = ConnectionState::Disconnected;
    store
        .apply(StoreInput::Machine {
            read: ReadIdentity {
                scope: ReadScope::Machine(id),
                connection_generation: read.connection_generation,
                service_generation: None,
                version: None,
                high_watermark: None,
                order: read.order,
            },
            machine: Box::new(machine),
        })
        .unwrap();
    index.reconcile(store.snapshot());
    let model = session_model(&index, store.snapshot(), &task()).unwrap();
    let view = &model.view;
    assert!(view.unknown);
    assert_eq!(view.fact.text, "Last known: Not started");
    assert_eq!(state_chip(&model, Some(true)).fact.text, view.fact.text);
    let sprint = view.sprint.as_ref().unwrap();
    let key = SprintKey {
        project: project(),
        sprint_id: sprint.id.clone(),
    };
    assert_eq!(
        word_of(view, false, &index, &key, sprint).text,
        view.fact.text
    );
}

#[test]
fn automatic_member_prefers_a_recorded_queue_hold_over_its_run_status() {
    use workspace_client_core::store::session_model::{session_model, state_chip};
    let peer = Peer::new();
    peer.set(|r| {
        let board = &mut r["board"]["boardProduct"];
        let sprint = &mut board["sprints"][0];
        sprint["taskIds"] = json!(["fixture-task"]);
        sprint["runMode"] = json!("automatic");
        sprint["queueState"] = json!("paused");
        sprint["automaticQueue"] = json!({
            "kind":"settlement_blocked","taskId":"fixture-task",
            "code":"workspace_drift","reason":"The accepted files changed","needsOwner":true
        });
        board["tasks"]["fixture-task"] = json!({"status":"ready_to_merge","conflict":"none"});
    });
    let (client, mut inbox, mut store) = setup(&peer);
    apply(
        &client,
        &mut inbox,
        &mut store,
        ClientRequest::Board { project: project() },
    );
    let mut index = selectors::WorkspaceIndex::default();
    index.reconcile(store.snapshot());
    let model = session_model(&index, store.snapshot(), &task()).unwrap();
    assert_eq!(model.view.fact.text, "The accepted files changed");
    assert_eq!(selectors::card_fact(&model.view), model.view.fact);
    assert_eq!(state_chip(&model, Some(true)).fact, model.view.fact);
}

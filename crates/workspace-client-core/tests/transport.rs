use serde_json::{json, Value};
use std::{
    sync::{
        atomic::{AtomicU8, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};
use tokio::{
    io::{duplex, AsyncReadExt},
    sync::broadcast,
};
use workspace_client::{
    frames::{read_frame, write_frame},
    BoxFuture, Connector, Stream,
};
use workspace_client_core::{
    client::{
        ClientError, ClientEvent, ClientInbox, ClientProfile, ClientReply, ClientRequest,
        InboxError, RequestId, SubscriptionId, WorkspaceClient,
    },
    model::{
        ConnectionState, ExecutionKey, ProjectKey, ProjectionUpdate, ReadScope, RefreshReason,
        StoreInput, TaskKey,
    },
    transport::{
        diagnostics::{StallEvent, StallProbe, STALL_AFTER},
        RuntimeClient, RuntimeConfig,
    },
};
use workspace_protocol::{
    core::{CoreCommand, RequestEnvelope, TaskText},
    read::{BoardSnapshotReply, HistoryFollowRequest},
};

const BOARD: &str = include_str!("fixtures/board-snapshot.json");
const WAIT: Duration = Duration::from_secs(8);

fn project() -> ProjectKey {
    ProjectKey {
        machine_id: "fixture-machine".into(),
        project_id: "fixture-project".into(),
    }
}

#[derive(Clone)]
struct Peer {
    notices: broadcast::Sender<Option<Value>>,
    methods: Arc<Mutex<Vec<String>>>,
    mode: Arc<AtomicU8>,
}

impl Peer {
    fn new() -> Self {
        Self {
            notices: broadcast::channel(128).0,
            methods: Arc::default(),
            mode: Arc::default(),
        }
    }

    fn emit(&self, params: Value) {
        self.notices
            .send(Some(
                json!({"jsonrpc":"2.0","method":"service.event","params":params}),
            ))
            .unwrap();
    }

    fn calls(&self, method: &str) -> usize {
        self.methods
            .lock()
            .unwrap()
            .iter()
            .filter(|name| name.as_str() == method)
            .count()
    }

    fn start(&self, profile: ClientProfile, events: usize) -> (RuntimeClient, ClientInbox) {
        RuntimeClient::with_connector(
            project().machine_id,
            profile,
            Arc::new(self.clone()),
            RuntimeConfig {
                event_capacity: events,
                startup_grace: Duration::ZERO,
                reconnect_grace: Duration::ZERO,
                ..RuntimeConfig::default()
            },
        )
        .unwrap()
    }
}

impl Connector for Peer {
    fn connect(&self) -> BoxFuture<'_, Result<Stream, String>> {
        Box::pin(async move {
            if self.mode.load(Ordering::Acquire) == 4 {
                return Err("service_unavailable".into());
            }
            let (client, mut server) = duplex(16 * 1024);
            let mut notices = self.notices.subscribe();
            let methods = self.methods.clone();
            let mode = self.mode.clone();
            tokio::spawn(async move {
                let Ok(request) = read_frame(&mut server).await else {
                    return;
                };
                let method = request["method"].as_str().unwrap();
                methods.lock().unwrap().push(method.into());
                let mut id = request["id"].clone();
                let result = match method {
                    "service.subscribe" | "service.subscribe.code" | "native.history.follow" => {
                        json!({"subscribed":true})
                    }
                    "projects.list" => {
                        json!([{"projectId":"fixture-project","activation":{},"canonicalRoot":"/fixture/project","displayName":"Fixture"}])
                    }
                    "service.capabilities" => {
                        json!({"methods":["native.board.snapshot","sidebar.read","terminal.open","remote.status"]})
                    }
                    "native.board.snapshot" => serde_json::from_str(BOARD).unwrap(),
                    "sidebar.read" => match mode.load(Ordering::Acquire) {
                        1 => {
                            id = json!("foreign-response");
                            json!({"initialized":true,"marks":[]})
                        }
                        2 => {
                            let _ = server.read_u8().await;
                            return;
                        }
                        3 => {
                            let _ = write_frame(
                                &mut server,
                                &json!({"jsonrpc":"2.0","id":id,
                                "error":{"code":-32000,"message":"project_not_found"}}),
                            )
                            .await;
                            return;
                        }
                        _ => json!({"initialized":true,"marks":[]}),
                    },
                    "workspace" => return, // the request arrived; its response was lost
                    _ => return,
                };
                if write_frame(
                    &mut server,
                    &json!({"jsonrpc":"2.0","id":id,"result":result}),
                )
                .await
                .is_err()
                {
                    return;
                }
                if method == "native.history.follow" {
                    let event = json!({"jsonrpc":"2.0","method":"service.event","params":{
                        "type":"native_history_page","projectId":"fixture-project","taskId":"fixture-task",
                        "executionId":"fixture-execution","generation":"fixture-generation","fromCursor":null,
                        "throughSequence":"3","page":{"items":[],"nextCursor":null,"highWatermark":"0","tailCursor":"nt1.fixture"}
                    }});
                    let _ = write_frame(&mut server, &event).await;
                    let _ = server.read_u8().await;
                } else if method.starts_with("service.subscribe") {
                    loop {
                        tokio::select! {
                            _ = server.read_u8() => break,
                            notice = notices.recv() => {
                                let Ok(Some(value)) = notice else { break; };
                                if write_frame(&mut server, &value).await.is_err() { break; }
                            }
                        }
                    }
                }
            });
            Ok(Box::new(client) as Stream)
        })
    }
}

fn next(inbox: &mut ClientInbox, accept: impl Fn(&ClientEvent) -> bool) -> ClientEvent {
    let start = Instant::now();
    loop {
        match inbox.try_recv() {
            Ok(event) if accept(&event) => return event,
            Ok(_) | Err(InboxError::Empty) if start.elapsed() < WAIT => {
                std::thread::sleep(Duration::from_millis(2))
            }
            _ => panic!("expected client event not observed before deadline"),
        }
    }
}

fn connected(inbox: &mut ClientInbox) -> u64 {
    match next(
        inbox,
        |e| matches!(e, ClientEvent::Connection { info, .. } if info.state == ConnectionState::Connected),
    ) {
        ClientEvent::Connection { generation, .. } => generation,
        _ => unreachable!(),
    }
}

fn submit(client: &RuntimeClient, request: ClientRequest) -> RequestId {
    client.try_submit(request).unwrap()
}

fn reply(inbox: &mut ClientInbox, id: RequestId) -> Result<ClientReply, ClientError> {
    match next(
        inbox,
        |e| matches!(e, ClientEvent::Reply { request, .. } if *request == id),
    ) {
        ClientEvent::Reply { result, .. } => result,
        _ => unreachable!(),
    }
}

fn subscribe(client: &RuntimeClient, inbox: &mut ClientInbox) -> SubscriptionId {
    let id = submit(
        client,
        ClientRequest::Subscribe {
            scope: ReadScope::Project(project()),
        },
    );
    let ClientReply::Subscribed(subscription) = reply(inbox, id).unwrap() else {
        panic!("no subscription");
    };
    subscription
}

#[test]
fn board_reply_is_decoded_and_scope_bound_and_phone_capabilities_are_filtered() {
    let fixture: BoardSnapshotReply = serde_json::from_str(BOARD).unwrap();
    fixture.validate().unwrap();
    let peer = Peer::new();
    let (client, mut inbox) = peer.start(ClientProfile::Phone, 32);
    let initial = connected(&mut inbox);
    let id = submit(
        &client,
        ClientRequest::Capabilities {
            machine: project().machine_id,
        },
    );
    let ClientReply::Capabilities(caps) = reply(&mut inbox, id).unwrap() else {
        panic!("missing capabilities");
    };
    assert!(caps.methods.contains("native.board.snapshot"));
    assert!(!caps.methods.contains("terminal.open") && !caps.methods.contains("remote.status"));

    let id = submit(&client, ClientRequest::Board { project: project() });
    let event = next(
        &mut inbox,
        |e| matches!(e, ClientEvent::Reply { request, .. } if *request == id),
    );
    let ClientEvent::Reply {
        read,
        result: Ok(ClientReply::Store(input)),
        ..
    } = event
    else {
        panic!("board not decoded");
    };
    assert_eq!(read.connection_generation, initial);
    assert_eq!(
        read.service_generation.as_deref(),
        Some("fixture-generation")
    );
    assert_eq!(read.scope, ReadScope::Project(project()));
    let StoreInput::Projection { update, .. } = *input else {
        panic!("expected projection");
    };
    assert!(
        matches!(*update, ProjectionUpdate::Board(board) if board.projection.project_id == "fixture-project")
    );
    assert_eq!(peer.calls("native.board.snapshot"), 1);
    assert_eq!(peer.calls("service.capabilities"), 1);
}

#[test]
fn refused_intents_do_not_reach_the_peer_and_machine_refusals_keep_the_shell_text() {
    let peer = Peer::new();
    let (client, mut inbox) = peer.start(ClientProfile::Phone, 32);
    connected(&mut inbox);
    let id = submit(
        &client,
        ClientRequest::FollowHistory {
            execution: execution(),
            request: history(),
        },
    );
    assert!(
        matches!(reply(&mut inbox, id), Err(ClientError::Refused { code, .. }) if code == "bridge_request_refused")
    );
    let id = submit(
        &client,
        ClientRequest::LiveSprintGraph {
            sprint: workspace_client_core::model::SprintKey {
                project: project(),
                sprint_id: "fixture-sprint".into(),
            },
        },
    );
    assert!(
        matches!(reply(&mut inbox, id), Err(ClientError::Refused { code, .. }) if code == "remote_operation_refused")
    );
    let mut wrong = project();
    wrong.machine_id = "another-machine".into();
    let id = submit(&client, ClientRequest::SidebarRead { project: wrong });
    assert!(
        matches!(reply(&mut inbox, id), Err(ClientError::Refused { code, .. }) if code == "machine_not_open")
    );
    assert_eq!(
        peer.calls("native.history.follow")
            + peer.calls("machine.call")
            + peer.calls("sidebar.read"),
        0
    );

    peer.mode.store(3, Ordering::Release);
    let id = submit(&client, ClientRequest::SidebarRead { project: project() });
    assert!(
        matches!(reply(&mut inbox, id), Err(ClientError::Refused { message, .. })
        if message == "This project is no longer on this machine.")
    );
    peer.mode.store(1, Ordering::Release);
    let id = submit(&client, ClientRequest::SidebarRead { project: project() });
    assert!(matches!(
        reply(&mut inbox, id),
        Err(ClientError::InvalidMessage)
    ));
    peer.mode.store(0, Ordering::Release);
    let id = submit(&client, ClientRequest::SidebarRead { project: project() });
    assert!(matches!(reply(&mut inbox, id), Ok(ClientReply::Store(_))));
}

fn delta(from: u64) -> Value {
    json!({
        "type":"native_delta","projectId":"fixture-project","batch":{
            "generation":"fixture-generation","streamKey":{"scope":"project","project_id":"fixture-project"},
            "fromSequence":from.to_string(),"throughSequence":from.to_string(),
            "changes":[{"kind":"task","id":"fixture-task","baseVersion":(from - 1).to_string(),
                "newVersion":from.to_string(),"operation":{"type":"remove"}}]
        }
    })
}

#[test]
fn validated_deltas_are_scoped_and_a_gap_requests_resync_instead_of_applying() {
    let peer = Peer::new();
    let (client, mut inbox) = peer.start(ClientProfile::Desktop, 32);
    connected(&mut inbox);
    let subscription = subscribe(&client, &mut inbox);
    peer.emit(delta(4));
    let event = next(&mut inbox, |e| {
        matches!(e, ClientEvent::Subscription { subscription: s, input }
        if *s == subscription && matches!(**input, StoreInput::Projection { .. }))
    });
    assert!(matches!(event, ClientEvent::Subscription { input, .. }
        if matches!(&*input, StoreInput::Projection { read, update }
            if read.scope == ReadScope::Project(project()) && matches!(&**update, ProjectionUpdate::Delta(_)))));
    peer.emit(delta(4)); // a duplicate should emit nothing
    peer.emit(delta(6)); // missing 5 requires a scoped refresh
    let _ = next(&mut inbox, |e| {
        if let ClientEvent::Subscription { input, .. } = e {
            assert!(!matches!(**input, StoreInput::Projection { .. }));
            return matches!(
                **input,
                StoreInput::Invalidate {
                    reason: RefreshReason::ResyncRequired,
                    ..
                }
            );
        }
        false
    });
}

#[test]
fn reconnect_invalidates_the_scope_without_repeating_an_uncertain_action() {
    let peer = Peer::new();
    let (client, mut inbox) = peer.start(ClientProfile::Desktop, 32);
    let initial = connected(&mut inbox);
    let subscription = subscribe(&client, &mut inbox);
    peer.emit(json!({"type":"sidebar_seen","projectId":"fixture-project"}));
    assert!(
        matches!(next(&mut inbox, |e| matches!(e, ClientEvent::Subscription { subscription: s, .. } if *s == subscription)),
        ClientEvent::Subscription { input, .. } if matches!(*input, StoreInput::Invalidate { scope: ReadScope::Project(_), .. }))
    );

    let id = submit(
        &client,
        ClientRequest::Command {
            project: project(),
            request: RequestEnvelope {
                protocol: Default::default(),
                request_id: "create-once".into(),
                project_id: Some("fixture-project".into()),
                expected_version: None,
                expected_owner_epoch: None,
                body: CoreCommand::TaskCreate(TaskText {
                    task_id: "fixture-project".into(),
                    description: "Test draft".into(),
                }),
            },
        },
    );
    assert!(matches!(
        reply(&mut inbox, id),
        Err(ClientError::OutcomeUnknown)
    ));
    peer.mode.store(4, Ordering::Release);
    peer.notices.send(None).unwrap();
    next(
        &mut inbox,
        |e| matches!(e, ClientEvent::Connection { info, .. } if info.state == ConnectionState::Disconnected),
    );
    peer.mode.store(0, Ordering::Release);
    let reconnected = connected(&mut inbox);
    assert!(reconnected > initial);
    let event = next(&mut inbox, |e| {
        matches!(e, ClientEvent::Subscription { input, .. }
        if matches!(**input, StoreInput::Invalidate { reason: RefreshReason::Reconnected, .. }))
    });
    assert!(matches!(event, ClientEvent::Subscription { input, .. }
        if matches!(*input, StoreInput::Invalidate { connection_generation, .. } if connection_generation == reconnected)));
    assert_eq!(peer.calls("workspace"), 1);
}

fn execution() -> ExecutionKey {
    ExecutionKey {
        task: TaskKey {
            project: project(),
            task_id: "fixture-task".into(),
        },
        execution_id: "fixture-execution".into(),
    }
}
fn history() -> HistoryFollowRequest {
    HistoryFollowRequest {
        project_id: "fixture-project".into(),
        task_id: "fixture-task".into(),
        execution_id: "fixture-execution".into(),
        generation: None,
        cursor: None,
        limit: 20,
    }
}

#[test]
fn a_waiting_history_frame_does_not_stop_reads_and_unsubscribe_cancels_the_wait() {
    let peer = Peer::new();
    let (client, mut inbox) = peer.start(ClientProfile::Desktop, 32);
    connected(&mut inbox);
    let id = submit(
        &client,
        ClientRequest::FollowHistory {
            execution: execution(),
            request: history(),
        },
    );
    let ClientReply::Subscribed(subscription) = reply(&mut inbox, id).unwrap() else {
        panic!("no history");
    };
    let id = submit(&client, ClientRequest::NextHistoryFrame { subscription });
    assert!(
        matches!(reply(&mut inbox, id), Ok(ClientReply::Store(input))
        if matches!(&*input, StoreInput::Conversation(update) if update.read.scope == ReadScope::Execution(execution())))
    );
    let waiting = submit(&client, ClientRequest::NextHistoryFrame { subscription });
    let id = submit(&client, ClientRequest::SidebarRead { project: project() });
    assert!(matches!(reply(&mut inbox, id), Ok(ClientReply::Store(_))));
    client.try_unsubscribe(subscription).unwrap();
    assert!(matches!(
        reply(&mut inbox, waiting),
        Err(ClientError::Cancelled)
    ));
    next(
        &mut inbox,
        |e| matches!(e, ClientEvent::SubscriptionEnded { subscription: s, error: None } if *s == subscription),
    );
    assert_eq!(peer.calls("native.history.follow"), 1);
}

#[test]
fn the_app_can_stall_without_a_service_disconnect_or_replayed_read() {
    let peer = Peer::new();
    let (client, mut inbox) = peer.start(ClientProfile::Desktop, 32);
    connected(&mut inbox);
    client.traffic().take();
    let sent = Instant::now();
    let mut probe = StallProbe::new(sent);
    assert!(probe
        .waiting(sent + STALL_AFTER, &client.traffic())
        .is_none());
    let id = submit(&client, ClientRequest::SidebarRead { project: project() });
    let deadline = Instant::now() + WAIT;
    while peer.calls("sidebar.read") != 1 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(2));
    }
    let report = probe
        .waiting(
            sent + STALL_AFTER + Duration::from_millis(1),
            &client.traffic(),
        )
        .unwrap();
    assert_eq!(report.event, StallEvent::MainThreadStall);
    assert_eq!(report.traffic.requests.get("sidebar.read"), Some(&1));
    assert!(probe
        .waiting(sent + Duration::from_secs(3), &client.traffic())
        .is_none());
    assert!(matches!(reply(&mut inbox, id), Ok(ClientReply::Store(_))));
    assert_eq!(
        probe
            .acknowledged(sent + Duration::from_secs(3), &client.traffic())
            .unwrap()
            .event,
        StallEvent::MainThreadRecovered
    );
    assert_eq!(peer.calls("sidebar.read"), 1);
}

#[test]
fn slow_read_cancels_and_request_pressure_is_bounded_even_while_not_draining() {
    let peer = Peer::new();
    let (client, mut inbox) = peer.start(ClientProfile::Desktop, 32);
    connected(&mut inbox);
    peer.mode.store(2, Ordering::Release);
    let id = submit(&client, ClientRequest::SidebarRead { project: project() });
    client.try_cancel(id).unwrap();
    assert!(matches!(reply(&mut inbox, id), Err(ClientError::Cancelled)));
    for _ in 0..48 {
        submit(&client, ClientRequest::SidebarRead { project: project() });
    }
    assert!(matches!(
        client.try_submit(ClientRequest::SidebarRead { project: project() }),
        Err(workspace_client_core::client::SubmitError::Full)
    ));
    client.close();
    assert!(matches!(
        client.try_submit(ClientRequest::SidebarRead { project: project() }),
        Err(workspace_client_core::client::SubmitError::Closed)
    ));
}

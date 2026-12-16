//! A worker's command still queued for launch admission near its call's launch budget
//! is parked: the call answers "queued, will run" instead of expiring.
use super::*;
use cortex_core::{channels::Principal, lifecycle::TaskMachine, ProjectKey, StoreChannel};

struct Fixture {
    _project: ScratchDir,
    root: PathBuf,
    executor: Arc<StoreExecutor>,
    credential: Credential,
    namespace: String,
}

async fn fixture() -> Fixture {
    let project = ScratchDir::create(&std::env::temp_dir()).unwrap();
    let root = project.0.clone();
    let key = ProjectKey::new(&root, StoreChannel::Dev).unwrap();
    let executor = Arc::new(StoreExecutor::open(key).unwrap());
    let credential = recv(
        executor
            .publication(|store| {
                let owner = TaskMachine::new(store).create("t", "park fixture", "owner")?;
                store.write(|db| {
                    db.execute(
                        "UPDATE runtime_tasks SET state='EXECUTING',revision=1 WHERE task_id='t'",
                        [],
                    )?;
                    db.execute(
                        "INSERT INTO runtime_nodes VALUES ('t',1,'node','worker-explorer','Inspect','[]','[]','execution','running','a',NULL)",
                        [],
                    )?;
                    let c = channels::issue_tx(
                        db,
                        "t",
                        &owner,
                        Principal::Worker { assignment: "a" },
                    )?;
                    channels::bind_session_tx(db, &c, "a-session")?;
                    access::switch_tx(db, "t", "guarded", "fixture-guarded", "acp_set_mode")?;
                    Ok(c)
                })
            })
            .unwrap(),
    )
    .await
    .unwrap();
    Fixture {
        _project: project,
        root,
        executor,
        credential,
        namespace: format!("cortex.test.{}", crate::native_effects::identity().unwrap()),
    }
}

/// The wire budget leaves half a second before the park point.
fn wire() -> cortex_engine::broker::CommandRequest {
    cortex_engine::broker::CommandRequest::new(
        watch::channel(false).1,
        cortex_engine::broker::COMMAND_PARK_MARGIN + Duration::from_millis(500),
    )
}

async fn call(f: &Fixture, running: &Running, bound: Duration) -> Value {
    let args = json!({"argv":["cargo","test"],"request_key":"queued-test"});
    let launch = execute(
        f.executor.clone(),
        f.credential.clone(),
        f.root.clone(),
        None,
        Vec::new(),
        running.clone(),
        "command_run",
        args,
        false,
        None,
    );
    let launch = cortex_engine::broker::with_command_request(wire(), launch);
    let launch = crate::native_resources::COMMAND_ADMISSION_BOUND_FIXTURE.scope(bound, launch);
    let reply =
        crate::native_resources::COMMAND_NAMESPACE_FIXTURE.scope(f.namespace.clone(), launch);
    tokio::time::timeout(Duration::from_secs(10), reply)
        .await
        .expect("a queued command answers before its launch budget runs out")
        .unwrap()
}

async fn receipt(f: &Fixture) -> Value {
    let raw: String = recv(
        f.executor
            .read(|db| {
                Ok(db.query_row(
                    "SELECT result_json FROM runtime_requests WHERE request_key='queued-test'",
                    [],
                    |r| r.get(0),
                )?)
            })
            .unwrap(),
    )
    .await
    .unwrap();
    serde_json::from_str(&raw).unwrap()
}

async fn events(f: &Fixture, kind: &'static str) -> i64 {
    recv(
        f.executor
            .read(move |db| {
                Ok(db.query_row(
                    "SELECT count(*) FROM runtime_events WHERE task_id='t' AND type=?",
                    [kind],
                    |r| r.get(0),
                )?)
            })
            .unwrap(),
    )
    .await
    .unwrap()
}

async fn settled(f: &Fixture, running: &Running, reference: &str) -> Value {
    let done = running
        .lock()
        .await
        .get(reference)
        .map(|entry| entry.done.clone());
    if let Some(mut done) = done {
        tokio::time::timeout(Duration::from_secs(10), done.wait_for(|d| *d))
            .await
            .expect("a parked command that never starts still settles")
            .unwrap();
    }
    receipt(f).await
}

/// Owner stores 2026-12-11: commands queued for admission failed with
/// `command_request_expired_before_start` at the call's 240-second budget. Parked, the
/// call answers queued with the command's reference, the command keeps its place, the
/// queued receipt is waitable, and a stop while queued settles it as not started.
#[tokio::test]
async fn a_command_queued_near_its_call_budget_is_parked_and_a_stop_settles_it() {
    let f = fixture().await;
    let held = crate::native_resources::hold_command_cycle_for_test(&f.namespace);
    let running = Running::default();
    let started = std::time::Instant::now();
    let reply = call(&f, &running, Duration::from_secs(2)).await;
    assert!(started.elapsed() < Duration::from_secs(5));
    let body = &reply["structuredContent"];
    assert_eq!(body["state"], "queued", "{reply}");
    assert_eq!(body["settled"], false);
    assert_eq!(body["launched"], false);
    assert_eq!(body["queued_for"], "launch_admission");
    assert_eq!(body["next_action"], "command_wait");
    let reference = body["tool_call_ref"].as_str().unwrap().to_owned();
    assert!(body["message"]
        .as_str()
        .unwrap()
        .contains("queued for launch admission"));
    let executor = f.executor.clone();
    // Stay under pressure past both admission deadlines. The same receipt
    // remains pending and can still be stopped without releasing a payload.
    tokio::time::sleep(Duration::from_millis(2200)).await;
    let queued = receipt(&f).await;
    assert_eq!(queued["launch_phase"], "queued");
    assert_eq!(queued["tool_call_ref"], reference.as_str());
    assert_eq!(events(&f, "NATIVE_COMMAND_QUEUED").await, 1);
    assert_eq!(events(&f, "NATIVE_COMMAND_PENDING_REPLY").await, 1);
    assert_eq!(events(&f, "NATIVE_COMMAND_STARTED").await, 0);
    // Status reads the queued receipt; the command is a live entry a wait can follow.
    let (task, channel, r) = (
        "t".to_owned(),
        f.credential.channel_id.clone(),
        reference.clone(),
    );
    let status = recv(
        executor
            .publication(move |store| {
                crate::native_command_handles::status(store, &task, &channel, &r)
            })
            .unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(status["structuredContent"]["state"], "queued");
    {
        let entries = running.lock().await;
        let entry = entries
            .get(&reference)
            .expect("parked command is a running entry");
        assert!(!*entry.done.borrow());
        crate::native_owner_controls::request_stop(
            &entry.cancel,
            &entry.origin,
            crate::native_command_supervisor::StopReason::OwnerStopped,
        );
    }
    let settled = settled(&f, &running, &reference).await;
    assert_eq!(settled["settled"], true, "{settled}");
    assert_eq!(settled["failure"], "command_not_started");
    assert_eq!(settled["cause"], "owner_stopped");
    assert_eq!(events(&f, "NATIVE_COMMAND_STARTED").await, 0);
    assert_eq!(events(&f, "NATIVE_COMMAND_FINISHED").await, 1);
    tokio::time::timeout(Duration::from_secs(5), async {
        while !running.lock().await.is_empty() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the parked entry is removed once settled");
    drop(held);
    tokio::task::spawn_blocking(move || drop(f)).await.unwrap();
}

#[tokio::test]
async fn parking_at_final_admission_keeps_the_same_intent_and_stop_signal() {
    let f = fixture().await;
    let running = Running::default();
    let reference = new_command_reference().unwrap();
    let credential = f.credential.clone();
    let r = reference.clone();
    let identity = recv(
        f.executor
            .write(move |db| {
                let identity =
                    channels::authenticate(db, &credential.channel_id, credential.secret(), true)?;
                write_intent_tx(
                    db,
                    false,
                    "t",
                    "queued-test",
                    &credential.channel_id,
                    "command_run",
                    "digest",
                    &json!({"complete":false, "tool_call_ref":r, "argv":["cargo","test"]}),
                )?;
                Ok(identity)
            })
            .unwrap(),
    )
    .await
    .unwrap();
    let park = Arc::new(Park::new(wire()));
    *park.state.lock().await = ParkState::Preparing;
    let context = ParkContext {
        park: park.clone(),
        executor: f.executor.clone(),
        credential: f.credential.clone(),
        running: running.clone(),
        identity,
        key: "queued-test".into(),
        argv: json!(["cargo", "test"]),
        hash: "digest".into(),
        reference: reference.clone(),
        suggest_wait: true,
    };
    let mut stop = park.cancel.subscribe();
    let reply = park_queued(context, async move {
        stop.wait_for(|stopped| *stopped).await.unwrap();
        park.admitted().await?;
        panic!("a stopped command must not launch")
    })
    .await
    .unwrap();
    assert_eq!(reply["structuredContent"]["tool_call_ref"], reference);
    assert_eq!(receipt(&f).await["launch_phase"], "queued");
    assert_eq!(events(&f, "NATIVE_COMMAND_PENDING_REPLY").await, 1);
    {
        let entries = running.lock().await;
        let entry = &entries[&reference];
        crate::native_owner_controls::request_stop(
            &entry.cancel,
            &entry.origin,
            StopReason::OwnerStopped,
        );
    }
    assert_eq!(
        settled(&f, &running, &reference).await["cause"],
        "owner_stopped"
    );
    tokio::task::spawn_blocking(move || drop(f)).await.unwrap();
}

#[tokio::test]
async fn admission_after_parking_binds_the_queued_receipt() {
    let (_close, closed) = watch::channel(false);
    let request = cortex_engine::broker::CommandRequest::new(closed, Duration::from_secs(5));
    let park = Park::new(request.clone());
    assert!(!park.admitted().await.unwrap());
    let park = Park::new(request);
    *park.state.lock().await = ParkState::Parked;
    assert!(park.admitted().await.unwrap());
    // A stop while parked refuses the launch even when admission clears.
    let park = Park::new(cortex_engine::broker::CommandRequest::new(
        watch::channel(false).1,
        Duration::from_secs(5),
    ));
    *park.state.lock().await = ParkState::Parked;
    park.cancel.send_replace(true);
    assert_eq!(
        park.admitted().await.unwrap_err().code(),
        "stop_origin_unknown"
    );
}

#[test]
fn a_parked_launch_turns_its_queued_receipt_into_the_intent() {
    let mut db = rusqlite::Connection::open_in_memory().unwrap();
    db.execute_batch(include_str!("../../../cortex-core/src/store/schema.sql"))
        .unwrap();
    let db = db.transaction().unwrap();
    db.execute_batch("INSERT INTO tasks VALUES ('t','/project','now');")
        .unwrap();
    let intent =
        json!({"complete":false,"tool_call_ref":"native-command:q","argv":["cargo","test"]});
    db.execute(
        "INSERT INTO runtime_requests VALUES ('t','k','ch','command_run','h',?)",
        [
            json!({"complete":false,"tool_call_ref":"native-command:q","argv":["cargo","test"],
            "launch_phase":"queued"})
            .to_string(),
        ],
    )
    .unwrap();
    write_intent_tx(&db, true, "t", "k", "ch", "command_run", "h", &intent).unwrap();
    let raw: String = db
        .query_row(
            "SELECT result_json FROM runtime_requests WHERE request_key='k'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(serde_json::from_str::<Value>(&raw).unwrap(), intent);
    // Bound once: the receipt is no longer queued, so a second bind is refused.
    assert_eq!(
        write_intent_tx(&db, true, "t", "k", "ch", "command_run", "h", &intent)
            .unwrap_err()
            .code(),
        "command_outcome_unknown"
    );
    // A queued receipt settled while it waited (stopped or recovered) never launches.
    db.execute(
        "INSERT INTO runtime_requests VALUES ('t','s','ch','command_run','h',?)",
        [
            json!({"complete":false,"settled":true,"failure":"command_not_started",
            "tool_call_ref":"native-command:s","launch_phase":"queued"})
            .to_string(),
        ],
    )
    .unwrap();
    let stopped = json!({"complete":false,"tool_call_ref":"native-command:s"});
    assert!(write_intent_tx(&db, true, "t", "s", "ch", "command_run", "h", &stopped).is_err());
    // An unparked launch inserts its intent.
    let fresh = json!({"complete":false,"tool_call_ref":"native-command:n"});
    write_intent_tx(&db, false, "t", "n", "ch", "command_run", "h", &fresh).unwrap();
}

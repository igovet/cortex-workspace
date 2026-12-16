//! Native policies exercised on disposable format-12 stores. Each case names
//! its Python behavioral oracle; fake observations are not live qualification.
mod support;
use cortex_core::{
    lifecycle::{event_tx, waits::*, TaskMachine},
    ownership::OwnerEpoch,
    ports::ProcessObservation,
    scheduler::{policy::*, retry::*, *},
    CoreResult, Store,
};
use rusqlite::Transaction;
use serde_json::json;
use support::*;
struct Allow;
impl SchedulingPolicy for Allow {
    fn may_claim(&self, _: &Transaction<'_>, _: &str, _: &str) -> CoreResult<bool> {
        Ok(true)
    }
}
fn setup() -> (Project, Store, OwnerEpoch) {
    let p = Project::new();
    let s = p.open();
    let o = TaskMachine::new(&s).create("t", "goal", "owner").unwrap();
    s.write(|db| {
        db.execute("UPDATE runtime_tasks SET state='EXECUTING',revision=1", [])?;
        Ok(())
    })
    .unwrap();
    (p, s, o)
}
fn node(
    db: &Transaction<'_>,
    task: &str,
    id: &str,
    role: &str,
    scope: &[&str],
    deps: &[&str],
) -> CoreResult<()> {
    db.execute("INSERT INTO runtime_nodes(task_id,revision,node_id,role,objective,dependencies_json,scope_json,stage,status)
        VALUES (?,1,?,?,'objective',?,?,'execution','pending')",
        (task,id,role,json!(deps).to_string(),json!(scope).to_string()))?;
    Ok(())
}
fn bind(db: &Transaction<'_>, task: &str, node: &str, a: &str, x: &str, c: &str) -> CoreResult<()> {
    db.execute(
        "UPDATE runtime_nodes SET status='running',assignment_ref=? WHERE task_id=? AND node_id=?",
        (a, task, node),
    )?;
    db.execute("INSERT INTO delegation_provisioning(idempotency_key,task_id,attempt_id,role_id,step,status,channel_id,engine_session_ref,owner_epoch,created_at,updated_at)
        VALUES (?,?,?,'worker-backend-dev','ready','ready',?,?,1,'now','now')",(a,task,x,c,format!("es-{x}")))?;
    db.execute("INSERT INTO trusted_channels(channel_id,secret_hash,task_id,principal_thread_id,role,attempt_id,owner_epoch,issued_at)
        VALUES (?,'fixture',?,'thread','worker',?,1,'now')",(c,task,x))?;
    Ok(())
}
fn names(s: &Store, refs: &[String]) -> Vec<String> {
    s.read(|db| {
        refs.iter()
            .map(|a| {
                Ok(db.query_row(
                    "SELECT node_id FROM runtime_nodes WHERE assignment_ref=?",
                    [a],
                    |r| r.get(0),
                )?)
            })
            .collect()
    })
    .unwrap()
}

#[test]
fn a_failed_writer_holds_dependencies_and_overlapping_writes() {
    let (_project, store, owner) = setup();
    store.write(|db| {
        node(db, "t", "failed", "worker-backend-dev", &["src/**"], &[])?;
        node(db, "t", "dependent", "worker-backend-dev", &["docs/dependent.md"], &["failed"])?;
        node(db, "t", "overlap", "worker-backend-dev", &["src/main.rs"], &[])?;
        node(db, "t", "independent", "worker-backend-dev", &["docs/independent.md"], &[])?;
        db.execute(
            "UPDATE runtime_nodes SET status='failed',assignment_ref='failed-attempt' WHERE node_id='failed'",
            [],
        )?;

        let claims = claim_ready_tx(db, "t", &owner, "native-host", &Allow)?;
        assert_eq!(claims.len(), 1);
        assert_eq!(db.query_row(
            "SELECT node_id FROM runtime_nodes WHERE assignment_ref=?",
            [&claims[0]], |row| row.get::<_, String>(0),
        )?, "independent");
        db.execute(
            "UPDATE runtime_nodes SET status='completed',result_json='{}' WHERE node_id='independent'",
            [],
        )?;
        assert!(claim_ready_tx(db, "t", &owner, "native-host", &Allow)?.is_empty());

        db.execute("UPDATE runtime_nodes SET status='completed' WHERE node_id='failed'", [])?;
        let ready = claim_obstacles_tx(db, "t", NativePolicy::default().now_seconds)?;
        assert_eq!(ready.iter().filter(|item| item["reason"] == "claimable").count(), 2);
        Ok(())
    }).unwrap();
}

#[test]
fn peer_messages_bind_both_tasks_and_reply_without_owner_steering() {
    let (_p, store, _) = setup();
    check_peer_messages(&store, "text");
}


fn check_peer_messages(store: &Store, storage_type: &str) {
    use cortex_core::channels::Identity;
    for task in ["b", "c", "outside"] {
        TaskMachine::new(&store)
            .create(task, &format!("Objective of {task}"), "owner")
            .unwrap();
    }
    store.write(|db| {
        for project in ["p", "other"] {
            db.execute("INSERT INTO workspace_projects(project_id,project_root,activated_by,activated_at)
                        VALUES (?1,?1,'owner','now')", [project])?;
        }
        for (task,project) in [("t","p"), ("b","p"), ("c","p"), ("outside","other")] {
            let workspace = format!("wt_{task}");
            let execution = format!("exec_{task}");
            db.execute("INSERT INTO workspace_tasks(task_id,project_id,execution_id,description,created_at)
                        VALUES (?,?,?,?,'now')", (&workspace, project, &execution, task))?;
            db.execute("INSERT INTO workspace_executions(execution_id,task_id,runtime_task_id,acp_session_id,owner_epoch,bound_at)
                        VALUES (?1,?2,?3,?1,1,'now')",(&execution,&workspace,task))?;
        }
        let coordinator = |task: &str| {
            Identity {
                task: task.into(), attempt:format!("attempt-{task}"), principal:format!("thread-{task}"),
                epoch:1, role:"coordinator".into(), profile:None, stage:Some("planning".into()),
                read_only:false, assignment:None, session:None,
            }
        };
        let call = |task: &str, args: serde_json::Value| {
            peer_coordination(db,&coordinator(task),&format!("channel-{task}"),&args)
        };
        let discover=call("t",json!({"action":"discover","limit":1}))?;
        assert_eq!(discover["tasks"][0]["task_id"],"wt_b");
        let page=call("t",json!({"action":"discover","cursor":discover["next_cursor"]}))?;
        assert_eq!(page["tasks"].as_array().unwrap().len(),1);
        assert_eq!(page["tasks"][0]["task_id"],"wt_c");
        db.execute("INSERT INTO workspace_task_options(task_id,options_json) VALUES (?,?)",
            ("wt_b",json!({"sprintWorktree":{"sprintId":"sprint-one"}}).to_string()))?;
        db.execute("INSERT INTO workspace_task_options(task_id,options_json) VALUES (?,?)",
            ("wt_c",json!({"sprintDeliverables":{"sprintId":"sprint-two"}}).to_string()))?;
        for (sprint, expected) in [("sprint-one","wt_b"),("sprint-two","wt_c")] {
            let scoped=call("t",json!({"action":"discover","sprint_id":sprint}))?;
            assert_eq!(scoped["tasks"].as_array().unwrap().len(),1);
            assert_eq!(scoped["tasks"][0]["task_id"],expected);
        }
        let context=call("t",json!({"action":"context","target_task_id":discover["tasks"][0]["task_id"]}))?;
        assert_eq!(context["task_id"],"b");
        assert_eq!(context["summary"]["goal"],"Objective of b");
        for id in ["wt_t", "t"] {
            assert_eq!(call("t",json!({"action":"context","target_task_id":id})).unwrap_err().code(),"peer_target_self");
        }
        assert_eq!(call("t",json!({"action":"context","target_task_id":"unknown"})).unwrap_err().code(),"peer_target_outside_project");
        let body = "Готово?\n\"Phase 1\"";
        let message=json!({"action":"send","request_key":"ask","target_task_id":"wt_b","body":body});
        let sent=call("t",message.clone())?;
        assert_eq!(sent,call("t",message.clone())?);
        let mut changed=message.clone();
        changed["body"]=json!("Another question");
        assert_eq!(call("t",changed).unwrap_err().code(),"payload_conflict");
        let inbox=call("b",json!({"action":"inbox"}))?;
        assert_eq!(inbox["messages"][0]["source_task_id"],"t");
        assert_eq!(inbox["messages"][0]["in_reply_to"],serde_json::Value::Null);
        assert_eq!(inbox["messages"][0]["body"], body);
        let recipient = coordinator("b");
        let prepared = prepare_handoff(db, &recipient, "channel-b")?;
        let prompt_messages = handoff_tx(db, &recipient, "channel-b", prepared)?;
        assert_eq!(prompt_messages[0]["body"], body);
        let reply=json!({"action":"reply","message_id":sent["message_id"],"request_key":"reply","body":"Ready."});
        assert_eq!(call("c",reply.clone()).unwrap_err().code(),"peer_message_not_found");
        let answered=call("b",reply.clone())?;
        assert_eq!(answered,call("b",reply)?);
        let response=call("t",json!({"action":"inbox"}))?;
        assert_eq!(response["messages"][0]["source_task_id"],"b");
        assert_eq!(response["messages"][0]["in_reply_to"],sent["message_id"]);
        assert_eq!(response["messages"][0]["body"],"Ready.");
        for action in ["context","send"] {
            assert_eq!(call("t",json!({"action":action,"target_task_id":"wt_outside","body":"x","request_key":"outside"})).unwrap_err().code(),"peer_target_outside_project");
        }
        assert_eq!(db.query_row("SELECT count(*) FROM peer_messages",[],|r|r.get::<_,i64>(0))?, 2);
        assert_eq!(db.query_row("SELECT count(*) FROM peer_messages WHERE typeof(body)=?", [storage_type], |r|r.get::<_,i64>(0))?, 2);
        db.execute("UPDATE task_owners SET owner_ref='different-owner' WHERE task_id='c'",[])?;
        assert_eq!(call("t",json!({"action":"context","target_task_id":"wt_c"})).unwrap_err().code(),"peer_target_outside_project");
        let same_owner=call("t",json!({"action":"discover"}))?;
        assert_eq!(same_owner["tasks"].as_array().unwrap().len(),1);
        Ok(())
    }).unwrap();
}

#[test]
fn peer_delivery_is_attempt_bound_and_reclaims_after_session_restart() {
    let (_p, store, _) = setup();
    TaskMachine::new(&store)
        .create("source", "source", "owner")
        .unwrap();
    let coordinator = |session: &str| cortex_core::channels::Identity {
        task: "t".into(),
        attempt: "attempt-t".into(),
        principal: "thread-t".into(),
        epoch: 1,
        role: "coordinator".into(),
        profile: Some("orchestrator".into()),
        stage: Some("planning".into()),
        read_only: false,
        assignment: None,
        session: Some(session.into()),
    };
    store.write(|db| {
        db.execute("INSERT INTO peer_messages(message_id,request_key,source_task_id,source_attempt_id,source_channel_id,source_owner_epoch,target_task_id,kind,body,state,created_at) VALUES ('pm-restart','key','source','attempt-source','channel-source',1,'t','inform','hello','pending','now')", [])?;
        Ok(())
    }).unwrap();
    let first_session = coordinator("session-1");
    let prepared = store
        .read(|db| prepare_handoff(db, &first_session, "channel-t"))
        .unwrap();
    let raced = store
        .read(|db| prepare_handoff(db, &first_session, "channel-t"))
        .unwrap();
    let first = store
        .write(|db| handoff_tx(db, &first_session, "channel-t", prepared))
        .unwrap();
    assert_eq!(first.len(), 1);
    // A competing snapshot cannot claim a message the same session already handed.
    let stale = store
        .write(|db| handoff_tx(db, &first_session, "channel-t", raced))
        .unwrap_err();
    assert_eq!(stale.code(), "peer_handoff_changed");
    let refreshed = store
        .read(|db| prepare_handoff(db, &first_session, "channel-t"))
        .unwrap();
    assert!(store
        .write(|db| handoff_tx(db, &first_session, "channel-t", refreshed))
        .unwrap()
        .is_empty());
    let restarted = coordinator("session-2");
    let prepared = store
        .read(|db| prepare_handoff(db, &restarted, "channel-t"))
        .unwrap();
    store.write(|db| {
        // A socket/process failure before transmission leaves the message pending;
        // a restarted session can safely reclaim it.
        assert_eq!(db.query_row("SELECT state FROM peer_messages WHERE message_id='pm-restart'", [], |r| r.get::<_, String>(0))?, "pending");
        let reclaimed = handoff_tx(db, &restarted, "channel-t", prepared)?;
        assert_eq!(reclaimed.len(), 1);
        confirm_delivery_tx(db, &restarted, "channel-t", &reclaimed)?;
        assert_eq!(db.query_row("SELECT state FROM peer_messages WHERE message_id='pm-restart'", [], |r| r.get::<_, String>(0))?, "read");
        assert_eq!(db.query_row("SELECT count(*) FROM runtime_events WHERE task_id='t' AND type='PEER_MESSAGE_DELIVERED'", [], |r| r.get::<_, i64>(0))?, 1);
        Ok(())
    }).unwrap();
}

#[test]
fn peer_coordination_never_authorizes_worker_as_owner() {
    let (_p, store, _) = setup();
    store
        .write(|db| {
            let worker = cortex_core::channels::Identity {
                task: "t".into(),
                attempt: "attempt".into(),
                principal: "worker".into(),
                epoch: 1,
                role: "worker".into(),
                profile: Some("worker-backend-dev".into()),
                stage: Some("execution".into()),
                read_only: false,
                assignment: Some("assignment".into()),
                session: Some("session".into()),
            };
            let error = cortex_core::scheduler::policy::peer_coordination(
                db,
                &worker,
                "channel",
                &json!({"action":"send","request_key":"k","target_task_id":"t","body":"owner"}),
            )
            .unwrap_err();
            assert_eq!(error.code(), "wrong_channel");
            Ok(())
        })
        .unwrap();
}
// Mirrors tests/test_runtime_task_machine.py::test_scheduler_serializes_overlapping_write_scopes.
#[test]
fn native_policy_cannot_be_bypassed_by_permissive_adapter() {
    let (_p, s, o) = setup();
    s.write(|db| {
        node(db, "t", "first", "worker-backend-dev", &["src/**"], &[])?;
        node(db, "t", "second", "worker-backend-dev", &["src/a.rs"], &[])?;
        node(db, "t", "docs", "worker-backend-dev", &["docs"], &[])
    })
    .unwrap();
    let a = claim_ready(&s, "t", &o, "c", &Allow).unwrap();
    assert_eq!(names(&s, &a), ["first", "docs"]);
}
// Mirrors tests/test_runtime_task_machine.py::test_scheduler_claims_overlapping_read_only_nodes_together
// and ::test_scheduler_does_not_serialize_read_only_and_writing_candidates.
#[test]
fn readers_neither_reserve_nor_wait_on_writer_scopes() {
    for role in ["worker-explorer", "worker-code-reviewer"] {
        let (_p, s, o) = setup();
        s.write(|db| {
            node(db, "t", "reader", role, &["."], &[])?;
            node(db, "t", "writer", "worker-backend-dev", &["."], &[])
        })
        .unwrap();
        assert_eq!(claim_ready(&s, "t", &o, "c", &Allow).unwrap().len(), 2);
    }
}
#[test]
fn declared_reader_leaves_nested_writer_scopes_available_and_plan_warns_writers() {
    let (_p, s, o) = setup();
    let plan = json!({"tasks":[
        {"id":"qa", "role":"worker-qa-engineer", "read_only":true, "dependencies":[], "scope":["."]},
        {"id":"wide", "role":"worker-backend-dev", "dependencies":[], "scope":[".cache/x/**"]},
        {"id":"nested", "role":"worker-backend-dev", "dependencies":[], "scope":[".cache/x/legal/**"]},
        {"id":"ordered", "role":"worker-backend-dev", "dependencies":["wide","nested"], "scope":[".cache/x/**"]},
    ]});
    s.write(|db| {
        node(db, "t", "qa", "worker-qa-engineer", &["."], &[])?;
        node(db, "t", "wide", "worker-backend-dev", &[".cache/x/**"], &[])?;
        node(
            db,
            "t",
            "nested",
            "worker-backend-dev",
            &[".cache/x/legal/**"],
            &[],
        )?;
        node(
            db,
            "t",
            "ordered",
            "worker-backend-dev",
            &[".cache/x/**"],
            &["wide", "nested"],
        )?;
        event_tx(db, "t", "PLAN_ACCEPTED", json!({"revision":1,"plan":plan}))?;
        assert_eq!(
            plan_scope_warnings(db, "t", &plan)?,
            vec![json!({
                "reason":"independent_write_scope_overlap", "node":"nested", "peer_node":"wide",
                "paths":[".cache/x/legal/**",".cache/x/**"]
            })]
        );
        Ok(())
    })
    .unwrap();
    let claims = claim_ready(&s, "t", &o, "c", &Allow).unwrap();
    let claimed = names(&s, &claims);
    assert_eq!(claimed.len(), 2);
    let qa = &claims[claimed.iter().position(|n| n == "qa").unwrap()];
    s.write(|db| {
        use cortex_core::channels;
        let channel =
            channels::issue_tx(db, "t", &o, channels::Principal::Worker { assignment: qa })?;
        assert!(
            channels::authenticate(db, &channel.channel_id, channel.secret(), false)?.read_only
        );
        Ok(())
    })
    .unwrap();
}

#[test]
fn ready_claims_exceed_four_without_releasing_dependencies() {
    let (_p, s, o) = setup();
    s.write(|db| {
        for i in 0..6 {
            node(
                db,
                "t",
                &format!("n{i}"),
                "worker-backend-dev",
                &[&format!("s{i}")],
                &[],
            )?;
        }
        node(db, "t", "child", "worker-backend-dev", &["child"], &["n0"])?;
        Ok(())
    })
    .unwrap();
    let refs = claim_ready(&s, "t", &o, "c", &Allow).unwrap();
    assert_eq!(names(&s, &refs), ["n0", "n1", "n2", "n3", "n4", "n5"]);
    assert!(claim_ready(&s, "t", &o, "c", &Allow).unwrap().is_empty());
}
// Mirrors tests/test_orchestration_overhead.py::test_claim_ready_orders_by_longest_remaining_chain.
#[test]
fn dense_dependency_graph_is_memoized_and_stable() {
    let mut nodes = Vec::new();
    for i in 0..64 {
        nodes.push(Node {
            id: format!("n{i}"),
            stage: "execution".into(),
            status: "pending".into(),
            dependencies: (0..i).map(|n| format!("n{n}")).collect(),
        });
    }
    assert_eq!(dependency_ready(&nodes, "execution").unwrap(), ["n0"]);
    nodes[0].dependencies.push("n63".into());
    assert!(dependency_ready(&nodes, "execution").is_err());
}

#[test]
fn measured_scheduler_selects_a_long_node_over_three_short_nodes() {
    for measured in [false, true] {
        let (_p, s, o) = setup();
        let measured_task = "history";
        if measured {
            TaskMachine::new(&s)
                .create(measured_task, "prior work", "owner")
                .unwrap();
        }
        s.write(|db| {
            let long_role = "worker-devops-engineer";
            let short_role = "worker-backend-dev";
            node(db, "t", "short1", short_role, &["short1"], &[])?;
            node(db, "t", "long", long_role, &["long"], &[])?;
            node(db, "t", "short2", short_role, &["short2"], &["short1"])?;
            node(db, "t", "short3", short_role, &["short3"], &["short2"])?;
            // Z precedes A in the retained plan, despite their equal weights.
            node(db, "t", "z", short_role, &["z"], &[])?;
            node(db, "t", "a", short_role, &["a"], &[])?;
            if measured {
                for (id, role, kind, finish) in [
                    ("long", long_role, "operations", "2026-01-01T00:05:00Z"),
                    ("short", short_role, "implementation_backend", "2026-01-01T00:01:00Z"),
                ] {
                    event_tx(db, measured_task, "NATIVE_ROUTE_SELECTED", json!({
                        "assignment_ref":id,"timing_work_kind":kind,"timing_complexity":"normal"
                    }))?;
                    let route = db.last_insert_rowid();
                    let start = "2026-01-01T00:00:00Z";
                    db.execute("INSERT INTO attempt_route_audit
                        (id,attempt_id,task_id,role,engine,connection_id,model,params_fingerprint,decision,decision_detail_json,recorded_at)
                        VALUES (?,?,?,?,'codex-acp','fixture','fixture','fixture','authorized',?,?)",
                        (id,id,measured_task,role,json!({"route_event":route}).to_string(),start))?;
                    for (event, at, payload) in [
                        ("NATIVE_ATTEMPT_DELIVERY", start, json!({
                            "assignment_ref":id,"attempt":id,"first":true,"route_event":route,"delivered_at":start
                        })),
                        ("WORKER_COMPLETED", finish, json!({"assignment_ref":id,"attempt_id":id})),
                    ] {
                        db.execute("INSERT INTO runtime_events(task_id,type,actor,payload_json,created_at)
                            VALUES (?,?,'runtime',?,?)", (measured_task,event,payload.to_string(),at))?;
                    }
                }
            }
            Ok(())
        }).unwrap();
        assert_eq!(
            s.read(|db| node_duration(db, "t", "long")).unwrap(),
            measured.then_some(300_000),
        );
        let order = names(&s, &claim_ready(&s, "t", &o, "c", &Allow).unwrap());
        assert_eq!(
            order,
            if measured {
                ["long", "short1", "z", "a"]
            } else {
                ["short1", "long", "z", "a"]
            }
        );
    }
}
// Mirrors tests/test_runtime_task_machine.py::test_finished_node_holds_scope_until_engine_absence_is_observed.
#[test]
fn finished_worker_holds_scope_across_restart_until_confirmed_release() {
    let (p, s, o) = setup();
    s.write(|db| {
        node(db, "t", "old", "worker-backend-dev", &["src"], &[])?;
        node(db, "t", "new", "worker-backend-dev", &["src/a"], &[])?;
        bind(db, "t", "old", "a", "xa", "c")?;
        db.execute(
            "UPDATE runtime_nodes SET status='completed' WHERE node_id='old'",
            [],
        )?;
        reserve_tx(
            db,
            &Reservation {
                task: "t",
                connection: "conn",
                assignment: Some("a"),
                attempt: "xa",
                kind: ReservationKind::Worker,
                connection_limit: 4,
            },
        )?;
        Ok(())
    })
    .unwrap();
    assert!(claim_ready(&s, "t", &o, "coord", &Allow)
        .unwrap()
        .is_empty());
    drop(s);
    let s = p.open();
    let cap = s
        .read(|db| {
            Ok(db.query_row(
                "SELECT reservation_id FROM capacity_reservations",
                [],
                |r| r.get::<_, String>(0),
            )?)
        })
        .unwrap();
    s.write(|db| {
        settle_tx(db, &cap, ProcessObservation::Unknown)?;
        Ok(())
    })
    .unwrap();
    assert!(claim_ready(&s, "t", &o, "coord", &Allow)
        .unwrap()
        .is_empty());
    s.write(|db| {
        settle_tx(db, &cap, ProcessObservation::ConfirmedExited)?;
        Ok(())
    })
    .unwrap();
    assert_eq!(
        names(&s, &claim_ready(&s, "t", &o, "coord", &Allow).unwrap()),
        ["new"]
    );
}
// Mirrors tests/test_worker_access_requests.py::test_unbound_running_node_reserves_scope_and_excludes_stale_revisions.
#[test]
fn unbound_current_writer_reserves_but_stale_unbound_node_does_not() {
    let (_p, s, o) = setup();
    s.write(|db| {
        node(db, "t", "old", "worker-backend-dev", &["src"], &[])?;
        db.execute(
            "UPDATE runtime_nodes SET status='running',revision=0 WHERE node_id='old'",
            [],
        )?;
        node(db, "t", "new", "worker-backend-dev", &["src/a"], &[])
    })
    .unwrap();
    assert_eq!(claim_ready(&s, "t", &o, "c", &Allow).unwrap().len(), 1);
}
// Mirrors tests/test_worker_access_requests.py::test_safe_extension_is_atomic_replayable_and_visible_not_a_fake_remount.
#[test]
fn access_grant_is_durable_replayable_and_not_a_remount() {
    let (_p, s, _) = setup();
    s.write(|db| {
        node(db, "t", "n", "worker-backend-dev", &["src"], &[])?;
        bind(db, "t", "n", "a", "xa", "c")
    })
    .unwrap();
    let paths = vec!["new/file.rs".into(), "new/file.rs".into()];
    let decision = s
        .write(|db| request_access_tx(db, "t", "c", "grant", &paths))
        .unwrap();
    assert_eq!(decision["status"], "granted");
    assert_eq!(decision["added_paths"], json!(["new/file.rs"]));
    assert_eq!(decision["enforcement"], "already_project_writable");
    assert_eq!(
        decision,
        s.write(|db| request_access_tx(db, "t", "c", "grant", &paths))
            .unwrap()
    );
    assert_eq!(
        s.write(|db| request_access_tx(db, "t", "c", "grant", &["changed".into()]))
            .unwrap_err()
            .code(),
        "payload_conflict"
    );
    assert!(s
        .write(|db| effective_scope_tx(db, "t", Some("a"), "[\"src\"]"))
        .unwrap()
        .contains(&"new/file.rs".into()));
}
// Mirrors tests/test_worker_access_requests.py::test_owner_denials_including_queued_policy_are_not_overridden
// and ::test_read_only_access_cannot_elevate_a_running_worker.
#[test]
fn queued_owner_denials_and_read_only_roles_cannot_be_overridden() {
    for role in ["worker-backend-dev", "worker-explorer"] {
        let (_p, s, _) = setup();
        s.write(|db| {
            node(db, "t", "n", role, &["src"], &[])?;
            bind(db, "t", "n", "a", "xa", "c")?;
            event_tx(db, "t", "USER_STEERING", json!({"deny_write":["denied"]}))?;
            Ok(())
        })
        .unwrap();
        let decision = s
            .write(|db| request_access_tx(db, "t", "c", "denied", &["denied/file".into()]))
            .unwrap();
        assert_eq!(decision["status"], "pending");
        let wait = s
            .write(|db| Ok(projection_tx(db, "t")?.pop().unwrap()))
            .unwrap();
        assert_eq!(wait["access_decision"]["status"], "denied");
        assert_eq!(
            wait["access_decision"]["reason"],
            if role == "worker-explorer" {
                "read_only_role"
            } else {
                "deny_write_policy"
            }
        );
    }
}
// Mirrors tests/test_worker_access_requests.py::test_unsafe_request_is_runtime_denial_without_node_failure.
#[test]
fn symlinks_private_paths_and_outside_paths_are_runtime_denials() {
    let (p, s, _) = setup();
    std::os::unix::fs::symlink("target", p.0.join("link")).unwrap();
    s.write(|db| {
        node(db, "t", "n", "worker-backend-dev", &["src"], &[])?;
        bind(db, "t", "n", "a", "xa", "c")
    })
    .unwrap();
    // Cortex private state and Git control paths may be reserved (owner decision
    // 2026-11-25); each write there is still decided by the runtime.
    for (i, path) in [".cortex/file", ".git/hooks"].iter().enumerate() {
        let decision = s
            .write(|db| {
                request_access_tx(db, "t", "c", &format!("protected{i}"), &[(*path).into()])
            })
            .unwrap();
        assert_eq!(decision["status"], "granted", "{path}");
    }
    for (i, path) in ["link/file", "../escape", "/tmp/outside", "a*b", "a\\b"]
        .iter()
        .enumerate()
    {
        let decision = s
            .write(|db| request_access_tx(db, "t", "c", &format!("unsafe{i}"), &[(*path).into()]))
            .unwrap();
        assert_eq!(decision["status"], "pending");
        s.write(|db| {
            let claimed = claim_tx(db, "t", "a", "es-xa")?.unwrap();
            assert_eq!(claimed["answer"]["status"], "denied");
            finish_tx(
                db,
                "t",
                claimed["wait"]["wait_id"].as_str().unwrap(),
                claimed["wait"]["delivery_id"].as_str().unwrap(),
                None,
            )?;
            Ok(())
        })
        .unwrap();
    }
}
// Mirrors tests/test_worker_access_requests.py::test_retry_deadlines_later_success_and_no_card
// and ::test_backoff_checks_once_per_deadline_without_catchup_loop.
#[test]
fn access_conflict_wait_rechecks_once_per_deadline_and_resumes_same_attempt() {
    let (_p, s, _) = setup();
    s.write(|db| {
        node(db, "t", "first", "worker-backend-dev", &["one"], &[])?;
        node(db, "t", "second", "worker-backend-dev", &["two"], &[])?;
        bind(db, "t", "first", "a", "xa", "ca")?;
        bind(db, "t", "second", "b", "xb", "cb")
    })
    .unwrap();
    let decision = s
        .write(|db| request_access_tx(db, "t", "ca", "conflict", &["two/file".into()]))
        .unwrap();
    assert_eq!(decision["status"], "pending");
    assert_eq!(count(&s, "pending_questions"), 0);
    s.write(|db| {
        let old = projection_tx(db, "t")?.pop().unwrap();
        reconcile_access_tx(db, "t", old["created_at"].as_str().unwrap())?;
        assert!(projection_tx(db, "t")?[0]["retry_at"].is_string());
        db.execute(
            "UPDATE runtime_nodes SET status='completed' WHERE assignment_ref='b'",
            [],
        )?;
        event_tx(
            db,
            "t",
            "WORKER_RELEASED",
            json!({"assignment_ref":"b","observed_session":"absent"}),
        )?;
        reconcile_access_tx(db, "t", "2099-01-01T00:00:00.000000+00:00")?;
        let w = projection_tx(db, "t")?.pop().unwrap();
        assert_eq!(w["status"], "ready");
        assert_eq!(w["access_decision"]["status"], "granted");
        let claim = claim_tx(db, "t", "a", "es-xa")?.unwrap();
        assert_eq!(claim["answer"]["status"], "granted");
        Ok(())
    })
    .unwrap();
}
#[test]
fn queued_access_released_before_inspection_still_triggers_readmission() {
    use cortex_core::lifecycle::{
        admission::{after_claim_tx, Admission, ClaimContext},
        driver_step::{DriverStep, WaitReason},
    };
    let (_p, store, owner) = setup();
    TaskMachine::new(&store)
        .create("peer", "other task", "owner")
        .unwrap();
    let decision = store
        .write(|db| {
            db.execute("UPDATE runtime_tasks SET state='EXECUTING',revision=1", [])?;
            node(db, "peer", "holder", "worker-backend-dev", &["one"], &[])?;
            node(db, "peer", "request", "worker-backend-dev", &["two"], &[])?;
            bind(db, "peer", "holder", "a", "xa", "ca")?;
            bind(db, "peer", "request", "b", "xb", "cb")?;
            // The peer waits on one/file and queues for three/file in the same request.
            let paths = ["one/file".into(), "three/file".into()];
            let pending = request_access_tx(db, "peer", "cb", "both", &paths)?;
            assert_eq!(pending["reason"], "active_writer_conflict");
            node(db, "t", "next", "worker-backend-dev", &["three"], &[])?;
            let context = ClaimContext {
                state: cortex_core::TaskState::Executing,
                revision: 1,
                claim_started: NativePolicy::default().now_seconds,
                active: false,
                preserved_wait: false,
                checkout_wait: false,
                checkout_decision: false,
            };
            assert!(claim_ready_tx(db, "t", &owner, "native-host", &Allow)?.is_empty());
            assert!(write_conflict_tx(db, "t")?.is_none());
            after_claim_tx(db, "t", context, Vec::new())
        })
        .unwrap();
    // The request is gone by the time the pump looks up the holder. A bare
    // ObserveHolding would now report a dead end instead of rechecking.
    store
        .write(|db| {
            cancel_tx(
                db,
                "peer",
                Some("b"),
                "worker_stopped_by_owner",
                "cancelled",
            )?;
            assert_eq!(claim_obstacles_tx(db, "t", 0.0)?[0]["reason"], "claimable");
            Ok(())
        })
        .unwrap();
    assert!(matches!(
        decision,
        Admission::Step(DriverStep::Wait {
            reason: WaitReason::WriteConflict,
            revision: Some(1),
            ..
        })
    ));
    let claims = store
        .write(|db| claim_ready_tx(db, "t", &owner, "native-host", &Allow))
        .unwrap();
    assert_eq!(names(&store, &claims), ["next"]);
}

#[test]
fn shared_file_waiters_are_visible_to_the_exact_same_owner_holder() {
    let (_p, store, _) = setup();
    TaskMachine::new(&store)
        .create("u", "other task", "owner")
        .unwrap();
    TaskMachine::new(&store)
        .create("v", "private task", "other-owner")
        .unwrap();
    store
        .write(|db| {
            db.execute("UPDATE runtime_tasks SET state='EXECUTING',revision=1", [])?;
            node(db, "t", "hold", "worker-backend-dev", &["scripts"], &[])?;
            node(db, "u", "wait", "worker-backend-dev", &["src"], &[])?;
            node(db, "v", "private", "worker-backend-dev", &["private"], &[])?;
            bind(db, "t", "hold", "a", "xa", "ca")?;
            bind(db, "u", "wait", "b", "xb", "cb")?;
            bind(db, "v", "private", "d", "xd", "cd")?;
            let path = "scripts/check.sh";
            let paths = [path.into(), "unrelated/new.rs".into()];
            let pending = request_access_tx(db, "u", "cb", "shared", &paths)?;
            assert_eq!(pending["status"], "pending");
            assert_eq!(
                pending["shared_file_holders"],
                json!([{
                    "paths":[path],"holder_task":"t","holder_assignment":"a",
                    "holder_node":"hold","holder_role":"worker-backend-dev"
                }])
            );
            let unrelated = request_access_tx(db, "v", "cd", "private", &[path.into()])?;
            assert_eq!(unrelated["status"], "pending");
            assert!(unrelated.get("shared_file_holders").is_none());
            let notices =
                |path| cortex_core::scheduler::policy::shared_file_waiters(db, "t", "a", path);
            assert_eq!(
                notices(path)?,
                vec![json!({"task_id":"u","assignment_ref":"b","path":path})]
            );
            assert!(notices("scripts/other.sh")?.is_empty());
            assert!(
                cortex_core::scheduler::policy::shared_file_waiters(db, "t", "other", path)?
                    .is_empty()
            );
            db.execute(
                "UPDATE trusted_channels SET revoked_at='now' WHERE channel_id='cb'",
                [],
            )?;
            assert!(notices(path)?.is_empty());
            Ok(())
        })
        .unwrap();
}

#[test]
fn shared_file_clarification_is_exact_idempotent_and_private() {
    use cortex_core::{channels::Identity, scheduler::policy::shared_file_coordination};
    let (_p, store, _) = setup();
    TaskMachine::new(&store)
        .create("u", "waiting", "owner")
        .unwrap();
    TaskMachine::new(&store)
        .create("v", "different owner", "private")
        .unwrap();
    let worker = |task: &str, assignment: &str, attempt: &str| Identity {
        task: task.into(),
        assignment: Some(assignment.into()),
        attempt: attempt.into(),
        principal: "thread".into(),
        role: "worker".into(),
        epoch: 1,
        read_only: false,
        profile: Some("worker-backend-dev".into()),
        stage: Some("execution".into()),
        session: Some(format!("es-{attempt}")),
    };
    let (holder, asker, stranger) = (
        worker("t", "a", "xa"),
        worker("u", "b", "xb"),
        worker("v", "c", "xc"),
    );
    store.write(|db| {
        db.execute("UPDATE runtime_tasks SET state='EXECUTING',revision=1", [])?;
        node(db, "t", "hold", "worker-backend-dev", &["scripts"], &[])?;
        node(db, "u", "wait", "worker-backend-dev", &["src"], &[])?;
        node(db, "v", "other", "worker-backend-dev", &["other"], &[])?;
        bind(db, "t", "hold", "a", "xa", "ca")?;
        bind(db, "u", "wait", "b", "xb", "cb")?;
        bind(db, "v", "other", "c", "xc", "cc")?;
        let path = "scripts/check.sh";
        assert_eq!(request_access_tx(db, "u", "cb", "shared", &[path.into()])?["status"], "pending");
        let ask = json!({"action":"ask","request_key":"ask","path":path,
            "peer_task_id":"t","peer_assignment_ref":"a","question":"interface_change"});
        let first = shared_file_coordination(db, &asker, "cb", &ask)?;
        assert_eq!(first, shared_file_coordination(db, &asker, "cb", &ask)?);
        assert!(first["response"].is_null());
        let id = first["exchange_id"].clone();
        let inbox = json!({"action":"inbox"});
        let incoming = shared_file_coordination(db, &holder, "ca", &inbox)?;
        assert_eq!(incoming["exchanges"][0]["exchange_id"], id);
        assert_eq!(incoming["exchanges"][0]["peer_assignment_ref"], "b");
        assert!(incoming["exchanges"][0].get("channel_id").is_none());
        assert_eq!(shared_file_coordination(db, &stranger, "cc", &inbox)?["exchanges"], json!([]));
        let respond = json!({"action":"respond","request_key":"answer","exchange_id":id,"response":"changing"});
        assert_eq!(shared_file_coordination(db, &stranger, "cc", &respond).unwrap_err().code(), "shared_file_exchange_not_found");
        assert_eq!(shared_file_coordination(db, &holder, "ca", &respond)?["response"], "changing");
        assert_eq!(shared_file_coordination(db, &asker, "cb", &inbox)?["exchanges"][0]["response"], "changing");
        assert_eq!(projection_tx(db, "u")?[0]["status"], "open");
        assert_eq!(db.query_row("SELECT count(*) FROM runtime_events WHERE type='ACCESS_GRANTED'", [], |r| r.get::<_, u32>(0))?, 0);
        db.execute("UPDATE trusted_channels SET revoked_at='now' WHERE channel_id='ca'", [])?;
        assert_eq!(shared_file_coordination(db, &holder, "ca", &inbox).unwrap_err().code(), "channel_authority_refused");
        Ok(())
    }).unwrap();
}

#[test]
fn shared_file_edit_proposals_bind_attempts_and_survive_a_holder_exit() {
    use cortex_core::channels::Identity;
    let (_p, store, _) = setup();
    let worker = |assignment: &str, attempt: &str| Identity {
        task: "t".into(),
        assignment: Some(assignment.into()),
        attempt: attempt.into(),
        principal: "thread".into(),
        role: "worker".into(),
        epoch: 1,
        read_only: false,
        profile: Some("worker-backend-dev".into()),
        stage: Some("execution".into()),
        session: Some(format!("es-{attempt}")),
    };
    let holder = worker("a", "xa");
    let sender = worker("b", "xb");
    store.write(|db| {
        node(db, "t", "hold", "worker-backend-dev", &["scripts/check.sh"], &[])?;
        node(db, "t", "propose", "worker-backend-dev", &["scripts/check.sh", "independent.txt"], &[])?;
        node(db, "t", "other", "worker-backend-dev", &["other"], &[])?;
        bind(db, "t", "hold", "a", "xa", "ca")?;
        bind(db, "t", "propose", "b", "xb", "cb")?;
        bind(db, "t", "other", "c", "xc", "cc")?;
        event_tx(db, "t", "SHARED_FILE_PROPOSAL_SCOPE", json!({
            "revision":1,"node":"propose","assignment_ref":"b",
            "files":[{"path":"scripts/check.sh","holder_assignment":"a"}]
        }))?;
        let propose = json!({"action":"propose_edit","request_key":"propose","path":"scripts/check.sh","edit":"Add the new check."});
        let first = shared_file_coordination(db, &sender, "cb", &propose)?;
        assert_eq!(first, shared_file_coordination(db, &sender, "cb", &propose)?);
        assert_eq!(first["status"], "proposed");
        let mut changed = propose.clone();
        changed["edit"] = json!("Another edit.");
        assert_eq!(shared_file_coordination(db, &sender, "cb", &changed).unwrap_err().code(), "payload_conflict");
        let mut oversize = propose.clone();
        oversize["request_key"] = json!("too-large");
        oversize["edit"] = json!("é".repeat(2001));
        assert_eq!(shared_file_coordination(db, &sender, "cb", &oversize).unwrap_err().code(), "invalid_shared_file_coordination");
        let id = first["proposal_id"].as_str().unwrap();
        let list = json!({"action":"proposals"});
        assert_eq!(incoming_proposals(db, "t", "a", "ca", "scripts/check.sh")?, vec![id.to_owned()]);
        assert!(incoming_proposals(db, "t", "a", "ca", "scripts/other.sh")?.is_empty());
        assert_eq!(shared_file_coordination(db, &holder, "ca", &list)?["proposals"][0]["edit"], "Add the new check.");
        let stranger = worker("c", "xc");
        assert_eq!(shared_file_coordination(db, &stranger, "cc", &list)?["proposals"], json!([]));
        let take = json!({"action":"take_responsibility","request_key":"accept","proposal_id":id});
        assert_eq!(shared_file_coordination(db, &stranger, "cc", &take).unwrap_err().code(), "shared_file_proposal_not_found");
        let accepted = shared_file_coordination(db, &holder, "ca", &take)?;
        assert_eq!(accepted["status"], "responsibility_taken");
        assert_eq!(accepted, shared_file_coordination(db, &holder, "ca", &take)?);
        assert!(incoming_proposals(db, "t", "a", "ca", "scripts/check.sh")?.is_empty());
        assert!(!shared_file_handoff_pending(db, "t")?);
        assert_eq!(db.query_row("SELECT count(*) FROM runtime_events WHERE task_id='t' AND type='ACCESS_GRANTED'", [], |r| r.get::<_, u32>(0))?, 0);

        let pending = shared_file_coordination(db, &sender, "cb", &json!({
            "action":"propose_edit","request_key":"before-exit","path":"scripts/check.sh","edit":"A change that arrives just before exit."
        }))?;
        db.execute("UPDATE trusted_channels SET revoked_at='now' WHERE channel_id='ca'", [])?;
        let handoff = shared_file_coordination(db, &sender, "cb", &json!({
            "action":"propose_edit","request_key":"after-exit","path":"scripts/check.sh","edit":"A change that arrives after exit."
        }))?;
        assert_eq!(handoff["status"], "coordinator_pending");
        assert!(shared_file_handoff_pending(db, "t")?);
        assert_eq!(shared_file_coordination(db, &sender, "cb", &list)?["proposals"][1]["status"], "coordinator_pending");
        bind(db, "t", "hold", "a2", "xa2", "ca2")?;
        assert_eq!(shared_file_coordination(db, &worker("a2", "xa2"), "ca2", &list)?["proposals"], json!([]));
        assert_eq!(shared_file_coordination(db, &worker("a2", "xa2"), "ca2", &take).unwrap_err().code(), "shared_file_proposal_not_found");

        db.execute("INSERT INTO trusted_channels(channel_id,secret_hash,task_id,principal_thread_id,role,attempt_id,owner_epoch,issued_at)
            VALUES ('coord','fixture','t','thread','coordinator','xo',1,'now')", [])?;
        db.execute("INSERT INTO delegation_provisioning(idempotency_key,task_id,attempt_id,role_id,step,status,channel_id,engine_session_ref,owner_epoch,created_at,updated_at)
            VALUES ('coord','t','xo','orchestrator','ready','ready','coord','es-xo',1,'now','now')", [])?;
        let coordinator = Identity { role: "coordinator".into(), assignment: None, stage: None, ..worker("coord", "xo") };
        let received = shared_file_coordination(db, &coordinator, "coord", &list)?;
        assert_eq!(received["proposals"].as_array().unwrap().len(), 2);
        assert_eq!(received["proposals"][0]["proposal_id"], handoff["proposal_id"]);
        assert_eq!(received["proposals"][1]["proposal_id"], pending["proposal_id"]);
        assert_eq!(received["proposals"][0]["holder_attempt_id"], "xa");
        assert_eq!(received["proposals"][1]["holder_attempt_id"], "xa");
        Ok(())
    }).unwrap();
}

// Mirrors tests/test_worker_access_requests.py::test_exhaustion_is_bounded_persisted_runtime_denial.
#[test]
fn conflict_stays_queued_past_the_old_retry_limit_and_survives_restart() {
    let (p, s, _) = setup();
    s.write(|db| {
        node(db, "t", "first", "worker-backend-dev", &["one"], &[])?;
        node(db, "t", "second", "worker-backend-dev", &["two"], &[])?;
        bind(db, "t", "first", "a", "xa", "ca")?;
        bind(db, "t", "second", "b", "xb", "cb")?;
        request_access_tx(db, "t", "ca", "conflict", &["two/file".into()])?;
        Ok(())
    })
    .unwrap();
    drop(s);
    let s = p.open();
    let original = s
        .read(|db| Ok(projection_tx(db, "t")?.pop().unwrap()))
        .unwrap();
    for _ in 0..8 {
        s.write(|db| {
            let w = projection_tx(db, "t")?.pop().unwrap();
            assert_eq!(w["status"], "open");
            reconcile_access_tx(db, "t", w["retry_at"].as_str().unwrap())?;
            assert_eq!(projection_tx(db, "t")?.pop().unwrap(), original);
            Ok(())
        })
        .unwrap();
    }
    let w = s
        .write(|db| Ok(projection_tx(db, "t")?.pop().unwrap()))
        .unwrap();
    assert_eq!(w["status"], "open");
    assert_eq!(w["event_id"], original["event_id"]);
    assert_eq!(count(&s, "pending_questions"), 0);
    // Once the holder frees the path the same wait is granted, never refused.
    s.write(|db| {
        db.execute(
            "UPDATE runtime_nodes SET status='completed' WHERE assignment_ref='b'",
            [],
        )?;
        event_tx(
            db,
            "t",
            "WORKER_RELEASED",
            json!({"assignment_ref":"b","observed_session":"absent"}),
        )?;
        reconcile_access_tx(db, "t", "2099-01-01T00:00:00.000000+00:00")?;
        let w = projection_tx(db, "t")?.pop().unwrap();
        assert_eq!(w["status"], "ready");
        assert_eq!(w["access_decision"]["status"], "granted");
        Ok(())
    })
    .unwrap();
}
// Mirrors tests/test_worker_access_requests.py::test_pending_fifo_blocks_new_scheduler_overtakers.
#[test]
fn access_fifo_reservation_blocks_a_later_scheduler_writer() {
    let (_p, s, o) = setup();
    s.write(|db| {
        node(db, "t", "first", "worker-backend-dev", &["one"], &[])?;
        node(db, "t", "holder", "worker-backend-dev", &["two"], &[])?;
        bind(db, "t", "first", "a", "xa", "ca")?;
        bind(db, "t", "holder", "b", "xb", "cb")?;
        request_access_tx(db, "t", "ca", "conflict", &["two/file".into()])?;
        db.execute(
            "UPDATE runtime_nodes SET status='completed' WHERE assignment_ref='b'",
            [],
        )?;
        event_tx(db, "t", "WORKER_RELEASED", json!({"assignment_ref":"b"}))?;
        node(
            db,
            "t",
            "overtaker",
            "worker-backend-dev",
            &["two/file"],
            &[],
        )
    })
    .unwrap();
    assert!(claim_ready(&s, "t", &o, "coord", &Allow)
        .unwrap()
        .is_empty());
}
// Mirrors tests/test_engine_retry_window.py::test_delays_double_from_five_seconds_and_never_exceed_a_minute,
// ::test_work_stops_only_once_failures_kept_repeating_for_ten_minutes,
// ::test_a_failure_long_after_the_previous_one_starts_a_new_streak.
#[test]
fn infrastructure_window_has_capped_delays_and_resets_after_a_long_gap() {
    let mut times = Vec::new();
    let mut delays = Vec::new();
    for t in (0..400).step_by(50) {
        times.push(t as f64);
        delays.push(
            windowed_retry(&times, t as f64, RetryWindow::default())
                .unwrap()
                .delay,
        );
    }
    assert_eq!(delays, [5.0, 10.0, 20.0, 40.0, 60.0, 60.0, 60.0, 60.0]);
    let times = (0..=600).step_by(50).map(|t| t as f64).collect::<Vec<_>>();
    assert!(
        !windowed_retry(&times, 600.0, RetryWindow::default())
            .unwrap()
            .may_retry
    );
    assert_eq!(
        windowed_retry(&[0.0, 601.0], 601.0, RetryWindow::default())
            .unwrap()
            .retry_number,
        1
    );
}
#[test]
fn an_unprovisioned_lost_claim_stays_retired_after_reopen() {
    let (p, s, o) = setup();
    s.write(|db| node(db, "t", "n", "worker-backend-dev", &["src"], &[]))
        .unwrap();
    let a = claim_ready(&s, "t", &o, "coord", &Allow)
        .unwrap()
        .pop()
        .unwrap();
    s.write(|db| {
        retry_lost_tx(
            db,
            "t",
            &RetryObservation {
                assignment: &a,
                attempt: None,
                process: ProcessObservation::Unknown,
                now: 1.0,
                window: RetryWindow::default(),
            },
        )
    })
    .unwrap();
    drop(s);
    let s = p.open();
    assert!(claim_ready(&s, "t", &o, "coord", &Allow)
        .unwrap()
        .is_empty());
    assert!(s
        .read(|db| Ok(db.query_row(
            "SELECT status='failed' AND assignment_ref=? FROM runtime_nodes WHERE node_id='n'",
            [&a],
            |row| row.get::<_, bool>(0),
        )?))
        .unwrap());
}
#[test]
fn retirement_requires_confirmed_exit_and_preserves_a_published_result() {
    let (_p, s, _) = setup();
    s.write(|db| {
        node(db, "t", "n", "worker-backend-dev", &["src"], &[])?;
        bind(db, "t", "n", "a", "xa", "c")
    })
    .unwrap();
    for process in [ProcessObservation::Alive, ProcessObservation::Unknown] {
        assert_eq!(
            s.write(|db| retry_lost_tx(
                db,
                "t",
                &RetryObservation {
                    assignment: "a",
                    attempt: Some("xa"),
                    process,
                    now: 1.0,
                    window: RetryWindow::default()
                }
            ))
            .unwrap_err()
            .code(),
            "lost_worker_termination_unconfirmed"
        );
    }
    let retry = |s: &Store| {
        s.write(|db| {
            retry_lost_tx(
                db,
                "t",
                &RetryObservation {
                    assignment: "a",
                    attempt: Some("xa"),
                    process: ProcessObservation::ConfirmedExited,
                    now: 1.0,
                    window: RetryWindow::default(),
                },
            )
        })
    };
    s.write(|db| {
        db.execute("INSERT INTO task_events(task_id,event_type,assignment_ref,dedup_key,payload_json,origin,created_at)
            VALUES ('t','worker_result','xa','r','{}','runtime','now')",[])?;
        Ok(())
    }).unwrap();
    assert_eq!(retry(&s).unwrap_err().code(), "lost_worker_result_changed");
}
/// Settlement without an observed outcome still requires reconciliation.
#[test]
fn settled_command_receipts_require_a_known_end_to_authorize_reuse() {
    let known = [
        json!({"complete":false,"settled":true,"exit_code":null,"signal":9,"failure":"owner_stopped"}),
        json!({"complete":false,"settled":true,"exit_code":null,"signal":9,"failure":"output_incomplete"}),
        json!({"complete":false,"settled":true,"exit_code":1,"failure":null}),
        json!({"complete":false,"settled":true,"exit_code":null,"failure":"timeout"}),
        json!({"complete":false,"settled":true,"exit_code":null,"failure":"command_not_started",
            "launched":false,"outcome":"not_started","settlement_evidence":"no_supervisor_bound"}),
        json!({"complete":false,"settled":true,"exit_code":2,"failure":"outcome_not_recorded",
            "outcome":"unknown","settlement_evidence":"supervisor_finished"}),
        json!({"complete":false,"settled":true,"exit_code":null,"failure":"outcome_not_recorded",
            "outcome":"unknown","settlement_evidence":"supervisor_gone_pid_namespace"}),
    ];
    let unknown = [
        json!({"complete":false}),
        json!({"complete":false,"settled":false}),
        json!({"complete":false,"settled":true,"exit_code":null,"failure":"outcome_not_recorded",
            "outcome":"unknown","settlement_evidence":"supervisor_and_process_group_gone"}),
        json!({"complete":false,"settled":true,"exit_code":null,"failure":"outcome_not_recorded",
            "outcome":"unknown","settlement_evidence":"previous_boot"}),
        json!({"complete":false,"settled":true,"failure":"command_outcome_unknown"}),
        json!({"complete":false,"settled":true,"outcome_unknown":true,"settled_by":"owner_retry"}),
        json!({"complete":false,"settled":true,"outcome":"not_started"}),
    ];
    for (receipt, known) in known
        .iter()
        .map(|r| (r, true))
        .chain(unknown.iter().map(|r| (r, false)))
    {
        assert_eq!(action_outcome_known(receipt), known, "{receipt}");
    }
}
// Mirrors tests/test_runtime_task_machine.py::test_scope_overlap_never_treats_a_wildcard_prefix_as_a_directory.
#[test]
fn conservative_wildcards_do_not_justify_parallel_writers() {
    for (a, b, expected) in [
        ("database*", "database_backup", true),
        ("src/a?.py", "src/ab.py", true),
        ("src/a", "src/ab", false),
        ("src/**", "tests/**", false),
        ("**/*.py", "secret/file.py", true),
    ] {
        assert_eq!(overlaps(a, b), expected);
        assert_eq!(overlaps(b, a), expected);
    }
}
#[test]
fn a_directory_above_a_shared_file_does_not_name_it() {
    use cortex_core::scheduler::policy::names_shared_file;
    assert!(names_shared_file("src/a.rs", "src/a.rs"));
    assert!(names_shared_file("src/a.rs/inner", "src/a.rs"));
    assert!(!names_shared_file("src", "src/a.rs"));
    assert!(!names_shared_file(".", "src/a.rs"));
    assert!(!names_shared_file("src/b.rs", "src/a.rs"));
}
/// A worker left running by a killed service kept its node holding its files for the
/// whole project, after its task was cancelled or deleted, so a later task touching
/// those files never got a worker. A finished or deleted task holds nothing, nor does
/// an attempt whose rows are settled (also when an earlier build left no reservation
/// row); an unfinished task's possibly live worker still queues the other writer.
#[test]
fn finished_deleted_or_settled_work_holds_no_files_for_other_tasks() {
    let (_p, s, o) = setup();
    TaskMachine::new(&s)
        .create("u", "crashed", "owner")
        .unwrap();
    s.write(|db| {
        db.execute("UPDATE runtime_tasks SET state='EXECUTING',revision=1 WHERE task_id='u'", [])?;
        node(db, "u", "formatAll", "worker-backend-dev", &["src/format.js", "test/counter.test.js"], &[])?;
        bind(db, "u", "formatAll", "ua", "ux", "uc")?;
        db.execute("UPDATE delegation_provisioning SET status='ambiguous' WHERE attempt_id='ux'", [])?;
        db.execute("INSERT INTO capacity_reservations VALUES ('ur','conn','u','ua','ux','worker','ambiguous','0','0','termination_unconfirmed')", [])?;
        node(db, "t", "reset", "worker-backend-dev", &["test/counter.test.js"], &[])?;
        Ok(())
    })
    .unwrap();
    let conflict = |s: &Store| s.write(|db| write_conflict_tx(db, "t")).unwrap();
    // The possibly live worker of the unfinished task queues the other task's writer.
    let held = conflict(&s).expect("held by the unfinished task");
    assert_eq!(held["holder_task"], "u");
    assert_eq!(held["holder_assignment"], "ua");
    assert_eq!(held["holder_node"], "formatAll");
    assert_eq!(held["node"], "reset");
    assert!(
        held["paths"][0]
            .as_str()
            .unwrap()
            .ends_with("/test/counter.test.js"),
        "{held}"
    );
    assert!(claim_ready(&s, "t", &o, "coord", &Allow)
        .unwrap()
        .is_empty());
    // A task being deleted holds nothing.
    s.write(|db| {
        db.execute("INSERT INTO pending_deletions VALUES ('u')", [])?;
        Ok(())
    })
    .unwrap();
    assert!(conflict(&s).is_none());
    s.write(|db| {
        db.execute("DELETE FROM pending_deletions", [])?;
        Ok(())
    })
    .unwrap();
    assert!(conflict(&s).is_some());
    // A settled attempt holds nothing, with or without its (older builds') reservation row.
    s.write(|db| {
        db.execute("UPDATE delegation_provisioning SET status='terminated' WHERE attempt_id='ux'", [])?;
        db.execute("UPDATE capacity_reservations SET state='released',release_observation='process_exited'", [])?;
        Ok(())
    })
    .unwrap();
    assert!(conflict(&s).is_none());
    s.write(|db| {
        db.execute("DELETE FROM capacity_reservations", [])?;
        Ok(())
    })
    .unwrap();
    assert!(conflict(&s).is_none());
    s.write(|db| {
        db.execute("UPDATE delegation_provisioning SET status='ambiguous' WHERE attempt_id='ux'", [])?;
        db.execute("INSERT INTO capacity_reservations VALUES ('ur','conn','u','ua','ux','worker','ambiguous','0','0','termination_unconfirmed')", [])?;
        Ok(())
    })
    .unwrap();
    assert!(conflict(&s).is_some());
    // A cancelled task holds nothing, even with its old rows still unsettled.
    s.write(|db| {
        db.execute(
            "UPDATE runtime_tasks SET state='CANCELLED' WHERE task_id='u'",
            [],
        )?;
        Ok(())
    })
    .unwrap();
    assert!(conflict(&s).is_none());
    assert_eq!(
        names(&s, &claim_ready(&s, "t", &o, "coord", &Allow).unwrap()),
        ["reset"]
    );
}

#[test]
fn completed_work_without_attributed_changes_does_not_hold_or_wait_in_review() {
    let (_p, s, o) = setup();
    let writer = TaskMachine::new(&s)
        .create("u", "other work", "owner")
        .unwrap();
    s.write(|db| {
        db.execute("UPDATE runtime_tasks SET state='EXECUTING',revision=1", [])?;
        node(db, "t", "done", "worker-backend-dev", &["one"], &[])?;
        db.execute(
            "UPDATE runtime_nodes SET status='completed' WHERE task_id='t'",
            [],
        )?;
        event_tx(
            db,
            "t",
            "NATIVE_WRITER_TURN_STARTED",
            json!({"turn":"observed-turn"}),
        )?;
        event_tx(
            db,
            "t",
            "NATIVE_WRITER_TURN_CHANGES",
            json!({
                "turn":"observed-turn","changed_paths_complete":true,"changed_paths":[]
            }),
        )?;
        node(db, "u", "active", "worker-backend-dev", &["one"], &[])
    })
    .unwrap();
    assert_eq!(
        names(&s, &claim_ready(&s, "u", &writer, "c", &Allow).unwrap()),
        ["active"]
    );
    s.write(|db| {
        assert!(write_conflict_tx(db, "t")?.is_none());
        event_tx(
            db,
            "t",
            "NATIVE_WRITER_TURN_STARTED",
            json!({"turn":"unsettled-turn"}),
        )?;
        assert_eq!(write_conflict_tx(db, "t")?.unwrap()["holder_task"], "u");
        event_tx(
            db,
            "t",
            "NATIVE_WRITER_TURN_CHANGES",
            json!({
                "turn":"unsettled-turn","changed_paths_complete":true,"changed_paths":[]
            }),
        )?;
        node(db, "t", "_review_1", "worker-code-reviewer", &["**"], &[])?;
        db.execute(
            "UPDATE runtime_nodes SET stage='review' WHERE task_id='t' AND node_id='_review_1'",
            [],
        )?;
        db.execute(
            "UPDATE runtime_tasks SET state='REVIEWING' WHERE task_id='t'",
            [],
        )?;
        assert!(review_writer_tx(db, "t")?.is_none());
        let obstacles = claim_obstacles_tx(db, "t", NativePolicy::default().now_seconds)?;
        assert_eq!(obstacles[0]["reason"], "claimable");
        Ok(())
    })
    .unwrap();
    let claimed = claim_ready(&s, "t", &o, "c", &Allow).unwrap();
    assert_eq!(names(&s, &claimed), ["_review_1"]);
    s.write(|db| {
        // A retained legacy binding explicitly covers the entire checkout.
        event_tx(
            db,
            "t",
            "REVIEW_STARTED",
            json!({"assignment_ref":claimed[0]}),
        )?;
        assert_eq!(review_writer_tx(db, "t")?.unwrap()["holder_task"], "u");
        Ok(())
    })
    .unwrap();
}

#[test]
fn shared_checkout_review_waits_for_active_writers_and_queues_new_writers() {
    let (p, s, _) = setup();
    TaskMachine::new(&s)
        .create("u", "other work", "owner")
        .unwrap();
    s.write(|db| {
        db.execute("UPDATE runtime_tasks SET state='EXECUTING',revision=1", [])?;
        // The finished node declared the whole project: with incomplete
        // attribution the review holds the checkout root.
        node(db, "t", "done", "worker-backend-dev", &["."], &[])?;
        db.execute(
            "UPDATE runtime_nodes SET status='completed' WHERE task_id='t'",
            [],
        )?;
        event_tx(db, "t", "NATIVE_PROJECT_WRITTEN", json!({"path":"one"}))?;
        event_tx(
            db,
            "t",
            "NATIVE_WRITER_TURN_STARTED",
            json!({"turn":"unknown-scope"}),
        )?;
        node(db, "u", "active", "worker-backend-dev", &["two"], &[])?;
        bind(db, "u", "active", "a", "x", "c")?;
        assert_eq!(write_conflict_tx(db, "t")?.unwrap()["holder_task"], "u");
        let policy = NativePolicy::default();
        node(db, "t", "_review_1", "worker-code-reviewer", &["**"], &[])?;
        db.execute(
            "UPDATE runtime_nodes SET stage='review' WHERE task_id='t' AND node_id='_review_1'",
            [],
        )?;
        db.execute(
            "UPDATE runtime_tasks SET state='REVIEWING' WHERE task_id='t'",
            [],
        )?;
        assert!(!policy.may_claim(db, "t", "_review_1")?);
        let obstacles = claim_obstacles_tx(db, "t", policy.now_seconds)?;
        assert_eq!(obstacles[0]["reason"], "held");
        assert_eq!(obstacles[0]["holder_task"], "u");
        db.execute(
            "UPDATE delegation_provisioning SET status='terminated' WHERE attempt_id='x'",
            [],
        )?;
        assert!(review_writer_tx(db, "t")?.is_none());
        node(db, "u", "next", "worker-backend-dev", &["three"], &[])?;
        let policy = NativePolicy::default();
        for state in ["REVIEWING", "VERIFYING"] {
            db.execute(
                "UPDATE runtime_tasks SET state=? WHERE task_id='t'",
                [state],
            )?;
            assert!(!policy.may_claim(db, "u", "next")?);
            assert_eq!(write_conflict_tx(db, "u")?.unwrap()["holder_task"], "t");
        }
        // A verified revision keeps the checkout reservation while its owner-facing
        // synthesis is reconciled. Completion releases it, while a new plan or owner
        // wait releases it as well.
        db.execute(
            "UPDATE runtime_tasks SET state='RECONCILING' WHERE task_id='t'",
            [],
        )?;
        event_tx(db, "t", "VERIFICATION_PASSED", json!({"revision": 1}))?;
        assert!(!policy.may_claim(db, "u", "next")?);
        assert_eq!(write_conflict_tx(db, "u")?.unwrap()["holder_task"], "t");
        db.execute(
            "UPDATE runtime_tasks SET state='COMPLETED' WHERE task_id='t'",
            [],
        )?;
        assert!(policy.may_claim(db, "u", "next")?);
        db.execute(
            "UPDATE runtime_tasks SET state='RECONCILING' WHERE task_id='t'",
            [],
        )?;
        db.execute(
            "UPDATE runtime_tasks SET state='WAITING_USER' WHERE task_id='t'",
            [],
        )?;
        assert!(policy.may_claim(db, "u", "next")?);
        db.execute(
            "UPDATE runtime_tasks SET state='RECONCILING' WHERE task_id='t'",
            [],
        )?;
        db.execute(
            "UPDATE runtime_tasks SET state='PLANNING' WHERE task_id='t'",
            [],
        )?;
        assert!(policy.may_claim(db, "u", "next")?);
        // A task worktree is a separate checkout even when project_root is shared.
        db.execute(
            "UPDATE runtime_tasks SET state='RECONCILING' WHERE task_id='t'",
            [],
        )?;
        db.execute(
            "INSERT INTO task_workspaces(task_id,workspace_root,recorded_at) VALUES ('u',?,'now')",
            [p.0.join("other-worktree").to_str().unwrap()],
        )?;
        assert!(policy.may_claim(db, "u", "next")?);
        Ok(())
    })
    .unwrap();
}

#[test]
fn ordinary_integration_pending_does_not_reserve_checkout_for_review() {
    let (_project, store, _) = setup();
    TaskMachine::new(&store)
        .create("u", "writer", "owner")
        .unwrap();
    store.write(|db| {
        db.execute("UPDATE runtime_tasks SET state='EXECUTING',revision=1", [])?;
        node(db, "t", "finished", "worker-backend-dev", &["."], &[])?;
        node(db, "u", "next", "worker-backend-dev", &["second"], &[])?;
        db.execute("UPDATE runtime_nodes SET status='completed' WHERE task_id='t'", [])?;
        event_tx(db, "t", "NATIVE_WRITER_TURN_CHANGES", json!({
            "turn":"uncertain", "native_mutation":true,
            "changed_paths_complete":false, "changed_paths_reason":"turn_outcome_unknown"
        }))?;
        db.execute(
            "INSERT INTO assignment_worktrees
             (task_id,revision,node_id,assignment_ref,owner_epoch,state,plan_json,witness_json)
             VALUES ('t',1,'finished','ordinary',1,'bound',?,'{}')",
            [json!({"ordinary_baseline":{}}).to_string()],
        )?;
        assert!(write_conflict_tx(db, "u")?.is_none());
        db.execute(
            "UPDATE assignment_worktrees SET state='integrated',integrated_digest='digest',integrated_event=1
             WHERE task_id='t'",
            [],
        )?;
        assert_eq!(write_conflict_tx(db, "u")?.unwrap()["holder_task"], "t");
        db.execute(
            "INSERT INTO assignment_worktrees
             (task_id,revision,node_id,assignment_ref,owner_epoch,state,plan_json,witness_json)
             VALUES ('u',1,'integrator','applying',1,'integrating',?,'{}')",
            [json!({"ordinary_baseline":{}}).to_string()],
        )?;
        assert!(write_conflict_tx(db, "u")?.is_none());
        assert_eq!(review_writer_tx(db, "t")?.unwrap()["holder_task"], "u");
        Ok(())
    })
    .unwrap();
}

#[test]
fn sealed_verification_can_run_before_the_canonical_writer_releases() {
    let (_project, store, _) = setup();
    let writer = TaskMachine::new(&store)
        .create("writer", "canonical writer", "owner")
        .unwrap();
    let live_plan = json!({"verification":[["npm","run","build"]]});
    let sealed_plan = json!({"verification":[["cortex-verify-container",
        format!("sha256:{}", "a".repeat(64)), "--", "cargo", "test", "--locked", "--offline", "-p", "project", "--lib"]]});
    store
        .write(|db| {
            db.execute(
                "UPDATE runtime_tasks SET state='EXECUTING', revision=1 WHERE task_id='writer'",
                [],
            )?;
            node(
                db,
                "writer",
                "editing",
                "worker-backend-dev",
                &["src/original.rs"],
                &[],
            )?;
            Ok(())
        })
        .unwrap();
    let claim = claim_ready(&store, "writer", &writer, "c", &Allow).unwrap();
    store.write(|db| {
        use cortex_core::channels::{self, Principal};
        let channel = channels::issue_tx(db, "writer", &writer, Principal::Worker { assignment: &claim[0] })?;
        channels::bind_session_tx(db, &channel, "sealed-verification-peer")?;
        db.execute("UPDATE runtime_tasks SET state='VERIFYING', revision=1, plan_json=? WHERE task_id='t'",
            [live_plan.to_string()])?;
        assert_eq!(review_writer_tx(db, "t")?.unwrap()["holder_task"], "writer");
        db.execute("UPDATE runtime_tasks SET plan_json=? WHERE task_id='t'", [sealed_plan.to_string()])?;
        assert!(review_writer_tx(db, "t")?.is_none());
        db.execute("UPDATE runtime_tasks SET state='RECONCILING' WHERE task_id='t'", [])?;
        event_tx(db, "t", "VERIFICATION_PASSED", json!({"revision":1,
            "source_evidence":{"kind":"immutable_snapshot","source_digest":"a".repeat(64)}}))?;
        assert_eq!(write_conflict_tx(db, "t")?.unwrap()["holder_task"], "writer");
        let extra = request_access_tx(db, "writer", &channel.channel_id, "continue-writing", &["src/extra.rs".to_owned()])?;
        assert_ne!(extra["reason"], "review_checkout_held");
        Ok(())
    }).unwrap();
    store
        .write(|db| {
            reconcile_access_tx(db, "writer", "2099-01-01T00:00:00.000000+00:00")?;
            assert!(projection_tx(db, "writer")?
                .iter()
                .all(|wait| wait["status"] != "open"));
            event_tx(
                db,
                "writer",
                "WORKER_RELEASED",
                json!({"assignment_ref":claim[0],"observed_session":"absent"}),
            )?;
            assert!(write_conflict_tx(db, "t")?.is_none());
            let snapshot = cortex_core::lifecycle::completion::EvidenceSnapshot {
                project_digest: Some("b".repeat(64)),
                ..Default::default()
            };
            assert!(
                cortex_core::lifecycle::completion::refresh_sealed_verification_tx(
                    db, "t", &snapshot
                )?
            );
            let state: String = db.query_row(
                "SELECT state FROM runtime_tasks WHERE task_id='t'",
                [],
                |row| row.get(0),
            )?;
            assert_eq!(state, "VERIFYING");
            Ok(())
        })
        .unwrap();
}

#[test]
fn scoped_verification_allows_disjoint_writers_and_reserves_all_inputs() {
    let (_project, store, _) = setup();
    TaskMachine::new(&store)
        .create("u", "writer", "owner")
        .unwrap();
    store
        .write(|db| {
            let plan = json!({"verification":[["wc","-l","inputs/count.txt"]]});
            db.execute(
                "UPDATE runtime_tasks SET state='VERIFYING', plan_json=? WHERE task_id='t'",
                [plan.to_string()],
            )?;
            db.execute(
                "UPDATE runtime_tasks SET state='EXECUTING', revision=1 WHERE task_id='u'",
                [],
            )?;
            node(db, "t", "review", "worker-code-reviewer", &[], &[])?;
            db.execute(
                "UPDATE runtime_nodes SET status='completed', stage='review', assignment_ref='approved'
                 WHERE task_id='t' AND node_id='review'",
                [],
            )?;
            event_tx(
                db,
                "t",
                "REVIEW_PACKET",
                json!({"assignment_ref":"approved","binding":{
                    "kind":"task_files","paths":["reviewed.txt"]
                }}),
            )?;
            node(db, "u", "active", "worker-backend-dev", &["other.txt"], &[])?;
            bind(db, "u", "active", "a", "x", "c")?;
            assert!(review_writer_tx(db, "t")?.is_none());
            node(db, "u", "check_input", "worker-backend-dev", &["inputs"], &[])?;
            node(db, "u", "review_input", "worker-backend-dev", &["reviewed.txt"], &[])?;
            node(db, "u", "disjoint", "worker-backend-dev", &["elsewhere"], &[])?;
            let policy = NativePolicy::default();
            assert!(!policy.may_claim(db, "u", "check_input")?);
            assert!(!policy.may_claim(db, "u", "review_input")?);
            assert!(policy.may_claim(db, "u", "disjoint")?);

            for path in ["inputs/*", "reviewed.txt", "."] {
                db.execute(
                    "UPDATE runtime_nodes SET scope_json=? WHERE task_id='u' AND node_id='active'",
                    [json!([path]).to_string()],
                )?;
                assert_eq!(review_writer_tx(db, "t")?.unwrap()["holder_task"], "u");
            }
            db.execute(
                "UPDATE runtime_nodes SET scope_json='[\"other.txt\"]'
                 WHERE task_id='u' AND node_id='active'",
                [],
            )?;
            db.execute(
                "UPDATE runtime_tasks SET plan_json=? WHERE task_id='t'",
                [json!({"verification":[["wc","-l","inputs/count.txt"],["npm","test"]]}).to_string()],
            )?;
            assert_eq!(review_writer_tx(db, "t")?.unwrap()["holder_task"], "u");
            db.execute(
                "UPDATE runtime_tasks SET plan_json=? WHERE task_id='t'",
                [plan.to_string()],
            )?;
            db.execute(
                "INSERT INTO runtime_requests VALUES
                 ('t','older','native-verifier','native_verification_intent','digest',?)",
                [json!({"revision":1}).to_string()],
            )?;
            assert_eq!(review_writer_tx(db, "t")?.unwrap()["holder_task"], "u");
            db.execute(
                "INSERT INTO runtime_requests VALUES
                 ('t','older','native-verifier-finish','native_verification_finished','digest','{}')",
                [],
            )?;
            assert!(review_writer_tx(db, "t")?.is_none());
            db.execute(
                "INSERT INTO runtime_requests VALUES
                 ('t','sealed','native-verifier','native_verification_intent','digest',?)",
                [json!({"revision":1,"scoped_copy":true}).to_string()],
            )?;
            assert!(review_writer_tx(db, "t")?.is_none());
            event_tx(db, "t", "SCOPED_VERIFICATION_FALLBACK", json!({"revision":0}))?;
            assert!(review_writer_tx(db, "t")?.is_none());
            event_tx(db, "t", "SCOPED_VERIFICATION_FALLBACK", json!({"revision":1}))?;
            assert_eq!(review_writer_tx(db, "t")?.unwrap()["holder_task"], "u");
            db.execute(
                "UPDATE runtime_tasks SET state='RECONCILING', plan_json=? WHERE task_id='t'",
                [plan.to_string()],
            )?;
            event_tx(db, "t", "VERIFICATION_PASSED", json!({"revision":1}))?;
            assert_eq!(write_conflict_tx(db, "t")?.unwrap()["holder_task"], "u");
            Ok(())
        })
        .unwrap();
}

#[test]
fn a_queued_checkout_check_cannot_block_the_writer_it_is_waiting_for() {
    for state in ["EXECUTING", "REVIEWING", "VERIFYING"] {
        check_queued_review_against_waiting_writer(state);
    }
}

fn check_queued_review_against_waiting_writer(state: &str) {
    let (project, store, reviewer) = setup();
    let writer = TaskMachine::new(&store)
        .create("u", "running writer", "owner")
        .unwrap();
    let downstream = TaskMachine::new(&store)
        .create("v", "downstream writer", "owner")
        .unwrap();
    let added = [
        "src/quiz.rs".to_owned(),
        "src/quiz_test.rs".to_owned(),
        "tests/quiz.rs".to_owned(),
    ];
    store
        .write(|db| {
            db.execute("UPDATE runtime_tasks SET state='EXECUTING',revision=1", [])?;
            node(
                db,
                "u",
                "quiz_logic",
                "worker-backend-dev",
                &["src/quiz_logic.rs"],
                &[],
            )?;
            node(
                db,
                "v",
                "monitor",
                "worker-backend-dev",
                &[".cache/monitor/**"],
                &[],
            )?;
            // The fix declared the whole project, so an incompletely attributed
            // review has no narrower hold than the checkout root.
            node(db, "t", "fix", "worker-backend-dev", &["."], &[])?;
            db.execute(
                "UPDATE runtime_nodes SET status='completed' WHERE task_id='t'",
                [],
            )?;
            event_tx(
                db,
                "t",
                "NATIVE_PROJECT_WRITTEN",
                json!({"path":"src/quiz.rs"}),
            )?;
            Ok(())
        })
        .unwrap();
    let writer_assignment = &claim_ready(&store, "u", &writer, "c", &Allow).unwrap()[0];
    let channel = store
        .write(|db| {
            use cortex_core::channels::{self, Principal};
            let channel = channels::issue_tx(
                db,
                "u",
                &writer,
                Principal::Worker {
                    assignment: writer_assignment,
                },
            )?;
            channels::bind_session_tx(db, &channel, "quiz-session")?;
            node(db, "t", "review1", "worker-code-reviewer", &["**"], &[])?;
            db.execute(
                "UPDATE runtime_nodes SET stage='review' WHERE task_id='t' AND node_id='review1'",
                [],
            )?;
            db.execute(
                "UPDATE runtime_tasks SET state='REVIEWING' WHERE task_id='t'",
                [],
            )?;
            Ok(channel.channel_id)
        })
        .unwrap();
    let active_review = claim_ready(&store, "t", &reviewer, "c", &Allow).unwrap();
    assert_eq!(names(&store, &active_review), ["review1"]);
    let pending = store.write(|db| {
        event_tx(db, "t", "REVIEW_PACKET", json!({"assignment_ref":active_review[0],
            "binding":{"kind":"task_files","paths":["src/quiz.rs"]}}))?;
        let reply = request_access_tx(db, "u", &channel, "add-quiz", &added)?;
        assert_eq!(reply["status"], "pending");
        reconcile_access_tx(db, "u", "2099-01-01T00:00:00.000000+00:00")?;
        assert_eq!(projection_tx(db, "u")?[0]["status"], "open");
        // The first review ended. A pending follow-up has incomplete writer
        // attribution and must reserve the full checkout before it can enter.
        db.execute("UPDATE runtime_nodes SET status='completed' WHERE task_id='t' AND node_id='review1'", [])?;
        if state == "REVIEWING" {
            node(db, "t", "review2", "worker-code-reviewer", &["**"], &[])?;
            db.execute("UPDATE runtime_nodes SET stage='review' WHERE task_id='t' AND node_id='review2'", [])?;
        }
        db.execute("UPDATE runtime_tasks SET state=? WHERE task_id='t'", [state])?;
        event_tx(db, "t", "NATIVE_WRITER_TURN_CHANGES", json!({"turn":"uncertain","native_mutation":true,
            "changed_paths_complete":false,"changed_paths_reason":"turn_outcome_unknown"}))?;
        Ok(reply)
    }).unwrap();
    drop(store);
    let store = project.open();
    assert!(claim_ready(&store, "t", &reviewer, "c", &Allow)
        .unwrap()
        .is_empty());
    assert!(claim_ready(&store, "v", &downstream, "c", &Allow)
        .unwrap()
        .is_empty());
    store.write(|db| {
        assert_eq!(review_writer_tx(db, "t")?.unwrap()["holder_assignment"], *writer_assignment);
        assert_eq!(write_conflict_tx(db, "v")?.unwrap()["holder_task"], "t");
        reconcile_access_tx(db, "u", "2099-01-01T00:00:00.000000+00:00")?;
        let delivery = claim_tx(db, "u", writer_assignment, "quiz-session")?.unwrap();
        assert_eq!(delivery["wait"]["wait_id"], pending["wait_id"]);
        assert_eq!(delivery["wait"]["access_decision"]["status"], "granted");
        assert_eq!(delivery["wait"]["access_decision"]["added_paths"], json!(added));
        assert_eq!(db.query_row("SELECT count(*) FROM runtime_events WHERE task_id='u' AND type='ACCESS_GRANTED'", [], |row| row.get::<_, u32>(0))?, 1);
        assert_eq!(review_writer_tx(db, "t")?.unwrap()["holder_assignment"], *writer_assignment);
        db.execute("UPDATE runtime_nodes SET status='completed' WHERE task_id='u'", [])?;
        event_tx(db, "u", "WORKER_RELEASED", json!({"assignment_ref":writer_assignment,"observed_session":"absent"}))?;
        if state == "EXECUTING" {
            node(db, "t", "review2", "worker-code-reviewer", &["**"], &[])?;
            db.execute("UPDATE runtime_nodes SET stage='review' WHERE task_id='t' AND node_id='review2'", [])?;
            db.execute("UPDATE runtime_tasks SET state='REVIEWING' WHERE task_id='t'", [])?;
        }
        Ok(())
    }).unwrap();
    if state == "VERIFYING" {
        assert!(store
            .read(|db| review_writer_tx(db, "t"))
            .unwrap()
            .is_none());
    } else {
        assert_eq!(
            names(
                &store,
                &claim_ready(&store, "t", &reviewer, "c", &Allow).unwrap()
            ),
            ["review2"]
        );
    }
    assert!(claim_ready(&store, "v", &downstream, "c", &Allow)
        .unwrap()
        .is_empty());
    assert_eq!(count(&store, "pending_questions"), 0);
}

#[test]
fn external_read_only_observation_can_outlast_independent_review() {
    for attribution_complete in [true, false] {
        check_external_observation_during_review(attribution_complete);
    }
}

fn check_external_observation_during_review(attribution_complete: bool) {
    let (project, store, reviewer) = setup();
    let observer = TaskMachine::new(&store)
        .create("u", "observe run", "owner")
        .unwrap();
    let writer = TaskMachine::new(&store)
        .create("v", "edit reviewed input", "owner")
        .unwrap();
    store.write(|db| {
        db.execute("UPDATE runtime_tasks SET state='EXECUTING',revision=1", [])?;
        node(db, "u", "monitor", "worker-backend-dev", &["ci/status.jsonl"], &[])?;
        event_tx(db, "u", "PLAN_ACCEPTED", json!({"revision":1,"plan":{"tasks":[
            {"id":"monitor","read_only":true}
        ]}}))?;
        node(db, "v", "edit", "worker-backend-dev", &["src/import.rs"], &[])?;
        node(db, "t", "fix", "worker-backend-dev", &["src/import.rs"], &[])?;
        db.execute("UPDATE runtime_nodes SET status='completed' WHERE task_id='t'", [])?;
        event_tx(db, "t", "NATIVE_PROJECT_WRITTEN", json!({"path":"src/import.rs"}))?;
        if !attribution_complete {
            event_tx(db, "t", "NATIVE_WRITER_TURN_CHANGES", json!({
                "turn":"interrupted-turn", "native_mutation":true,
                "changed_paths_complete":false, "changed_paths_reason":"turn_outcome_unknown"
            }))?;
        }
        Ok(())
    }).unwrap();
    let claims = claim_ready(&store, "u", &observer, "c", &Allow).unwrap();
    let assignment = &claims[0];
    let original = store
        .write(|db| {
            use cortex_core::channels::{self, Principal};
            let channel = channels::issue_tx(db, "u", &observer, Principal::Worker { assignment })?;
            channels::bind_session_tx(db, &channel, "monitor-session")?;
            let identity = channels::authenticate(db, &channel.channel_id, channel.secret(), true)?;
            assert!(identity.read_only);
            request_external_job_tx(
                db,
                &identity,
                &channel.channel_id,
                "monitor-session",
                "ci/status.jsonl",
                "run-118",
                "wait-118",
                3600,
            )
        })
        .unwrap();
    assert_eq!(original["state"], "waiting");
    drop(store);
    let store = project.open();
    store
        .write(|db| {
            let retained = current_tx(db, "u", assignment)?.unwrap();
            assert_eq!(retained["wait_id"], original["wait_id"]);
            assert_eq!(
                retained["job"],
                json!({"path":"ci/status.jsonl","run_id":"run-118"})
            );
            assert_eq!(retained["status"], "open");
            assert!(review_writer_tx(db, "t")?.is_none());
            node(db, "t", "_review_1", "worker-code-reviewer", &["**"], &[])?;
            db.execute(
                "UPDATE runtime_nodes SET stage='review' WHERE task_id='t' AND node_id='_review_1'",
                [],
            )?;
            db.execute(
                "UPDATE runtime_tasks SET state='REVIEWING' WHERE task_id='t'",
                [],
            )?;
            Ok(())
        })
        .unwrap();
    let review = claim_ready(&store, "t", &reviewer, "c", &Allow).unwrap();
    assert_eq!(names(&store, &review), ["_review_1"]);
    assert!(claim_ready(&store, "v", &writer, "c", &Allow)
        .unwrap()
        .is_empty());
    store
        .write(|db| {
            let held = write_conflict_tx(db, "v")?.unwrap();
            assert_eq!(held["holder_task"], "t");
            // Without complete attribution the hold is the task's declared scope,
            // never the checkout root.
            assert_eq!(held["paths"], json!([project.0.join("src/import.rs")]));
            let retained = current_tx(db, "u", assignment)?.unwrap();
            observe_external_job_tx(
                db,
                "u",
                assignment,
                retained["wait_id"].as_str().unwrap(),
                external_job_probe_version(&retained)?,
                "success",
                None,
            )?;
            let delivery = claim_tx(db, "u", assignment, "monitor-session")?.unwrap();
            assert_eq!(delivery["wait"]["wait_id"], original["wait_id"]);
            assert_eq!(delivery["wait"]["job"], retained["job"]);
            Ok(())
        })
        .unwrap();
}

#[test]
fn shared_checkout_review_reserves_its_files_while_disjoint_work_can_run() {
    let (p, s, reviewer) = setup();
    let writer = TaskMachine::new(&s)
        .create("u", "other work", "owner")
        .unwrap();
    s.write(|db| {
        db.execute("UPDATE runtime_tasks SET state='EXECUTING',revision=1", [])?;
        node(
            db,
            "t",
            "done",
            "worker-backend-dev",
            &["src/shared.rs"],
            &[],
        )?;
        db.execute(
            "UPDATE runtime_nodes SET status='completed' WHERE task_id='t'",
            [],
        )?;
        event_tx(
            db,
            "t",
            "NATIVE_PROJECT_WRITTEN",
            json!({"path":"src/shared.rs"}),
        )?;
        node(
            db,
            "u",
            "disjoint",
            "worker-backend-dev",
            &["src/other.rs"],
            &[],
        )?;
        node(
            db,
            "u",
            "overlap",
            "worker-backend-dev",
            &["src/shared.rs"],
            &[],
        )?;
        Ok(())
    })
    .unwrap();
    assert_eq!(
        names(&s, &claim_ready(&s, "u", &writer, "c", &Allow).unwrap()),
        ["disjoint"]
    );
    s.write(|db| {
        assert!(review_writer_tx(db, "t")?.is_none());
        let overlap = write_conflict_tx(db, "u")?.unwrap();
        assert_eq!(overlap["holder_task"], "t");
        assert_eq!(overlap["paths"], json!([p.0.join("src/shared.rs")]));
        node(db, "t", "_review_1", "worker-code-reviewer", &["**"], &[])?;
        db.execute(
            "UPDATE runtime_nodes SET stage='review' WHERE task_id='t' AND node_id='_review_1'",
            [],
        )?;
        db.execute(
            "UPDATE runtime_tasks SET state='REVIEWING' WHERE task_id='t'",
            [],
        )?;
        Ok(())
    })
    .unwrap();
    let claimed = claim_ready(&s, "t", &reviewer, "c", &Allow).unwrap();
    assert_eq!(names(&s, &claimed), ["_review_1"]);
    s.write(|db| {
        event_tx(db, "t", "REVIEW_PACKET", json!({
            "assignment_ref":claimed[0], "binding":{"kind":"task_files","paths":["src/shared.rs"]}
        }))?;
        assert!(review_writer_tx(db, "t")?.is_none());
        assert_eq!(write_conflict_tx(db, "u")?.unwrap()["holder_task"], "t");
        // Host verification can read the entire tree and must wait for the other writer.
        db.execute("UPDATE runtime_tasks SET state='VERIFYING' WHERE task_id='t'", [])?;
        assert_eq!(review_writer_tx(db, "t")?.unwrap()["holder_task"], "u");
        db.execute("UPDATE runtime_tasks SET state='COMPLETED' WHERE task_id='t'", [])?;
        assert!(NativePolicy::default().may_claim(db, "u", "overlap")?);
        Ok(())
    }).unwrap();
}

#[test]
fn sprint_revision_review_preserves_the_verified_checkout_hold_without_waiting() {
    let (_p, s, _) = setup();
    TaskMachine::new(&s)
        .create("u", "other work", "owner")
        .unwrap();
    s.write(|db| {
        db.execute("UPDATE runtime_tasks SET state='EXECUTING',revision=1", [])?;
        event_tx(db, "t", "NATIVE_PROJECT_WRITTEN", json!({"path": "one"}))?;
        let review = "_sprint_revision_review_1";
        node(db, "t", review, "worker-code-reviewer", &["**"], &[])?;
        db.execute(
            "UPDATE runtime_nodes SET stage='review' WHERE task_id='t' AND node_id=?",
            [review],
        )?;
        db.execute(
            "UPDATE runtime_tasks SET state='REVIEWING' WHERE task_id='t'",
            [],
        )?;
        node(db, "u", "next", "worker-backend-dev", &["two"], &[])?;
        let policy = NativePolicy::default();

        // A proposal review must not take a new hold, even after an older revision passed.
        event_tx(db, "t", "VERIFICATION_PASSED", json!({"revision": 0}))?;
        assert!(policy.may_claim(db, "u", "next")?);
        assert!(write_conflict_tx(db, "u")?.is_none());

        // The same proposal review now preserves the current revision's hold.
        event_tx(db, "t", "VERIFICATION_PASSED", json!({"revision": 1}))?;
        assert!(!policy.may_claim(db, "u", "next")?);
        assert_eq!(write_conflict_tx(db, "u")?.unwrap()["holder_task"], "t");

        // Seed an existing holding to distinguish entry from hold preservation.
        node(db, "u", "active", "worker-backend-dev", &["three"], &[])?;
        bind(db, "u", "active", "a", "x", "c")?;
        assert!(review_writer_tx(db, "t")?.is_none());
        assert!(policy.may_claim(db, "t", review)?);
        assert!(write_conflict_tx(db, "t")?.is_none());
        assert_eq!(
            claim_obstacles_tx(db, "t", policy.now_seconds)?[0]["reason"],
            "claimable"
        );
        Ok(())
    })
    .unwrap();
}

#[test]
fn runtime_verified_sprint_plan_review_does_not_hold_the_checkout() {
    let (_p, s, _) = setup();
    TaskMachine::new(&s)
        .create("u", "other work", "owner")
        .unwrap();
    s.write(|db| {
        db.execute("UPDATE runtime_tasks SET state='EXECUTING',revision=1", [])?;
        event_tx(
            db,
            "t",
            "SPRINT_PLANNING_BOUND",
            json!({"policy": "sprint_planning_read_only"}),
        )?;
        event_tx(
            db,
            "t",
            "VERIFICATION_PASSED",
            json!({"revision": 1, "runtime": "sprint_plan"}),
        )?;
        node(
            db,
            "t",
            "_plan_review_2",
            "worker-code-reviewer",
            &["**"],
            &[],
        )?;
        db.execute(
            "UPDATE runtime_nodes SET stage='review' WHERE task_id='t'",
            [],
        )?;
        db.execute(
            "UPDATE runtime_tasks SET state='REVIEWING' WHERE task_id='t'",
            [],
        )?;
        node(db, "u", "next", "worker-backend-dev", &["two"], &[])?;
        assert!(NativePolicy::default().may_claim(db, "u", "next")?);
        assert!(write_conflict_tx(db, "u")?.is_none());
        Ok(())
    })
    .unwrap();
}

#[test]
fn peer_yield_keeps_exact_custody_and_honors_owner_pause_across_reopen() {
    use cortex_core::scheduler::policy::peer_yield;
    let (project, store, holder) = setup();
    let waiter = TaskMachine::new(&store)
        .create("u", "first writer", "owner")
        .unwrap();
    let next = TaskMachine::new(&store)
        .create("v", "next writer", "owner")
        .unwrap();
    let (offer, later) = store.write(|db| {
        db.execute("UPDATE runtime_tasks SET state='EXECUTING',revision=1", [])?;
        node(db, "t", "working", "worker-backend-dev", &["src/shared.rs"], &[])?;
        node(db, "u", "uses_shared", "worker-backend-dev", &["src/shared.rs"], &[])?;
        node(db, "v", "later", "worker-backend-dev", &["src/shared.rs"], &[])?;
        bind(db, "t", "working", "holder-claim", "holder-attempt", "holder-channel")?;
        db.execute("INSERT INTO capacity_reservations VALUES
          ('holder-cap','conn','t','holder-claim','holder-attempt','worker','reserved','0','0',NULL)", [])?;
        let first = peer_yield::offer_tx(db, "u", "t")?;
        let later = peer_yield::offer_tx(db, "v", "t")?;
        assert_eq!(peer_yield::offer_tx(db, "u", "t")?, first);
        assert!(peer_yield::offer_tx(db, "t", "t").is_err());
        assert_eq!(peer_yield::accept_tx(db, "t", later["offer_id"].as_i64().unwrap())
            .unwrap_err().code(), "peer_yield_earlier_waiter");
        let accepted = peer_yield::accept_tx(db, "t", first["offer_id"].as_i64().unwrap())?;
        assert_eq!(accepted["status"], "accepted");
        assert!(!peer_yield::reconcile_tx(db, "t")?);
        Ok((first["offer_id"].as_i64().unwrap(), later["offer_id"].as_i64().unwrap()))
    }).unwrap();
    drop(store);
    let store = project.open();
    assert!(claim_ready(&store, "u", &waiter, "c", &Allow)
        .unwrap()
        .is_empty());
    assert!(claim_ready(&store, "v", &next, "c", &Allow)
        .unwrap()
        .is_empty());
    store.write(|db| {
        db.execute("UPDATE runtime_nodes SET status='completed',result_json='{}' WHERE assignment_ref='holder-claim'", [])?;
        assert!(!peer_yield::reconcile_tx(db, "t")?, "result does not release a live worker");
        db.execute("UPDATE delegation_provisioning SET status='terminated' WHERE attempt_id='holder-attempt'", [])?;
        db.execute("UPDATE capacity_reservations SET state='released',release_observation='process_exited' WHERE attempt_id='holder-attempt'", [])?;
        db.execute("INSERT INTO runtime_requests VALUES ('t','still-supervised','holder-channel','outside_command','fixture','{}')", [])?;
        assert!(!peer_yield::reconcile_tx(db, "t")?, "engine exit does not settle a supervised command");
        db.execute("UPDATE runtime_requests SET result_json='{\"settled\":true}' WHERE request_key='still-supervised'", [])?;
        assert!(peer_yield::reconcile_tx(db, "t")?);
        assert!(peer_yield::held(db, "t")?);
        assert!(write_conflict_tx(db, "u")?.is_none());
        Ok(())
    }).unwrap();
    assert!(claim_ready(&store, "v", &next, "c", &Allow)
        .unwrap()
        .is_empty());
    let claims = claim_ready(&store, "u", &waiter, "c", &Allow).unwrap();
    assert_eq!(names(&store, &claims), ["uses_shared"]);
    assert!(claim_ready(&store, "u", &waiter, "c", &Allow)
        .unwrap()
        .is_empty());
    store
        .write(|db| {
            use cortex_core::channels::{self, Principal};
            let channel = channels::issue_tx(
                db,
                "u",
                &waiter,
                Principal::Worker {
                    assignment: &claims[0],
                },
            )?;
            channels::bind_session_tx(db, &channel, "worker-session")?;
            let active = channels::authenticate(db, &channel.channel_id, channel.secret(), true)?;
            db.execute(
                "INSERT INTO capacity_reservations VALUES
          ('waiter-cap','conn','u',?,?,'worker','reserved','0','0',NULL)",
                (&claims[0], &active.attempt),
            )?;
            assert!(!peer_yield::reconcile_tx(db, "t")?);
            assert_eq!(
                peer_yield::decline_tx(db, "t", offer).unwrap_err().code(),
                "peer_yield_transfer_running"
            );
            assert_eq!(
                peer_yield::decline_tx(db, "t", later)?["status"],
                "declined"
            );
            cortex_core::lifecycle::domain::owner_pause_tx(
                db,
                "t",
                &holder,
                "manual-pause",
                false,
                0,
            )?;
            db.execute(
                "UPDATE runtime_nodes SET status='completed',result_json='{}' WHERE task_id='u'",
                [],
            )?;
            db.execute(
                "UPDATE delegation_provisioning SET status='terminated' WHERE attempt_id=?",
                [&active.attempt],
            )?;
            db.execute(
                "UPDATE capacity_reservations SET state='released',release_observation='process_exited' WHERE attempt_id=?",
                [&active.attempt],
            )?;
            assert!(peer_yield::reconcile_tx(db, "t")?);
            assert!(!peer_yield::held(db, "t")?);
            assert_eq!(
                db.query_row(
                    "SELECT state FROM runtime_tasks WHERE task_id='t'",
                    [],
                    |row| row.get::<_, String>(0)
                )?,
                "PAUSED"
            );
            assert!(!peer_yield::reconcile_tx(db, "t")?);
            Ok(())
        })
        .unwrap();
}

#[test]
fn parallel_scope_request_checkpoints_only_the_caller_and_preserves_coordinator_input() {
    use cortex_core::channels::{self, Principal};
    use cortex_core::lifecycle::{domain, waits::dependency};
    let (_project, store, owner) = setup();
    store
        .write(|db| {
            let launch = |id: &str, path: &str| -> CoreResult<_> {
                node(db, "t", id, "worker-backend-dev", &[path], &[])?;
                let assignment = claim_ready_tx(db, "t", &owner, "native-host", &Allow)?
                    .pop()
                    .unwrap();
                let channel = channels::issue_tx(
                    db,
                    "t",
                    &owner,
                    Principal::Worker {
                        assignment: &assignment,
                    },
                )?;
                channels::bind_session_tx(db, &channel, id)?;
                Ok((assignment, channel))
            };
            let (consumer, caller) = launch("consumer", "src")?;
            let (producer, sibling) = launch("producer", "api")?;
            let identity = channels::authenticate(db, &caller.channel_id, caller.secret(), true)?;
            let slot = reserve_tx(
                db,
                &Reservation {
                    task: "t",
                    connection: "engine",
                    assignment: Some(&consumer),
                    attempt: &identity.attempt,
                    kind: ReservationKind::Worker,
                    connection_limit: 2,
                },
            )?
            .unwrap();
            let proposal =
                json!({"reason":"A separate step must publish the API contract","scope":["api"]});
            let propose = |args: &serde_json::Value| {
                domain::propose_replan_tx(
                    db,
                    "t",
                    &caller.channel_id,
                    "scope",
                    "scope_request",
                    args,
                )
            };
            assert_eq!(
                propose(&json!({"scope":["../escape"]})).unwrap_err().code(),
                "invalid_scope"
            );
            db.execute(
                "INSERT INTO runtime_requests VALUES ('t','check',?,'command_run','bound',?)",
                (
                    &caller.channel_id,
                    json!({"outcome_unknown":true,"settled":true,"complete":true}).to_string(),
                ),
            )?;
            assert_eq!(
                propose(&proposal).unwrap_err().code(),
                "dependency_handoff_effects_unsettled"
            );
            assert!(current_tx(db, "t", &consumer)?.is_none());
            db.execute(
                "UPDATE runtime_requests SET result_json=? WHERE request_key='check'",
                [json!({"settled":true,"complete":true,"exit_code":0}).to_string()],
            )?;
            let response = propose(&proposal)?;
            assert_eq!(response, propose(&proposal)?);
            assert_eq!(response["decision"], "dependency_handoff");
            assert_eq!(response["status"], "checkpoint_requested");
            assert_eq!(response["scope_granted"], false);
            assert_eq!(
                domain::task_tx(db, "t")?,
                (cortex_core::TaskState::Executing, 1)
            );
            dependency::park_settled(db, "t", None)?;
            let wait = current_tx(db, "t", &consumer)?.unwrap();
            assert_eq!(wait["status"], "checkpoint");
            assert_eq!(wait["command_receipts"][0]["exit_code"], 0);
            assert!(current_tx(db, "t", &producer)?.is_none());
            channels::revoke_tx(db, &caller.channel_id)?;
            settle_tx(db, &slot, ProcessObservation::ConfirmedExited)?;
            db.execute(
                "UPDATE delegation_provisioning SET status='terminated' WHERE channel_id=?",
                [&caller.channel_id],
            )?;
            dependency::park_settled(db, "t", None)?;
            let parked = dependency::pending(db, "t")?.unwrap();
            assert_eq!(parked["status"], "parked");
            assert_eq!(parked["assignment_ref"], consumer);
            let prompt = dependency::prompt(db, "t", parked)?;
            assert_eq!(prompt["wait_id"], response["wait_id"]);
            assert_eq!(prompt["checkpoint"]["scope"], proposal["scope"]);
            assert_eq!(prompt["checkpoint"]["blocker_evidence"], proposal["reason"]);
            let coordinator = channels::issue_tx(
                db,
                "t",
                &owner,
                Principal::DependencyHandoff {
                    wait: response["wait_id"].as_str().unwrap(),
                    snapshot: prompt["decision_snapshot"].as_str().unwrap(),
                    repair: false,
                },
            )?;
            channels::bind_session_tx(db, &coordinator, "decision")?;
            let authorized =
                channels::authenticate(db, &coordinator.channel_id, coordinator.secret(), true)?;
            let args = json!({"request_key":"resolve","wait_id":response["wait_id"],
             "expected_plan":prompt["expected_plan"],"producer":"producer"});
            assert_eq!(
                dependency::resolve(db, &authorized, &coordinator.channel_id, &args)?["status"],
                "linked"
            );
            assert_eq!(
                dependency::parked_predecessor(db, "t", 1, "consumer")?,
                Some(consumer)
            );
            assert_eq!(
                channels::authenticate(db, &sibling.channel_id, sibling.secret(), true)?.assignment,
                Some(producer)
            );
            assert_eq!(
                db.query_row(
                    "SELECT count(*) FROM runtime_events WHERE task_id='t' AND type IN
            ('LIVE_ASSIGNMENTS_CANCELLED','REPLAN_REQUEST_ACCEPTED')",
                    [],
                    |row| row.get::<_, i64>(0)
                )?,
                0
            );
            assert_eq!(
                db.query_row(
                    "SELECT scope_json FROM runtime_nodes WHERE node_id='consumer'",
                    [],
                    |r| r.get::<_, String>(0)
                )?,
                json!(["src"]).to_string()
            );
            Ok(())
        })
        .unwrap();
}

#[test]
fn parallel_scope_request_keeps_solo_worker_replan() {
    use cortex_core::channels::{self, Principal};
    use cortex_core::lifecycle::domain;
    let (_project, store, owner) = setup();
    store
        .write(|db| {
            node(db, "t", "consumer", "worker-backend-dev", &["src"], &[])?;
            let assignment = claim_ready_tx(db, "t", &owner, "native-host", &Allow)?
                .pop()
                .unwrap();
            let caller = channels::issue_tx(
                db,
                "t",
                &owner,
                Principal::Worker {
                    assignment: &assignment,
                },
            )?;
            channels::bind_session_tx(db, &caller, "solo")?;
            let receipt = domain::propose_replan_tx(
                db,
                "t",
                &caller.channel_id,
                "scope",
                "scope_request",
                &json!({"reason":"The original decomposition is invalid","scope":["api"]}),
            )?;
            assert_eq!(receipt["decision"], "replan");
            assert_eq!(receipt["scope_granted"], false);
            assert_eq!(
                domain::task_tx(db, "t")?.0,
                cortex_core::TaskState::Recovering
            );
            assert!(current_tx(db, "t", &assignment)?.is_none());
            Ok(())
        })
        .unwrap();
}

#[test]
fn parallel_worker_replan_preserves_independent_work_and_consultation() {
    use cortex_core::channels::{self, Principal};
    use cortex_core::lifecycle::{domain, plan, waits::dependency};
    use cortex_core::TaskState;
    for (operation, stage, exhausted) in [
        ("scope_request", "execution", false),
        ("replan_request", "execution", false),
        ("replan_request", "execution", true),
        ("escalation_request", "execution", false),
        ("scope_request", "outcome_review", false),
        ("replan_request", "review", false),
    ] {
        let (_project, store, owner) = setup();
        store.write(|db|{
            let role=if stage=="execution" {"worker-backend-dev"} else {"worker-code-reviewer"};
            node(db,"t","requester",role,&["src"],&[])?;
            let assignment=claim_ready_tx(db,"t",&owner,"native-host",&Allow)?.pop().unwrap();
            db.execute("UPDATE runtime_nodes SET stage=? WHERE node_id='requester'",[stage])?;
            if stage=="review" {db.execute("UPDATE runtime_tasks SET state='REVIEWING'",[])?;}
            let caller=channels::issue_tx(db,"t",&owner,Principal::Worker{assignment:&assignment})?;
            channels::bind_session_tx(db,&caller,"requesting-session")?;
            let identity=channels::authenticate(db,&caller.channel_id,caller.secret(),true)?;
            let slot=reserve_tx(db,&Reservation{task:"t",connection:"engine",assignment:Some(&assignment),
                attempt:&identity.attempt,kind:ReservationKind::Worker,connection_limit:1})?.unwrap();
            node(db,"t","independent","worker-backend-dev",&["docs"],&[])?;
            node(db,"t","blocked","worker-backend-dev",&["tests"],&["requester"])?;
            if stage=="review" {db.execute("UPDATE runtime_nodes SET stage='review'",[])?;}
            let mut proposal=json!({"reason":"The original decomposition cannot meet the contract."});
            if operation=="scope_request" {proposal["scope"]=json!(["api"]);}
            if operation=="escalation_request" {
                assert_eq!(domain::propose_replan_tx(db,"t",&caller.channel_id,"invalid",operation,&proposal)
                    .unwrap_err().code(),"consultation_question_and_reason_required");
                proposal["question"]=json!("Which schema permits the required callback?");
            }
            if exhausted {
                for i in 0..3 {
                    let old = format!("failed-{i}");
                    db.execute("INSERT INTO runtime_nodes VALUES ('t',0,?,'worker-general','Blocked','[]','[]','execution','failed',?,NULL)",(&old,&old))?;
                    let id = event_tx(db,"t","RETURNED_TO_COORDINATOR",json!({"handoff":{"assignment_ref":old}}))?;
                    event_tx(db,"t","REPLAN_REQUEST_ACCEPTED",json!({"operation":"replan_request","handoff_id":id,"forward_progress":false}))?;
                }
            }
            let request=||domain::propose_replan_tx(db,"t",&caller.channel_id,"proposal",operation,&proposal);
            let receipt=request()?;
            assert_eq!(receipt,request()?);
            assert_eq!(receipt["status"],"checkpoint_requested");
            assert_eq!(receipt["scope_granted"],false);
            assert!(!domain::resume_deferred_replan_tx(db,"t")?);
            channels::revoke_tx(db,&caller.channel_id)?;
            settle_tx(db,&slot,ProcessObservation::ConfirmedExited)?;
            db.execute("UPDATE delegation_provisioning SET status='terminated' WHERE channel_id=?",[&caller.channel_id])?;
            dependency::park_settled(db,"t",None)?;
            assert!(projection_tx(db,"t")?.iter().any(|w| w["status"]=="parked"
                && w["wait_id"]==receipt["wait_id"] && w["assignment_ref"]==assignment
                && w["node_id"]=="requester"));
            assert!(!domain::resume_deferred_replan_tx(db,"t")?);
            let claims=claim_ready_tx(db,"t",&owner,"native-host",&Allow)?;
            assert_eq!(claims.len(),1,"{operation} {stage}");
            assert_eq!(db.query_row("SELECT node_id FROM runtime_nodes WHERE assignment_ref=?",[&claims[0]],|r|r.get::<_,String>(0))?,"independent");
            assert!(!domain::resume_deferred_replan_tx(db,"t")?);
            db.execute("UPDATE runtime_nodes SET status='completed' WHERE node_id='independent'",[])?;
            if operation=="scope_request" && stage=="execution" {
                assert!(dependency::pending(db,"t")?.is_some());
                assert!(!domain::resume_deferred_replan_tx(db,"t")?);
                return Ok(());
            }
            assert!(dependency::pending(db,"t")?.is_none());
            db.execute("INSERT INTO runtime_requests VALUES ('t','late','sibling','command_run','bound',?)",
                [json!({"complete":true,"settled":true,"outcome_unknown":true}).to_string()])?;
            assert!(!domain::resume_deferred_replan_tx(db,"t")?);
            db.execute("UPDATE runtime_requests SET result_json=? WHERE request_key='late'",
                [json!({"complete":true,"settled":true,"exit_code":0}).to_string()])?;
            assert!(domain::resume_deferred_replan_tx(db,"t")?);
            assert!(!domain::resume_deferred_replan_tx(db,"t")?);
            assert_eq!(domain::task_tx(db,"t")?.0,TaskState::Recovering);
            assert_eq!(db.query_row("SELECT status FROM runtime_nodes WHERE node_id='independent'",[],|r|r.get::<_,String>(0))?,"completed");
            let accepted=db.query_row("SELECT count(*) FROM runtime_events WHERE type='REPLAN_REQUEST_ACCEPTED'",[],|r|r.get::<_,i64>(0))?;
            if exhausted {
                assert_eq!(accepted,3);
                assert_eq!(receipt["decision"],"technical_consultation");
                assert_eq!(receipt["accepted"],false);
                assert!(cortex_core::lifecycle::automatic::owed(db,"t")?.is_some());
                return Ok(());
            }
            assert_eq!(accepted,1);
            if operation=="escalation_request" {
                assert_eq!(receipt["decision"],"senior_consultation");
                domain::settle_recovery_tx(db,"t",TaskState::Planning)?;
                plan::accept_tx(db,"t","coordinator","new-plan",&with_goal(&json!({
                    "tasks":[{"id":"work","role":"backend-dev","objective":"Proceed","dependencies":[],"scope":["src"]}],
                    "verification":[["cargo","test"]]
                })))?;
                let objective:String=db.query_row("SELECT objective FROM runtime_nodes WHERE revision=2 AND node_id='_consultation'",[],|r|r.get(0))?;
                assert!(objective.contains(proposal["question"].as_str().unwrap()));
            }
            Ok(())
        }).unwrap();
    }
}

#[test]
fn parallel_worker_replan_preserves_owner_obstacle_for_multiple_requesters() {
    use cortex_core::channels::{self, Principal};
    use cortex_core::lifecycle::{domain, obstacles, waits::dependency};
    let (_project, store, owner) = setup();
    store.write(|db|{
        node(db,"t","guarded","worker-backend-dev",&["credential"],&[])?;
        db.execute("UPDATE runtime_nodes SET status='failed',assignment_ref='asg-blocked' WHERE node_id='guarded'",[])?;
        event_tx(db,"t","OWNER_ACTION_REQUIRED",json!({"id":"oa","kind":"access","service":"sudo","node":"guarded","revision":1}))?;
        event_tx(db,"t","FAILURE_CLASSIFIED",json!({"assignment_ref":"asg-blocked","obstacle":"oa","class":"access","node":"guarded","revision":1}))?;
        for name in ["first","second"] {
            node(db,"t",name,"worker-backend-dev",&[name],&[])?;
            let assignment=claim_ready_tx(db,"t",&owner,"native-host",&Allow)?.pop().unwrap();
            let caller=channels::issue_tx(db,"t",&owner,Principal::Worker{assignment:&assignment})?;
            channels::bind_session_tx(db,&caller,name)?;
            let identity=channels::authenticate(db,&caller.channel_id,caller.secret(),true)?;
            let slot=reserve_tx(db,&Reservation{task:"t",connection:"engine",assignment:Some(&assignment),
                attempt:&identity.attempt,kind:ReservationKind::Worker,connection_limit:2})?.unwrap();
            let receipt=domain::propose_replan_tx(db,"t",&caller.channel_id,name,"replan_request",
                &json!({"reason":"Changed decomposition"}))?;
            assert_eq!(receipt["status"],"checkpoint_requested");
            channels::revoke_tx(db,&caller.channel_id)?;
            settle_tx(db,&slot,ProcessObservation::ConfirmedExited)?;
            db.execute("UPDATE delegation_provisioning SET status='terminated' WHERE channel_id=?",[&caller.channel_id])?;
            dependency::park_settled(db,"t",None)?;
            assert!(!domain::resume_deferred_replan_tx(db,"t")?);
            assert_eq!(obstacles::parked(db,"t")?.len(),1);
        }
        event_tx(db,"t","OWNER_ACTION_RESOLVED",json!({"id":"oa"}))?;
        assert!(!domain::resume_deferred_replan_tx(db,"t")?);
        assert_eq!(obstacles::retry_unblocked_tx(db,"t")?,["guarded"]);
        assert!(!domain::resume_deferred_replan_tx(db,"t")?);
        db.execute("UPDATE runtime_nodes SET status='completed' WHERE node_id='guarded'",[])?;
        assert!(domain::resume_deferred_replan_tx(db,"t")?);
        assert!(!domain::resume_deferred_replan_tx(db,"t")?);
        assert_eq!(db.query_row("SELECT json_array_length(payload_json,'$.request_events') FROM runtime_events
            WHERE type='DEFERRED_REPLAN_STARTED'",[],|r|r.get::<_,i64>(0))?,2);
        Ok(())
    }).unwrap();
}

#[test]
fn early_dependency_checkpoint_releases_only_after_settlement_and_resumes_once() {
    use cortex_core::channels::{self, Principal};
    use cortex_core::lifecycle::waits::dependency;
    for (operation, wrapped) in [
        ("command_run", false),
        ("outside_command", false),
        ("outside_command", true),
    ] {
        let (project, store, owner) = setup();
        let (consumer, worker_channel, reservation, wait_id) = store
            .write(|db| {
                node(db, "t", "consumer", "worker-backend-dev", &["src"], &[])?;
                let consumer = claim_ready_tx(db, "t", &owner, "native-host", &Allow)?
                    .pop()
                    .unwrap();
                node(db, "t", "producer", "worker-backend-dev", &["api"], &[])?;
                node(
                    db,
                    "t",
                    "circular",
                    "worker-backend-dev",
                    &["tests"],
                    &["consumer"],
                )?;
                let worker = channels::issue_tx(
                    db,
                    "t",
                    &owner,
                    Principal::Worker {
                        assignment: &consumer,
                    },
                )?;
                channels::bind_session_tx(db, &worker, "worker-session")?;
                let i = channels::authenticate(db, &worker.channel_id, worker.secret(), true)?;
                let reference = "native-command:checkpoint";
                db.execute(
                    "INSERT INTO runtime_requests VALUES ('t','check',?,?,'bound',?)",
                    (&worker.channel_id, operation, json!({"tool_call_ref":reference,
                        "wait_supported":true,"settled":false,"complete":false}).to_string()),
                )?;
                let waiting = request_command_tx(
                    db, &i, &worker.channel_id, "worker-session", reference, "command-wait",
                )?;
                assert_eq!(waiting["state"], "waiting");
                db.execute(
                    "INSERT INTO large_outputs VALUES ('lo_checkpoint','t',?,'terminal',NULL,
                 'checkpoint.bin',3,0,0,NULL,NULL,'now')",
                    [&worker.channel_id],
                )?;
                let mut receipt = json!({"tool_call_ref":reference,"complete":true,
                    "settled":true,"wait_supported":true,"exit_code":0,
                    "large_output_id":"lo_checkpoint"});
                if wrapped {
                    receipt = json!({"complete":true,"reply":{
                        "isError":false,"structuredContent":receipt}});
                }
                db.execute(
                    "UPDATE runtime_requests SET result_json=? WHERE task_id='t' AND actor=? AND request_key='check'",
                    (receipt.to_string(), &worker.channel_id),
                )?;
                let mut wait = current_tx(db, "t", &consumer)?.unwrap();
                refresh_command_tx(db, &mut wait, false)?;
                let delivery = claim_tx(db, "t", &consumer, "worker-session")?.unwrap();
                assert_eq!(delivery["wait"]["command_outcome"]["large_output_id"], "lo_checkpoint");
                assert!(finish_tx(db, "t", waiting["wait_id"].as_str().unwrap(),
                    delivery["wait"]["delivery_id"].as_str().unwrap(), None)?);
                let reservation = reserve_tx(
                    db,
                    &Reservation {
                        task: "t",
                        connection: "engine",
                        assignment: Some(&consumer),
                        attempt: &i.attempt,
                        kind: ReservationKind::Worker,
                        connection_limit: 1,
                    },
                )?
                .unwrap();
                let signal = json!({"request_key":"signal","completed_work":"Read the caller",
            "needed_result":"API schema","blocker_evidence":"Schema is absent",
            "verification":"Check the schema version","next_action":"Use schema v2"});
                let requested = dependency::request(db, &i, &worker.channel_id, &signal)?;
                assert_eq!(
                    dependency::request(db, &i, &worker.channel_id, &signal)?,
                    requested
                );
                assert_eq!(requested["status"], "signalled");
                assert!(current_tx(db, "t", &consumer)?.is_none());
                let wait_id = requested["wait_id"].as_str().unwrap().to_owned();
                let checkpoint = json!({"request_key":"checkpoint","wait_id":wait_id,
            "completed_work":"Read both callers","next_action":"Use schema v2"});
                assert_eq!(
                    dependency::checkpoint(db, &i, &worker.channel_id, &checkpoint)?,
                    dependency::checkpoint(db, &i, &worker.channel_id, &checkpoint)?
                );
                dependency::park_settled(db, "t", None)?;
                assert_eq!(
                    current_tx(db, "t", &consumer)?.unwrap()["status"],
                    "checkpoint"
                );
                assert!(!worker_capacity_available(db, "t", "engine", 1)?);
                Ok((consumer, worker.channel_id, reservation, wait_id))
            })
            .unwrap();

        let (coordinator, decision) = store
            .write(|db| {
                let checkpoint = dependency::pending(db, "t")?.unwrap();
                let snapshot = dependency::prompt(db, "t", checkpoint)?;
                let decision = json!({"request_key":"choose","wait_id":wait_id,
            "expected_plan":snapshot["expected_plan"],"producer":"producer"});
                let snapshot = snapshot["decision_snapshot"].as_str().unwrap();
                let issue = || {
                    channels::issue_tx(
                        db,
                        "t",
                        &owner,
                        Principal::DependencyHandoff {
                            wait: &wait_id,
                            snapshot,
                            repair: false,
                        },
                    )
                };
                let abandoned = issue()?;
                let i =
                    channels::authenticate(db, &abandoned.channel_id, abandoned.secret(), false)?;
                let slot = reserve_tx(
                    db,
                    &Reservation {
                        task: "t",
                        connection: "engine",
                        assignment: None,
                        attempt: &i.attempt,
                        kind: ReservationKind::Coordinator,
                        connection_limit: 1,
                    },
                )?
                .unwrap();
                assert!(dependency::pending(db, "t")?.is_none());
                channels::revoke_tx(db, &abandoned.channel_id)?;
                settle_tx(db, &slot, ProcessObservation::ConfirmedExited)?;
                db.execute(
                    "UPDATE delegation_provisioning SET status='terminated' WHERE channel_id=?",
                    [&abandoned.channel_id],
                )?;
                dependency::unresolved(db, "t", &wait_id, snapshot)?;
                assert!(dependency::pending(db, "t")?.is_some());
                let coordinator = issue()?;
                assert!(dependency::pending(db, "t")?.is_none());
                channels::bind_session_tx(db, &coordinator, "coord-session")?;
                Ok((coordinator, decision))
            })
            .unwrap();
        let mut circular = decision.clone();
        circular["producer"] = json!("circular");
        let resolve = |db: &Transaction<'_>, args: &serde_json::Value| {
            let i =
                channels::authenticate(db, &coordinator.channel_id, coordinator.secret(), true)?;
            dependency::resolve(db, &i, &coordinator.channel_id, args)
        };
        assert_eq!(
            store.write(|db| resolve(db, &circular)).unwrap_err().code(),
            "dependency_cycle"
        );
        let mut stale = decision.clone();
        stale["expected_plan"] = json!("stale");
        assert_eq!(
            store.write(|db| resolve(db, &stale)).unwrap_err().code(),
            "active_plan_changed"
        );
        store
            .write(|db| {
                assert_eq!(resolve(db, &decision)?, resolve(db, &decision)?);
                channels::revoke_tx(db, &worker_channel)?;
                assert!(settle_tx(
                    db,
                    &reservation,
                    ProcessObservation::ConfirmedExited
                )?);
                db.execute(
                    "UPDATE delegation_provisioning SET status='terminated' WHERE channel_id=?",
                    [&worker_channel],
                )?;
                dependency::park_settled(db, "t", None)?;
                assert!(worker_capacity_available(db, "t", "engine", 1)?);
                assert_eq!(
                    dependency::parked_predecessor(db, "t", 1, "consumer")?,
                    Some(consumer.clone())
                );
                Ok(())
            })
            .unwrap();
        drop(store);
        let store = project.open();
        store
        .write(|db| {
            assert_eq!(
                dependency::parked_predecessor(db, "t", 1, "consumer")?,
                Some(consumer.clone())
            );
            let claims = claim_ready_tx(db, "t", &owner, "native-host", &Allow)?;
            assert_eq!(claims.len(), 1);
            let producer = &claims[0];
            let result = json!({"report_ref":"r_aaaaaaaaaaaa","status":"completed"});
            db.execute(
                "UPDATE runtime_nodes SET status='completed',result_json=? WHERE assignment_ref=?",
                (result.to_string(), producer),
            )?;
            assert!(claim_ready_tx(db, "t", &owner, "native-host", &Allow)?.is_empty());
            db.execute(
                "INSERT INTO reports VALUES ('r_aaaaaaaaaaaa','t','report','result.md','now')",
                [],
            )?;
            event_tx(
                db,
                "t",
                "WORKER_COMPLETED",
                json!({"assignment_ref":producer,"attempt_id":"producer-attempt","result":result}),
            )?;
            let resumed = claim_ready_tx(db, "t", &owner, "native-host", &Allow)?;
            assert_eq!(resumed.len(), 1);
            assert_ne!(resumed[0], consumer);
            let brief = dependency::continuation(db, "t", 1, "consumer", &resumed[0])?.unwrap();
            assert_eq!(brief["checkpoint"]["completed_work"], "Read both callers");
            assert_eq!(brief["dependency"]["report_ref"], "r_aaaaaaaaaaaa");
            assert_eq!(brief["command_receipts"][0]["exit_code"], 0);
            assert_eq!(
                brief["command_receipts"][0]["large_output_id"],
                "lo_checkpoint"
            );
            // The brief labels the inherited receipts as history and states when a
            // fresh check receipt is required and which tool reads the retained output.
            assert!(brief["instruction"]
                .as_str()
                .unwrap()
                .contains("historical context"));
            let rule = brief["command_receipts_eligibility"].as_str().unwrap();
            assert!(rule.contains("read_large_output"), "{rule}");
            assert!(rule.contains("only with a receipt from a command this attempt ran"));
            assert!(rule.contains("foreign_attempt"));
            // The successor cites the inherited receipt as a passed check: the
            // runtime keeps it unverified and names it as an earlier attempt's
            // receipt with the eligibility rule, never as an unknown reference.
            let successor = channels::issue_tx(
                db,
                "t",
                &owner,
                Principal::Worker {
                    assignment: &resumed[0],
                },
            )?;
            assert!(brief["command_receipts"][0].get("tool_call_ref").is_none());
            assert_eq!(brief["command_receipts"][0]["command_reference_available"], false);
            let inherited = brief["command_receipts"][0]["historical_command_ref"]
                .as_str()
                .unwrap()
                .to_owned();
            let claims = [
                json!({"name":"callers","outcome":"passed","tool_call_ref":inherited}),
                json!({"name":"guess","outcome":"passed","tool_call_ref":"native-command:unknown"}),
            ];
            let runs =
                cortex_core::lifecycle::worker_checks::load_runs(db, "t", &successor.channel_id)?;
            assert!(runs.is_empty());
            let mut checks = cortex_core::lifecycle::worker_checks::evaluate(&claims, &runs, None)?;
            cortex_core::lifecycle::worker_checks::classify_earlier_attempt_refs(
                db,
                "t",
                &successor.channel_id,
                &mut checks,
            )?;
            assert_eq!(checks[0]["outcome"], "unverified");
            assert_eq!(checks[0]["claimed_outcome"], "passed");
            assert_eq!(checks[0]["evidence_gap"], "foreign_attempt");
            assert!(checks[0]["blocker"]
                .as_str()
                .unwrap()
                .contains("run it once in this attempt"));
            assert_eq!(checks[1]["evidence_gap"], "tool_call_ref_unknown");
            // The parked attempt's own channel still resolves its receipt.
            let own = cortex_core::lifecycle::worker_checks::load_runs(db, "t", &worker_channel)?;
            assert_eq!(own.len(), 1);
            event_tx(
                db,
                "t",
                "NATIVE_ATTEMPT_DELIVERY",
                json!({"assignment_ref":resumed[0],"attempt":"resumed-attempt","first":true}),
            )?;
            assert!(claim_ready_tx(db, "t", &owner, "native-host", &Allow)?.is_empty());
            assert_eq!(
                db.query_row(
                    "SELECT revision FROM runtime_tasks WHERE task_id='t'",
                    [],
                    |r| r.get::<_, i64>(0)
                )?,
                1
            );
            assert_eq!(
                db.query_row(
                    "SELECT dependencies_json FROM runtime_nodes WHERE node_id='consumer'",
                    [],
                    |r| r.get::<_, String>(0)
                )?,
                "[]"
            );
            Ok(())
        })
        .unwrap();
        let timings = cortex_core::observability::task_timings(&store, "t").unwrap();
        for category in [
            "dependency_decision",
            "dependency_checkpoint",
            "dependency_handoff",
        ] {
            assert!(
                timings
                    .intervals
                    .iter()
                    .any(|interval| interval.category == category && interval.source.len() == 2),
                "missing {category}"
            );
        }
    }
}

#[test]
fn legacy_parked_dependency_repairs_once_without_restarting_independent_work() {
    use cortex_core::channels::{self, Principal};
    use cortex_core::lifecycle::{self, waits::dependency};
    let (_project, store, owner) = setup();
    let (snapshot, original_plan, coordinator) = store
        .write(|db| {
            node(db, "t", "consumer", "worker-backend-dev", &["src"], &[])?;
            node(db, "t", "finished", "worker-backend-dev", &["api"], &[])?;
            node(db, "t", "independent", "worker-backend-dev", &["docs"], &[])?;
            db.execute(
                "UPDATE runtime_nodes SET status='completed' WHERE node_id='finished'",
                [],
            )?;
            let mut wait = json!({"wait_id":"legacy-wait","task_id":"t","revision":1,
            "node_id":"consumer","kind":"dependency","status":"parked",
            "checkpoint":{"needed_result":"Observe the prerequisite"}});
            lifecycle::waits::change_tx(db, &mut wait)?;
            let prompt = dependency::prompt(db, "t", dependency::pending(db, "t")?.unwrap())?;
            let snapshot = prompt["decision_snapshot"].as_str().unwrap();
            let first = channels::issue_tx(
                db,
                "t",
                &owner,
                Principal::DependencyHandoff {
                    wait: "legacy-wait",
                    snapshot,
                    repair: false,
                },
            )?;
            channels::revoke_tx(db, &first.channel_id)?;
            dependency::unresolved(db, "t", "legacy-wait", snapshot)?;
            let prompt = dependency::prompt(db, "t", dependency::pending(db, "t")?.unwrap())?;
            assert_eq!(prompt["repair"], true);
            let coordinator = channels::issue_tx(
                db,
                "t",
                &owner,
                Principal::DependencyHandoff {
                    wait: "legacy-wait",
                    snapshot,
                    repair: true,
                },
            )?;
            assert!(dependency::pending(db, "t")?.is_none());
            Ok((
                snapshot.to_owned(),
                prompt["expected_plan"].clone(),
                coordinator,
            ))
        })
        .unwrap();
    store
        .write(|db| {
            assert!(
                dependency::pending(db, "t")?.is_none(),
                "admission survives a new transaction"
            );
            channels::revoke_tx(db, &coordinator.channel_id)?;
            assert!(
                dependency::pending(db, "t")?.is_none(),
                "settled repair is never replayed"
            );
            dependency::unresolved_turn(db, "t", "legacy-wait", &snapshot, true)?;
            assert!(
                dependency::pending(db, "t")?.is_none(),
                "exhaustion survives settlement"
            );
            let ready = claim_ready_tx(db, "t", &owner, "native-host", &Allow)?;
            assert_eq!(ready.len(), 1);
            let running: String = db.query_row(
                "SELECT node_id FROM runtime_nodes WHERE assignment_ref=?",
                [&ready[0]],
                |r| r.get(0),
            )?;
            assert_eq!(running, "independent");
            let preserved: String = db.query_row(
                "SELECT status FROM runtime_nodes WHERE node_id='finished'",
                [],
                |r| r.get(0),
            )?;
            assert_eq!(preserved, "completed");
            let prompt = dependency::prompt(db, "t", dependency::pending(db, "t")?.unwrap())?;
            assert_eq!(
                prompt["repair"], false,
                "changed graph can justify another decision"
            );
            assert_eq!(prompt["expected_plan"], original_plan);
            Ok(())
        })
        .unwrap();
}

#[test]
fn early_dependency_checkpoint_new_step_keeps_live_worker_and_delivers_exact_result() {
    use cortex_core::channels::{self, Principal};
    use cortex_core::lifecycle::{plan, waits::dependency};
    let (_project, store, owner) = setup();
    store.write(|db| {
        let proposed = json!({"tasks":[{"id":"consumer","role":"general","objective":"Use the API schema",
            "dependencies":[],"scope":["src"],"model":"auto","delivers":["work"],"competencies":["backend"]}],
            "verification":[["cargo","test"]],"outcomes":[{"id":"work","statement":"The caller uses the API schema"}]});
        let plan = plan::validate(&proposed)?;
        db.execute("UPDATE runtime_tasks SET plan_json=? WHERE task_id='t'", [plan.to_string()])?;
        event_tx(db, "t", "PLAN_ACCEPTED", json!({"revision":1,"plan":plan}))?;
        let role = plan["tasks"][0]["role"].as_str().unwrap();
        node(db, "t", "consumer", role, &["src"], &[])?;
        let consumer = claim_ready_tx(db, "t", &owner, "native-host", &Allow)?.pop().unwrap();
        let credential = channels::issue_tx(db, "t", &owner, Principal::Worker { assignment:&consumer })?;
        channels::bind_session_tx(db,&credential,"live-session")?;
        let worker = channels::authenticate(db,&credential.channel_id,credential.secret(),true)?;
        let response = dependency::request(db,&worker,&credential.channel_id,&json!({
            "request_key":"signal","completed_work":"Read caller","needed_result":"API schema",
            "blocker_evidence":"Schema absent","verification":"Check v2","next_action":"Use schema v2",
        }))?;
        let wait_id = response["wait_id"].as_str().unwrap();
        let snapshot = dependency::prompt(db,"t",dependency::pending(db,"t")?.unwrap())?;
        let coord = channels::issue_tx(db,"t",&owner,Principal::DependencyHandoff {
            wait:wait_id, snapshot:snapshot["decision_snapshot"].as_str().unwrap(), repair:false,
        })?;
        channels::bind_session_tx(db,&coord,"coordinator-session")?;
        let coord_identity = channels::authenticate(db,&coord.channel_id,coord.secret(),true)?;
        let added = json!({"request_key":"choice","wait_id":wait_id,"expected_plan":snapshot["expected_plan"],
            "producer":"schema","new_step":{"id":"schema","role":"general","objective":"Publish the API schema",
            "scope":["api"],"dependencies":[],"delivers":[],"competencies":["backend"]}});
        assert_eq!(dependency::resolve(db,&coord_identity,&coord.channel_id,&added)?["status"],"linked");
        assert_eq!(dependency::resolve(db,&coord_identity,&coord.channel_id,&added)?["status"],"linked");
        assert!(dependency::pending(db,"t")?.is_none());
        assert_eq!(dependency::live_waiting(db,"t",&consumer)?.unwrap()["status"],"signalled");
        let (revision, steps, amendments): (i64,i64,i64) = db.query_row(
            "SELECT revision,(SELECT count(*) FROM runtime_nodes WHERE task_id='t'),
             (SELECT count(*) FROM runtime_events WHERE task_id='t' AND type='PLAN_AMENDED')
             FROM runtime_tasks WHERE task_id='t'", [], |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?)))?;
        assert_eq!((revision,steps,amendments),(1,2,1));
        let result = json!({"report_ref":"r_aaaaaaaaaaa2","status":"completed"});
        db.execute("UPDATE runtime_nodes SET status='completed',assignment_ref='accepted',result_json=? WHERE node_id='schema'",
            [result.to_string()])?;
        db.execute("INSERT INTO reports VALUES ('r_aaaaaaaaaaa2','t','report','result.md','now')", [])?;
        event_tx(db, "t", "WORKER_COMPLETED", json!({"assignment_ref":"accepted","attempt_id":"producer-attempt","result":result}))?;
        dependency::refresh_live(db,"t",&consumer)?;
        let delivery = claim_tx(db,"t",&consumer,"live-session")?.unwrap();
        assert_eq!(delivery["wait"]["producer_result"]["report_ref"],"r_aaaaaaaaaaa2");
        assert!(claim_tx(db,"t",&consumer,"live-session")?.is_none());
        Ok(())
    }).unwrap();
}

#[test]
fn dependency_coordinator_restart_reconciles_exact_attempt_before_repair() {
    use cortex_core::channels::{self, Principal};
    use cortex_core::lifecycle::{self, waits::dependency};

    for delivered in [false, true] {
        let (project, store, owner) = setup();
        let (snapshot, first, reservation) = store
            .write(|db| {
                node(db, "t", "consumer", "worker-backend-dev", &["src"], &[])?;
                let mut wait = json!({"wait_id":"restart-wait","task_id":"t","revision":1,
                    "node_id":"consumer","kind":"dependency","status":"parked",
                    "checkpoint":{"needed_result":"Observe the prerequisite"}});
                lifecycle::waits::change_tx(db, &mut wait)?;
                let prompt = dependency::prompt(db, "t", dependency::pending(db, "t")?.unwrap())?;
                let snapshot = prompt["decision_snapshot"].as_str().unwrap();
                // Before issuance a route/admission error cannot spend a turn.
                dependency::unresolved_turn(db, "t", "restart-wait", snapshot, false)?;
                assert_eq!(
                    dependency::pending(db, "t")?.unwrap()["repair"],
                    serde_json::Value::Null
                );
                let principal = || Principal::DependencyHandoff {
                    wait: "restart-wait",
                    snapshot,
                    repair: false,
                };
                let first = channels::issue_tx(db, "t", &owner, principal())?;
                let identity =
                    channels::authenticate(db, &first.channel_id, first.secret(), false)?;
                let reservation = reserve_tx(
                    db,
                    &Reservation {
                        task: "t",
                        connection: "fixture",
                        assignment: None,
                        attempt: &identity.attempt,
                        kind: ReservationKind::Coordinator,
                        connection_limit: 1,
                    },
                )?
                .unwrap();
                assert_eq!(
                    channels::issue_tx(db, "t", &owner, principal())
                        .err()
                        .unwrap()
                        .code(),
                    "dependency_handoff_not_expected"
                );
                if delivered {
                    for _ in 0..2 {
                        event_tx(
                            db,
                            "t",
                            "NATIVE_ATTEMPT_DELIVERY",
                            json!({"attempt":identity.attempt,"first":true}),
                        )?;
                    }
                }
                channels::revoke_tx(db, &first.channel_id)?;
                settle_tx(db, &reservation, ProcessObservation::Unknown)?;
                Ok((snapshot.to_owned(), first.channel_id, reservation))
            })
            .unwrap();
        drop(store);
        let store = project.open();
        store
            .write(|db| {
                assert!(dependency::pending(db, "t")?.is_none());
                db.execute(
                    "UPDATE delegation_provisioning SET status='terminated' WHERE channel_id=?",
                    [&first],
                )?;
                assert!(
                    dependency::pending(db, "t")?.is_none(),
                    "unknown capacity cannot prove settlement"
                );
                settle_tx(db, &reservation, ProcessObservation::ConfirmedExited)?;
                // Service can restart after settlement but before unresolved_turn.
                let pending = dependency::pending(db, "t")?.expect("settled decision can progress");
                assert_eq!(pending["repair"] == true, delivered);
                assert!(claim_ready_tx(db, "t", &owner, "native-host", &Allow)?.is_empty());
                let next = channels::issue_tx(
                    db,
                    "t",
                    &owner,
                    Principal::DependencyHandoff {
                        wait: "restart-wait",
                        snapshot: &snapshot,
                        repair: delivered,
                    },
                )?;
                assert_ne!(next.channel_id, first);
                assert!(
                    dependency::pending(db, "t")?.is_none(),
                    "second notification cannot issue another turn"
                );
                if delivered {
                    let identity =
                        channels::authenticate(db, &next.channel_id, next.secret(), false)?;
                    let reservation = reserve_tx(
                        db,
                        &Reservation {
                            task: "t",
                            connection: "fixture",
                            assignment: None,
                            attempt: &identity.attempt,
                            kind: ReservationKind::Coordinator,
                            connection_limit: 1,
                        },
                    )?
                    .unwrap();
                    channels::revoke_tx(db, &next.channel_id)?;
                    dependency::unresolved_turn(db, "t", "restart-wait", &snapshot, true)?;
                    db.execute(
                        "UPDATE delegation_provisioning SET status='terminated' WHERE channel_id=?",
                        [&next.channel_id],
                    )?;
                    settle_tx(db, &reservation, ProcessObservation::ConfirmedExited)?;
                    assert!(
                        dependency::pending(db, "t")?.is_none(),
                        "cooldown prevents a hot loop"
                    );
                    db.execute(
                        "UPDATE runtime_events SET created_at=datetime('now','-2 minutes')
                    WHERE task_id='t' AND type='DEPENDENCY_COORDINATOR_STARTED'
                      AND json_extract(payload_json,'$.channel_id')=?",
                        [&next.channel_id],
                    )?;
                    // Two turns ended without a decision on this snapshot: the
                    // runtime starts no third identical turn. Its one replan of this
                    // node was already used, so the runtime routes the checkpoint.
                    assert!(
                        dependency::pending(db, "t")?.is_none(),
                        "no third identical coordinator turn"
                    );
                    event_tx(
                        db,
                        "t",
                        "RETURNED_TO_COORDINATOR",
                        json!({"reason":dependency::REPLAN_REASON,"dependency":{"node":"consumer"}}),
                    )?;
                    assert!(dependency::no_progress_tx(db, "t")?);
                    assert_eq!(cortex_core::lifecycle::domain::task_tx(db, "t")?.0, cortex_core::TaskState::WaitingUser);
                    assert!(cortex_core::lifecycle::question_routing::pending(db, "t")?);
                    // Simulate restored execution before checking the new snapshot.
                    db.execute("UPDATE runtime_tasks SET state='EXECUTING' WHERE task_id='t'", [])?;
                }
                event_tx(db, "t", "USER_STEERING", json!({}))?;
                dependency::unresolved_turn(db, "t", "restart-wait", &snapshot, delivered)?;
                let refreshed =
                    dependency::prompt(db, "t", dependency::pending(db, "t")?.unwrap())?;
                assert_ne!(refreshed["decision_snapshot"], snapshot);
                assert_eq!(refreshed["repair"], false);
                node(db, "t", "independent", "worker-backend-dev", &["docs"], &[])?;
                let claims = claim_ready_tx(db, "t", &owner, "native-host", &Allow)?;
                assert_eq!(claims.len(), 1);
                let name: String = db.query_row(
                    "SELECT node_id FROM runtime_nodes WHERE assignment_ref=?",
                    [&claims[0]],
                    |row| row.get(0),
                )?;
                assert_eq!(name, "independent");
                assert!(claim_ready_tx(db, "t", &owner, "native-host", &Allow)?.is_empty());
                Ok(())
            })
            .unwrap();
    }
}

#[test]
fn interrupted_review_upgrade_returns_the_retired_attempt_to_its_coordinator() {
    use cortex_core::lifecycle::{automatic, domain};
    for scenario in [
        "prior",
        "resolved",
        "resolved_bound",
        "current",
        "steering",
        "question",
        "pause",
        "work",
        "wrong_attempt",
    ] {
        let (_project, store, _owner) = setup();
        store.write(|db|{
            node(db,"t","review","worker-code-reviewer",&[],&[])?;
            node(db,"t","delivered","worker-backend-dev",&[],&[])?;
            db.execute("UPDATE runtime_tasks SET state='REVIEWING',revision=2",[])?;
            db.execute("UPDATE runtime_nodes SET revision=2,stage='review' WHERE node_id='review'",[])?;
            db.execute("UPDATE runtime_nodes SET revision=2,status='completed',result_json='{}' WHERE node_id='delivered'",[])?;
            bind(db,"t","review","a","attempt","reviewer")?;
            db.execute("UPDATE delegation_provisioning SET status='terminated',role_id='worker-code-reviewer'",[])?;
            db.execute("UPDATE trusted_channels SET assignment_id='a',revoked_at='now'",[])?;
            db.execute("INSERT INTO trusted_channels(channel_id,secret_hash,task_id,principal_thread_id,role,attempt_id,assignment_id,owner_epoch,issued_at,revoked_at)
                VALUES ('old','older','t','thread','worker','old-attempt','old-assignment',1,'now','now')",[])?;
            event_tx(db,"t","ASSIGNMENT_CREATED",json!({"revision":1,"assignment_ref":"old-assignment"}))?;
            let slot=reserve_tx(db,&Reservation{task:"t",connection:"engine",assignment:Some("a"),
                attempt:"attempt",kind:ReservationKind::Worker,connection_limit:1})?.unwrap();
            assert!(settle_tx(db,&slot,ProcessObservation::ConfirmedExited)?);
            if scenario=="resolved_bound" {
                db.execute("UPDATE runtime_tasks SET plan_json='{}'",[])?;
                event_tx(db,"t","REVIEW_STARTED",json!({"assignment_ref":"a","binding":"checkout","revision_digest":"b".repeat(64)}))?;
            }
            assert!(record_attempt_ending_tx(db,"t","a","attempt","native_service_stopped","runtime_restart",&json!({}))?);
            event_tx(db,"t","TASK_STATE_CHANGED",json!({"previous":"PAUSED","state":"PAUSED","blocker":"native_outside_outcome_unknown"}))?;
            db.execute("INSERT INTO runtime_requests VALUES ('t','r',?,'outside_command','-',?)",
               (if scenario=="current" {"reviewer"} else {"old"},json!({"settled":true,"complete":false,"failure":"outcome_not_recorded","outcome_unknown":true}).to_string()))?;
            assert!(automatic::continue_unsettled_tx(db,"t","native_outside_outcome_unknown")?);
            event_tx(db,"t","NATIVE_RECOVERY_REQUIRED",json!({"reason":"native_outside_outcome_unknown","previous":"REVIEWING","continued":true,"replayed":false}))?;
            let owed=automatic::owed(db,"t")?.unwrap();
            assert_eq!(owed.evidence["strategy"], "reconcile_effects");
            assert_eq!(owed.evidence["switch_coordinator"], false);
            assert_eq!(owed.evidence["unknown_effects"].as_array().unwrap().len(),1);
            match scenario {
                "resolved"|"resolved_bound"=>{db.execute("UPDATE runtime_requests SET result_json=? WHERE request_key='r'",[json!({"settled":true,"complete":true,"exit_code":0}).to_string()])?;}
                "question"=>{db.execute("INSERT INTO pending_questions(id,task_id,dedup_key,text,options_json,status,created_at)
                    VALUES('q','t','q','Confirm?','[]','open','now')",[])?;}
                "pause"=>{db.execute("UPDATE runtime_tasks SET state='PAUSED',blocker='owner_paused'",[])?;}
                "steering"=>{event_tx(db,"t","USER_STEERING",json!({}))?;}
                "work"=>{event_tx(db,"t","ASSIGNMENT_CREATED",json!({"revision":2,"assignment_ref":"new"}))?;}
                "wrong_attempt"=>{db.execute("UPDATE delegation_provisioning SET attempt_id='other'",[])?;}
                _=>{}
            }
            if scenario=="wrong_attempt" {
                assert_eq!(automatic::resume_tx(db,"t",owed.event).unwrap_err().code(),"lost_worker_termination_unconfirmed");
                assert_eq!(domain::task_tx(db,"t")?.0,cortex_core::TaskState::Recovering);
                return Ok(());
            }
            let resumed=automatic::resume_tx(db,"t",owed.event)?;
            if scenario=="resolved_bound" {
                assert!(resumed.is_none());
                let decision=automatic::owed(db,"t")?.expect("coordinator decides the interrupted review");
                assert_eq!(decision.evidence["strategy"],automatic::TECHNICAL_CONSULTATION);
                assert_eq!(decision.evidence["reason"],"runtime_restart");
                assert!(db.query_row("SELECT status='cancelled' AND assignment_ref='a' FROM runtime_nodes WHERE node_id='review'",[],|r|r.get::<_,bool>(0))?);
                return Ok(());
            }
            if matches!(scenario,"pause"|"question") {
                assert!(resumed.is_none());
                assert_eq!(domain::task_tx(db,"t")?.0,if scenario=="pause" {cortex_core::TaskState::Paused} else {cortex_core::TaskState::Recovering});
                return Ok(());
            }
            let evidence=resumed.unwrap();
            assert!(evidence["unknown_effects"].is_null());
            if scenario=="resolved" {assert!(evidence["uncertainty"].is_null());}
            else {assert_eq!(evidence["uncertainty"][0]["request"],"r");}
            assert_eq!(domain::task_tx(db,"t")?,(cortex_core::TaskState::Planning,2));
            if matches!(scenario,"prior"|"resolved"){
                assert_eq!(evidence["worker_ending"]["attempt_id"],"attempt");
                assert_eq!(evidence["worker_ending"]["failure_class"],"runtime_restart");
            }
            assert!(db.query_row("SELECT status='cancelled' AND assignment_ref='a' FROM runtime_nodes WHERE node_id='review'",[],|r|r.get::<_,bool>(0))?);
            assert!(!db.query_row("SELECT EXISTS(SELECT 1 FROM runtime_events WHERE type='ASSIGNMENT_RETRIED')",[],|r|r.get::<_,bool>(0))?);
            assert!(automatic::resume_tx(db,"t",owed.event)?.is_none());
            assert!(db.query_row("SELECT status='completed' AND result_json='{}' FROM runtime_nodes WHERE revision=2 AND node_id='delivered'",[],|r|r.get::<_,bool>(0))?);
            Ok(())
        }).unwrap();
    }
}

use super::*;
use cortex_core::{lifecycle::waits, OpenMode, ProjectKey, Store, StoreChannel};
use rusqlite::Transaction;
use std::os::unix::fs::DirBuilderExt;

fn fixture(test: impl FnOnce(&Transaction<'_>) -> CoreResult<()>) {
    let path =
        std::env::temp_dir().join(format!("restart-question-{}", crate::identity().unwrap()));
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&path)
        .unwrap();
    let store = Store::open(
        ProjectKey::new(&path, StoreChannel::Dev).unwrap(),
        OpenMode::Initialize,
    )
    .unwrap();
    lifecycle::TaskMachine::new(&store)
        .create("t", "Work", "owner")
        .unwrap();
    let result = store.write(|db| {
        db.execute(
            "UPDATE runtime_tasks SET state='EXECUTING',revision=1 WHERE task_id='t'",
            [],
        )?;
        bind(db, "work", "old")?;
        test(db)
    });
    drop(store);
    std::fs::remove_dir_all(path).unwrap();
    result.unwrap();
}

fn bind(db: &Transaction<'_>, node: &str, a: &str) -> CoreResult<()> {
    db.execute("INSERT INTO runtime_nodes VALUES ('t',1,?,'worker-backend-dev','Work','[]','[]','execution','running',?,NULL)
        ON CONFLICT(task_id,revision,node_id) DO UPDATE SET status='running',assignment_ref=excluded.assignment_ref", (node,a))?;
    db.execute("INSERT INTO delegation_provisioning(idempotency_key,task_id,attempt_id,role_id,step,status,channel_id,engine_session_ref,owner_epoch,created_at,updated_at)
        VALUES (?1,'t','attempt-'||?1,'worker-backend-dev','ready','ready','c-'||?1,'s-'||?1,1,'now','now')", [a])?;
    db.execute("INSERT INTO trusted_channels(channel_id,secret_hash,task_id,principal_thread_id,role,assignment_id,attempt_id,owner_epoch,issued_at)
        VALUES ('c-'||?1,'fixture','t','thread','worker',?1,'attempt-'||?1,1,'now')",[a])?;
    Ok(())
}

fn orphan(db: &Transaction<'_>, count: usize) -> CoreResult<(Vec<waits::QuestionForm>, Value)> {
    let forms: Vec<_> = (0..count)
        .map(|i| waits::QuestionForm {
            question: format!("Choose output {i}?"),
            description: None,
            options: vec![json!("Detailed"), json!("Brief")],
        })
        .collect();
    let request = waits::request_tx_bound(db, "t", "c-old", "ask", &forms)?;
    let mut w = waits::current_tx(db, "t", "old")?.unwrap();
    w["continuation_required"] = json!(true);
    w["reason"] = json!("native_session_lost");
    w["status"] = json!("orphaned");
    waits::change_tx(db, &mut w)?;
    db.execute(
        "UPDATE trusted_channels SET revoked_at='boot' WHERE task_id='t'",
        [],
    )?;
    db.execute(
        "UPDATE delegation_provisioning SET status='terminated' WHERE task_id='t'",
        [],
    )?;
    Ok((forms, request))
}

fn retries(db: &Transaction<'_>, a: &str) -> CoreResult<i64> {
    Ok(db.query_row(
        "SELECT count(*) FROM runtime_events WHERE task_id='t' AND type='ASSIGNMENT_RETRIED'
        AND json_extract(payload_json,'$.previous_assignment')=?",
        [a],
        |r| r.get(0),
    )?)
}

fn losses(db: &Transaction<'_>, assignment: &str) -> CoreResult<i64> {
    Ok(db.query_row(
        "SELECT count(*) FROM runtime_events e JOIN runtime_nodes n ON n.task_id=e.task_id
           AND n.assignment_ref=json_extract(e.payload_json,'$.assignment_ref')
         WHERE e.task_id='t' AND n.assignment_ref=? AND n.status='failed'
           AND e.type='WORKER_FAILED'
           AND json_extract(e.payload_json,'$.reason')='worker_attempt_lost'
           AND json_extract(e.payload_json,'$.coordinator_recovery')=1",
        [assignment],
        |r| r.get(0),
    )?)
}

#[test]
fn restart_question_waits_for_every_answer_then_rebinds_once() {
    for count in [1, 2] {
        fixture(|db| {
            bind(db, "sibling", "other")?;
            let (forms, request) = orphan(db, count)?;
            for item in request["questions"].as_array().unwrap() {
                assert!(matches!(
                    retry_stopped_workers(db, "t")?,
                    RetryBatch::Active {
                        preserved_wait: true,
                        ..
                    }
                ));
                assert_eq!(retries(db, "old")?, 0);
                assert_eq!(retries(db, "other")?, 0);
                assert_eq!(losses(db, "other")?, 1);
                assert_eq!(losses(db, "old")?, 0);
                assert!(waits::answer_selected_tx(
                    db,
                    "t",
                    item["question_id"].as_str().unwrap(),
                    "Brief",
                    "text",
                    Some("owner"),
                    Some(1)
                )?);
            }
            retry_stopped_workers(db, "t")?;
            assert_eq!(retries(db, "old")?, 1);
            bind(db, "work", "new")?;
            let rebound = waits::request_tx_bound(db, "t", "c-new", "repeat", &forms)?;
            assert_eq!(rebound["wait_id"], request["wait_id"]);
            let claim = waits::claim_tx(db, "t", "new", "s-new")?.unwrap();
            if count == 1 {
                assert_eq!(claim["answer"], "Brief");
            } else {
                assert_eq!(claim["answer"].as_array().unwrap().len(), count);
                assert!(claim["answer"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .all(|v| v["answer"] == "Brief"));
            }
            assert!(waits::claim_tx(db, "t", "new", "s-new")?.is_none());
            Ok(())
        });
    }
}

#[test]
fn restart_question_batch_and_command_survive_reopen_in_either_order() -> CoreResult<()> {
    struct Scratch(std::path::PathBuf);
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    for answer_first in [true, false] {
        let path = std::env::temp_dir().join(format!("restart-batch-{}", crate::identity()?));
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&path)
            .unwrap();
        let scratch = Scratch(path);
        let key = ProjectKey::new(&scratch.0, StoreChannel::Dev)?;
        let open = || Store::open(key.clone(), OpenMode::Initialize);
        let store = open()?;
        let owner = lifecycle::TaskMachine::new(&store).create("t", "Work", "owner")?;
        let (forms, request) = store.write(|db| {
            db.execute("UPDATE runtime_tasks SET state='EXECUTING',revision=1 WHERE task_id='t'", [])?;
            bind(db, "work", "old")?;
            db.execute("INSERT INTO runtime_nodes VALUES
                ('t',1,'sibling','worker-explorer','Other','[]','[]','execution','completed','other',?)",
                [json!({"summary":"retained"}).to_string()])?;
            db.execute("INSERT INTO runtime_requests VALUES ('t','action','c-old','outside_command','digest',?)",
                [json!({"tool_call_ref":"cmd","complete":false,"settled":false}).to_string()])?;
            let (forms, request) = orphan(db, 2)?;
            scheduler::retry::record_attempt_ending_tx(
                db, "t", "old", "attempt-old", "native_service_stopped", "runtime_restart",
                &json!({"origin":"service_stop"}),
            )?;
            assert!(waits::answer_selected_tx(
                db, "t", request["questions"][0]["question_id"].as_str().unwrap(),
                "Detailed", "text", Some("owner"), Some(0),
            )?);
            Ok((forms, request))
        })?;
        drop(store);

        let store = open()?;
        let advance = |db: &Transaction<'_>| {
            retry_stopped_workers(db, "t")?;
            claim_ready(db, "t", &owner, WorkspaceScheduling(false))
        };
        let second = request["questions"][1]["question_id"].as_str().unwrap();
        store.write(|db| {
            assert!(advance(db)?.is_empty());
            assert_eq!(
                db.query_row(
                    "SELECT status FROM pending_questions WHERE id=?",
                    [second],
                    |r| r.get::<_, String>(0)
                )?,
                "open"
            );
            Ok(())
        })?;
        for answer in [answer_first, !answer_first] {
            // Commit the observation separately so a refused retry cannot roll it back.
            store.write(|db| {
                if answer {
                    assert!(waits::answer_selected_tx(
                        db, "t", second, "Brief", "text", Some("owner"), Some(1),
                    )?);
                } else {
                    assert_eq!(db.execute("UPDATE runtime_requests SET result_json=?
                        WHERE task_id='t' AND actor='c-old' AND request_key='action'",
                        [json!({"tool_call_ref":"cmd","complete":true,"settled":true,"exit_code":1}).to_string()])?, 1);
                }
                Ok(())
            })?;
            if answer == answer_first {
                if answer {
                    assert!(matches!(
                        store.write(advance),
                        Err(CoreError::Refused("lost_worker_action_outcome_unknown"))
                    ));
                } else {
                    assert!(store.write(advance)?.is_empty());
                }
            }
        }
        let replacement = store.write(|db| {
            assert_eq!(retries(db, "old")?, 0);
            let claimed = advance(db)?;
            assert_eq!(claimed.len(), 1);
            assert_ne!(claimed[0], "old");
            Ok(claimed.into_iter().next().unwrap())
        })?;
        drop(store);

        // The claim was committed before a replacement session was provisioned.
        let store = open()?;
        store.write(|db| {
            assert!(advance(db)?.is_empty());
            assert_eq!(retries(db, "old")?, 1);
            assert_eq!(retries(db, "other")?, 0);
            assert_eq!(
                db.query_row(
                    "SELECT result_json FROM runtime_nodes
                WHERE node_id='sibling' AND status='completed' AND assignment_ref='other'",
                    [],
                    |r| r.get::<_, String>(0)
                )?,
                json!({"summary":"retained"}).to_string()
            );
            assert_eq!(
                db.query_row(
                    "SELECT assignment_ref FROM runtime_nodes
                WHERE node_id='work' AND status='running'",
                    [],
                    |r| r.get::<_, String>(0)
                )?,
                replacement
            );
            bind(db, "work", &replacement)?;
            let rebound =
                waits::request_tx_bound(db, "t", &format!("c-{replacement}"), "repeat", &forms)?;
            assert_eq!(rebound["wait_id"], request["wait_id"]);
            let session = format!("s-{replacement}");
            let claim = waits::claim_tx(db, "t", &replacement, &session)?.unwrap();
            let answers = claim["answer"].as_array().unwrap();
            assert_eq!(answers.len(), 2);
            for (index, label) in ["Detailed", "Brief"].iter().enumerate() {
                assert_eq!(
                    answers[index]["question_id"],
                    request["questions"][index]["question_id"]
                );
                assert_eq!(answers[index]["answer"], *label);
            }
            assert!(waits::claim_tx(db, "t", &replacement, &session)?.is_none());
            Ok(())
        })?;
    }
    Ok(())
}

#[test]
fn visual_failure_distinguishes_blocked_dependents_from_delayed_siblings() {
    fixture(|db| {
        db.execute(
            "UPDATE delegation_provisioning SET status='terminated' WHERE idempotency_key='old'",
            [],
        )?;
        db.execute(r#"INSERT INTO runtime_nodes VALUES
            ('t',1,'child','worker-explorer','Child','["work"]','[]','execution','pending',NULL,NULL)"#, [])?;
        let fail = || {
            scheduler::retry::fail_parallel_claim_tx(
                db,
                "t",
                1,
                "old",
                crate::native_visual_evidence::BUDGET,
            )
        };
        assert!(!fail()?);
        db.execute(
            "INSERT INTO runtime_nodes VALUES
            ('t',1,'later','worker-explorer','Later','[]','[]','execution','pending',NULL,NULL)",
            [],
        )?;
        let due = scheduler::policy::NativePolicy::default().now_seconds + 60.0;
        lifecycle::event_tx(
            db,
            "t",
            "ASSIGNMENT_RETRIED",
            json!({
                "revision":1,"node":"later","retry_not_before":due
            }),
        )?;
        assert!(fail()?);
        assert!(!fail()?);
        assert_eq!(
            scheduler::policy::ready_retry_deadline_tx(db, "t", 1, "execution", due - 1.0)?,
            Some(due)
        );
        Ok(())
    });
}

#[test]
fn exhausted_worker_closes_only_its_settled_attempt() {
    fixture(|db| {
        bind(db, "sibling", "other")?;
        db.execute(
            "UPDATE delegation_provisioning SET status='terminated' WHERE idempotency_key='old'",
            [],
        )?;
        scheduler::retry::record_attempt_ending_tx(
            db,
            "t",
            "old",
            "attempt-old",
            "native_turn_degenerate",
            "degenerate_turn",
            &json!({}),
        )?;
        for i in 0..scheduler::retry::ORDINARY_RETRY_CAP {
            lifecycle::event_tx(
                db,
                "t",
                "ASSIGNMENT_RETRIED",
                json!({
                    "revision":1,"node":"work","previous_assignment":format!("prior-{i}")
                }),
            )?;
        }
        db.execute("INSERT INTO runtime_requests VALUES ('t','pending','c-old','command_run','digest','{}')", [])?;
        assert!(!scheduler::retry::fail_parallel_claim_tx(
            db,
            "t",
            1,
            "old",
            "worker_retry_limit"
        )?);
        assert!(!scheduler::retry::fail_parallel_claim_tx(
            db,
            "t",
            1,
            "other",
            "visual_evidence_unavailable"
        )?);
        db.execute("UPDATE runtime_requests SET result_json='{\"complete\":true}' WHERE request_key='pending'", [])?;
        assert!(!scheduler::retry::fail_parallel_claim_tx(
            db,
            "t",
            1,
            "old",
            "native_host_closed"
        )?);
        assert!(!scheduler::retry::fail_parallel_claim_tx(
            db,
            "t",
            2,
            "old",
            "visual_evidence_unavailable"
        )?);
        retry_stopped_workers(db, "t")?;
        retry_stopped_workers(db, "t")?;
        assert_eq!(db.query_row("SELECT count(*) FROM runtime_nodes WHERE assignment_ref='old' AND status='failed' AND result_json IS NULL",[],|r|r.get::<_,i64>(0))?,1);
        assert_eq!(losses(db, "old")?, 1);
        assert_eq!(retries(db, "old")?, 0);
        assert_eq!(db.query_row("SELECT count(*) FROM runtime_nodes n JOIN trusted_channels c ON c.assignment_id=n.assignment_ref
             WHERE n.assignment_ref='other' AND n.status='running' AND c.revoked_at IS NULL",[],|r|r.get::<_,i64>(0))?,1);
        Ok(())
    });
}

#[test]
fn worker_failure_drains_independent_ready_and_delayed_nodes() {
    let path = std::env::temp_dir().join(format!("worker-drain-{}", crate::identity().unwrap()));
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&path)
        .unwrap();
    let host = NativeHost::open(ProjectKey::new(&path, StoreChannel::Dev).unwrap()).unwrap();
    let deadline = scheduler::policy::NativePolicy::default().now_seconds + 300.0;
    let owner = host.executor.publication(move |store| {
        let owner = lifecycle::TaskMachine::new(store).create("t", "Work", "owner")?;
        store.write(|db| {
            db.execute("UPDATE runtime_tasks SET state='EXECUTING',revision=1 WHERE task_id='t'", [])?;
            db.execute_batch(r#"INSERT INTO runtime_nodes VALUES
                ('t',1,'failed','worker-backend-dev','Failed','[]','[]','execution','failed','a','{"blocker":{"kind":"tool_unavailable","detail":"Check failed."}}'),
                ('t',1,'child','worker-explorer','Child','["failed"]','[]','execution','pending',NULL,NULL),
                ('t',1,'ready','worker-explorer','Ready','[]','[]','execution','pending',NULL,NULL),
                ('t',1,'later','worker-explorer','Later','[]','[]','execution','pending',NULL,NULL);"#)?;
            lifecycle::event_tx(db, "t", "ASSIGNMENT_RETRIED", json!({
                "revision":1,"node":"later","retry_not_before":deadline
            }))?;
            Ok(())
        })?;
        Ok(owner)
    }).unwrap().blocking_recv().unwrap().unwrap();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let step = runtime
        .block_on(host.advance("t".into(), owner.clone()))
        .unwrap();
    assert_eq!(step["state"], "EXECUTING");
    assert_eq!(step["assignments"].as_array().unwrap().len(), 1);
    assert_eq!(step["assignments"][0]["node"], "ready");
    host.executor.write(|db| {
        db.execute("UPDATE runtime_nodes SET status='completed',result_json='{}' WHERE node_id='ready'", [])?;
        Ok(())
    }).unwrap().blocking_recv().unwrap().unwrap();
    let step = runtime.block_on(host.advance("t".into(), owner)).unwrap();
    assert_eq!(step["state"], "EXECUTING");
    assert_eq!(step["assignments"], json!([]));
    assert_eq!(step["retryNotBefore"], json!(deadline));
    host.executor.read(|db| {
        assert_eq!(db.query_row("SELECT count(*) FROM runtime_nodes WHERE status='pending' AND node_id IN ('later','child')", [], |r|r.get::<_,i64>(0))?, 2);
        Ok(())
    }).unwrap().blocking_recv().unwrap().unwrap();
    drop(host);
    std::fs::remove_dir_all(path).unwrap();
}

#[test]
fn restart_question_survives_a_failed_sibling_until_the_replacement_can_run() {
    let path = std::env::temp_dir().join(format!("restart-driver-{}", crate::identity().unwrap()));
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&path)
        .unwrap();
    let host = NativeHost::open(ProjectKey::new(&path, StoreChannel::Dev).unwrap()).unwrap();
    let (owner, question) = host.executor.publication(|store| {
        let owner = lifecycle::TaskMachine::new(store).create("t", "Work", "owner")?;
        store.write(|db| {
            db.execute("UPDATE runtime_tasks SET state='EXECUTING',revision=1 WHERE task_id='t'", [])?;
            bind(db,"work","old")?;
            let (_,request)=orphan(db,1)?;
            scheduler::retry::record_attempt_ending_tx(db,"t","old","attempt-old","native_service_stopped","runtime_restart",&json!({"origin":"service_stop"}))?;
            db.execute("INSERT INTO runtime_nodes VALUES ('t',1,'failed','worker-backend-dev','Other','[]','[]','execution','failed','other',?)",
                [json!({"blocker":{"kind":"tool_unavailable","detail":"Check failed."}}).to_string()])?;
            Ok((owner, request["question_id"].as_str().unwrap().to_owned()))
        })
    }).unwrap().blocking_recv().unwrap().unwrap();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let waiting = runtime
        .block_on(host.advance("t".into(), owner.clone()))
        .unwrap();
    assert_eq!(waiting["state"], "EXECUTING");
    assert_eq!(waiting["preservedWait"], true);
    assert_eq!(waiting["assignments"], json!([]));
    host.executor
        .write(move |db| {
            assert!(waits::answer_selected_tx(
                db,
                "t",
                &question,
                "Brief",
                "text",
                Some("owner"),
                Some(1)
            )?);
            Ok(())
        })
        .unwrap()
        .blocking_recv()
        .unwrap()
        .unwrap();
    let step = runtime.block_on(host.advance("t".into(), owner)).unwrap();
    drop(host);
    std::fs::remove_dir_all(path).unwrap();
    assert_eq!(step["state"], "EXECUTING");
    assert_eq!(step["assignments"][0]["node"], "work");
    assert_ne!(step["assignments"][0]["assignment_ref"], "old");
}

#[test]
fn restart_question_stale_or_nonquestion_wait_does_not_hold_retry() {
    for case in [
        "epoch",
        "revision",
        "attempt",
        "channel",
        "session",
        "cancelled",
        "command",
    ] {
        fixture(|db| {
            orphan(db, 1)?;
            let mut w = waits::projection_tx(db, "t")?.pop().unwrap();
            match case {
                "epoch" => w["owner_epoch"] = json!(2),
                "revision" => w["revision"] = json!(2),
                "attempt" => w["attempt_id"] = json!("stale"),
                "channel" => w["channel_id"] = json!("stale"),
                "session" => w["engine_session_ref"] = json!("stale"),
                "cancelled" => {
                    db.execute(
                        "UPDATE pending_questions SET status='cancelled' WHERE task_id='t'",
                        [],
                    )?;
                }
                "command" => {
                    w["kind"] = json!("command");
                    w["tool_call_ref"] = json!("command-ref");
                }
                _ => unreachable!(),
            }
            waits::change_tx(db, &mut w)?;
            assert!(
                matches!(
                    retry_stopped_workers(db, "t")?,
                    RetryBatch::Active {
                        preserved_wait: false,
                        restart_question: false,
                    }
                ),
                "{case}"
            );
            assert_eq!(retries(db, "old")?, 0, "{case}");
            assert_eq!(losses(db, "old")?, 1, "{case}");
            Ok(())
        });
    }
}

#[test]
fn restart_question_answer_does_not_clear_an_unknown_command_effect() {
    fixture(|db| {
        let (_, request) = orphan(db, 1)?;
        scheduler::retry::record_attempt_ending_tx(
            db,
            "t",
            "old",
            "attempt-old",
            "native_service_stopped",
            "runtime_restart",
            &json!({"origin":"service_stop"}),
        )?;
        db.execute("INSERT INTO runtime_requests VALUES ('t','action','c-old','outside_command','digest',?)",
            [json!({"complete":false,"settled":true,"outcome":"unknown","settled_by":"runtime_reverify"}).to_string()])?;
        assert!(matches!(
            retry_stopped_workers(db, "t")?,
            RetryBatch::Active {
                preserved_wait: true,
                restart_question: true
            }
        ));
        assert!(waits::answer_selected_tx(
            db,
            "t",
            request["question_id"].as_str().unwrap(),
            "Brief",
            "text",
            Some("owner"),
            Some(1)
        )?);
        for uncertain in [
            json!({"complete":false,"settled":true,"outcome":"unknown","settled_by":"runtime_reverify"}),
            json!({"complete":true,"outcome_unknown":true}),
            json!({"status":"complete","outcome":"unknown","settled":true}),
            json!({"complete":true,"reply":{"structuredContent":{"failure":"command_outcome_unknown"}}}),
        ] {
            db.execute("UPDATE runtime_requests SET result_json=? WHERE task_id='t' AND request_key='action'",
                [uncertain.to_string()])?;
            assert!(matches!(
                retry_stopped_workers(db, "t"),
                Err(CoreError::Refused("lost_worker_action_outcome_unknown"))
            ));
            assert_eq!(retries(db, "old")?, 0);
        }
        db.execute(
            "UPDATE runtime_requests SET result_json=? WHERE task_id='t' AND request_key='action'",
            [json!({"complete":true,"exit_code":1}).to_string()],
        )?;
        assert!(matches!(
            retry_stopped_workers(db, "t")?,
            RetryBatch::Active {
                preserved_wait: false,
                restart_question: true
            }
        ));
        assert_eq!(retries(db, "old")?, 1);
        retry_stopped_workers(db, "t")?;
        assert_eq!(retries(db, "old")?, 1);
        Ok(())
    });
}

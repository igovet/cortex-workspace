//! Pipelined review: per-node independent reviews while siblings execute, and the
//! integration review that retains their approvals.
mod support;

use cortex_core::{
    lifecycle::{
        completion::{self, EvidenceSnapshot},
        event_tx, node_review, outcome_review, plan, reconciliation, TaskMachine,
    },
    store::documents::{Publication, Publisher},
    CoreResult, Store,
};
use rusqlite::Transaction;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, fs, os::unix::fs::PermissionsExt, path::Path};
use support::Project;

const TASK: &str = "pipelined-review";

fn accept_plan(store: &Store, nodes: &[&str]) {
    accept_with_policy(store, nodes, Some(json!({"intermediate":true})))
}

fn accept_with_policy(store: &Store, nodes: &[&str], policy: Option<Value>) {
    TaskMachine::new(store)
        .create(
            TASK,
            "Change several files and review them while working",
            "owner",
        )
        .unwrap();
    let tasks: Vec<_> = nodes
        .iter()
        .map(|id| {
            json!({"id":id,"role":"backend-dev","objective":format!("Write {id}.txt"),
                "dependencies":[],"scope":[format!("{id}.txt")]})
        })
        .collect();
    let mut plan = support::with_goal(
        &json!({"tasks":tasks,"verification":[["/usr/bin/grep","-q","body","a.txt"]]}),
    );
    if let Some(policy) = policy {
        plan["review_policy"] = policy;
    }
    store
        .write(|db| {
            event_tx(
                db,
                TASK,
                "USER_STEERING",
                json!({"text":"Change files","request":"r"}),
            )?;
            db.execute(
                "UPDATE runtime_tasks SET state='PLANNING' WHERE task_id=?",
                [TASK],
            )?;
            plan::accept_routed_tx(db, TASK, "coordinator", "initial-plan", &plan, &json!([]))?;
            Ok(())
        })
        .unwrap();
}

fn observe(root: &Path, nodes: &[&str]) -> (EvidenceSnapshot, BTreeMap<String, String>) {
    let mut snapshot = EvidenceSnapshot::default();
    let mut hashes = BTreeMap::new();
    let mut all = Sha256::new();
    for id in nodes {
        let name = format!("{id}.txt");
        let path = root.join(&name);
        let Ok(bytes) = fs::read(&path) else { continue };
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        let hash = format!("{:x}", Sha256::digest(&bytes));
        all.update(&bytes);
        snapshot
            .task_files
            .insert(name.clone(), format!("file:{mode:o}:{hash}"));
        hashes.insert(name, hash);
    }
    snapshot.project_digest = Some(format!("{:x}", all.finalize()));
    (snapshot, hashes)
}

fn bind_attempt(db: &Transaction<'_>, node: &str, assignment: &str, role: &str) -> CoreResult<()> {
    let attempt = format!("attempt-{assignment}");
    let channel = format!("channel-{assignment}");
    assert_eq!(
        db.execute(
            "UPDATE runtime_nodes SET status='running',assignment_ref=?
         WHERE task_id=? AND node_id=? AND status='pending'",
            (assignment, TASK, node),
        )?,
        1,
        "expected pending node {node}"
    );
    db.execute(
        "INSERT INTO delegation_provisioning
         (idempotency_key,task_id,attempt_id,role_id,step,status,channel_id,engine_session_ref,owner_epoch,created_at,updated_at)
         VALUES (?,?,?,?,'ready','ready',?,?,1,'now','now')",
        (assignment, TASK, &attempt, role, &channel, format!("session-{assignment}")),
    )?;
    db.execute(
        "INSERT INTO trusted_channels
         (channel_id,secret_hash,task_id,principal_thread_id,role,assignment_id,attempt_id,owner_epoch,issued_at)
         VALUES (?,'fixture',?,'thread','worker',?,?,1,'now')",
        (&channel, TASK, assignment, &attempt),
    )?;
    let model = if role == "worker-code-reviewer" {
        "reviewer"
    } else {
        "executor"
    };
    event_tx(
        db,
        TASK,
        "ASSIGNMENT_CREATED",
        json!({
            "node":node,"assignment_ref":assignment,"revision":1,
        }),
    )?;
    event_tx(
        db,
        TASK,
        "NATIVE_ROUTE_SELECTED",
        json!({
            "assignment_ref": assignment, "node": node, "revision": 1,
            "route_engine": "fixture", "model": model, "decision": {},
        }),
    )?;
    Ok(())
}

fn submit_result(
    store: &Store,
    assignment: &str,
    snapshot: &mut EvidenceSnapshot,
    mut result: Value,
) -> String {
    let channel = format!("channel-{assignment}");
    let summary = result["summary"].as_str().unwrap();
    let publisher = Publisher::new(store);
    let draft = publisher
        .create_draft(TASK, &channel, "general", "write-report")
        .unwrap();
    publisher
        .write_draft(
            TASK,
            &channel,
            &draft.draft_id,
            &format!("Cortex draft ID: `{}`\n\n{summary}", draft.draft_id),
        )
        .unwrap();
    let report = publisher
        .publish(
            TASK,
            &channel,
            &draft.draft_id,
            "publish-report",
            Publication {
                title: "Issue delivery evidence",
                summary,
                author: "worker",
                source_revision: 0,
                artifacts: json!([]),
            },
        )
        .unwrap();
    snapshot
        .artifacts
        .insert(report.report_id.clone(), report.sha256);
    result["report_ref"] = json!(report.report_id);
    store.write(|db| {
        db.execute(
            "INSERT INTO task_events(task_id,event_type,assignment_ref,dedup_key,payload_json,origin,created_at)
             VALUES (?,'worker_result',?,?,?,'runtime','now')",
            (TASK, assignment, format!("result:{assignment}"), json!({"report_ref":report.report_id}).to_string()),
        )?;
        completion::record_result_tx(db, TASK, assignment, &result, snapshot)?;
        db.execute("UPDATE delegation_provisioning SET status='terminated' WHERE idempotency_key=?", [assignment])?;
        db.execute("UPDATE trusted_channels SET revoked_at='now' WHERE channel_id=?", [&channel])?;
        db.execute(
            "INSERT INTO capacity_reservations VALUES (?,'fixture',?,?,?,'worker','released','now','now','process_exited')",
            (format!("capacity-{assignment}"), TASK, assignment, format!("attempt-{assignment}")),
        )?;
        event_tx(db, TASK, "WORKER_RELEASED", json!({"assignment_ref":assignment}))?;
        Ok(())
    }).unwrap();
    report.report_id
}

fn start_nodes(store: &Store, root: &Path, nodes: &[&str]) {
    store
        .write(|db| completion::execution_baseline_tx(db, TASK, &observe(root, nodes).0))
        .unwrap();
    for node in nodes {
        let assignment = format!("exec-{node}");
        store
            .write(|db| bind_attempt(db, node, &assignment, "worker-backend-dev"))
            .unwrap();
        fs::write(root.join(format!("{node}.txt")), format!("{node} body\n")).unwrap();
        store
            .write(|db| {
                event_tx(
                    db,
                    TASK,
                    "NATIVE_PROJECT_WRITTEN",
                    json!({"channel_id":format!("channel-{assignment}"),"path":format!("{node}.txt")}),
                )?;
                Ok(())
            })
            .unwrap();
    }
}

fn finish(store: &Store, root: &Path, nodes: &[&str], node: &str) -> EvidenceSnapshot {
    let mut snapshot = observe(root, nodes).0;
    submit_result(
        store,
        &format!("exec-{node}"),
        &mut snapshot,
        json!({"summary":format!("Wrote {node}.txt"),"checks":[]}),
    );
    snapshot
}

fn queued_reviews(store: &Store) -> Vec<String> {
    store
        .read(|db| {
            let mut statement = db.prepare(
                "SELECT json_extract(payload_json,'$.producer_node') FROM runtime_events
                 WHERE task_id=? AND type='NODE_REVIEW_QUEUED' ORDER BY id",
            )?;
            let rows = statement.query_map([TASK], |row| row.get::<_, String>(0))?;
            Ok(rows.collect::<Result<Vec<_>, _>>()?)
        })
        .unwrap()
}

fn state(store: &Store) -> String {
    store
        .read(|db| {
            Ok(db.query_row(
                "SELECT state FROM runtime_tasks WHERE task_id=?",
                [TASK],
                |r| r.get(0),
            )?)
        })
        .unwrap()
}

fn node_status(store: &Store, node: &str) -> String {
    store
        .read(|db| {
            Ok(db.query_row(
                "SELECT status FROM runtime_nodes WHERE task_id=? AND node_id=? AND stage='execution'",
                (TASK, node),
                |r| r.get(0),
            )?)
        })
        .unwrap()
}

fn count(store: &Store, kind: &str) -> i64 {
    store
        .read(|db| {
            Ok(db.query_row(
                "SELECT count(*) FROM runtime_events WHERE task_id=? AND type=?",
                (TASK, kind),
                |r| r.get(0),
            )?)
        })
        .unwrap()
}

/// Run the queued review of `producer` to its verdict; returns the review node.
fn review_node(
    store: &Store,
    root: &Path,
    nodes: &[&str],
    producer: &str,
    round: usize,
    result: Value,
) -> String {
    let (mut snapshot, hashes) = observe(root, nodes);
    let assignment = format!("node-review-{producer}-{round}");
    let review = store
        .write(|db| {
            outcome_review::queue_tx(db, TASK)?;
            let review: String = db.query_row(
                "SELECT json_extract(payload_json,'$.node') FROM runtime_events WHERE task_id=?
                 AND type='NODE_REVIEW_QUEUED' AND json_extract(payload_json,'$.producer_node')=?
                 ORDER BY id DESC LIMIT 1",
                (TASK, producer),
                |r| r.get(0),
            )?;
            bind_attempt(db, &review, &assignment, "worker-code-reviewer")?;
            let packet = outcome_review::packet(db, TASK, &review, &hashes)?.unwrap();
            assert_eq!(packet["review_binding"]["paths"], json!([format!("{producer}.txt")]));
            event_tx(
                db,
                TASK,
                "REVIEW_PACKET",
                json!({"assignment_ref":assignment,"node":review,"packet":packet,
                    "binding":packet["review_binding"]}),
            )?;
            completion::start_review_tx(db, TASK, &assignment, &snapshot)?;
            let path = format!("{producer}.txt");
            db.execute(
                "INSERT INTO runtime_requests VALUES (?, ?, ?, 'native_file_read', 'fixture-read', ?)",
                (
                    TASK,
                    format!("file-read:{:x}", Sha256::digest(path.as_bytes())),
                    format!("channel-{assignment}"),
                    json!({"sha256":hashes[&path],"complete":true,"content":"text"}).to_string(),
                ),
            )?;
            Ok(review)
        })
        .unwrap();
    submit_result(store, &assignment, &mut snapshot, result);
    review
}

fn approve(producer: &str) -> Value {
    json!({"summary":format!("{producer} is sound"),"verdict":"APPROVE","checks":[]})
}

fn begin_final(store: &Store, snapshot: &EvidenceSnapshot) -> String {
    store
        .write(|db| {
            completion::add_review_tx(db, TASK, snapshot)?;
            bind_attempt(db, "_review_1", "final-review", "worker-code-reviewer")?;
            Ok(())
        })
        .unwrap();
    "_review_1".into()
}

fn final_packet(store: &Store, hashes: &BTreeMap<String, String>) -> Value {
    store
        .read(|db| {
            Ok(reconciliation::review_packet_tx(
                db,
                TASK,
                "_review_1",
                None,
                None,
                hashes,
            )?)
        })
        .unwrap()
}

#[test]
fn upgraded_node_review_does_not_dispatch_twice_for_one_execution() {
    for (running, parallel, already_queued) in [
        (false, true, false),
        (true, true, false),
        (false, false, false),
        (false, false, true),
        (true, true, true),
    ] {
        let project = Project::new();
        let store = project.open();
        let nodes = ["a", "b"];
        accept_plan(&store, &nodes);
        start_nodes(&store, &project.0, &nodes);
        finish(&store, &project.0, &nodes, "a");
        store.write(|db| {
            if already_queued {
                outcome_review::queue_tx(db, TASK)?;
            }
            let event: i64 = db.query_row(
                "SELECT id FROM runtime_events WHERE task_id=? AND type='WORKER_COMPLETED'",
                [TASK], |row| row.get(0))?;
            // Before the upgrade, a shared listing also bound b's file.
            let old = "_node_review_legacy";
            let paths = json!(["a.txt", "b.txt"]);
            db.execute(
                "INSERT INTO runtime_nodes VALUES (?,1,?,'worker-code-reviewer','Review a',
                  '[\"a\"]',?,'outcome_review','pending',NULL,NULL)",
                (TASK, old, paths.to_string()))?;
            event_tx(db, TASK, node_review::QUEUED, json!({
                "revision":1,"node":old,"node_review":true,"producer_node":"a",
                "execution_event":event,"source_event":event,"execution_assignment":"exec-a",
                "paths":paths
            }))?;
            if running {
                bind_attempt(db, old, "existing-review", "worker-code-reviewer")?;
            }
            if !parallel {
                db.execute("UPDATE runtime_nodes SET status='failed' WHERE task_id=? AND node_id='b'", [TASK])?;
            }
            for _ in 0..2 {
                outcome_review::queue_tx(db, TASK)?;
            }
            let (owner, epoch) = db.query_row(
                "SELECT owner_ref,epoch FROM task_owners WHERE task_id=?", [TASK],
                |row| Ok((row.get(0)?,row.get(1)?)))?;
            let owner = cortex_core::ownership::OwnerEpoch { owner, epoch };
            let claimed = cortex_core::scheduler::claim_ready_tx(
                db, TASK, &owner, "fixture", &cortex_core::scheduler::policy::NativePolicy::default())?;
            assert_eq!(claimed.len(), usize::from((parallel || already_queued) && !running));
            let active: Vec<(String, String)> = db.prepare(
                "SELECT node_id,scope_json FROM runtime_nodes WHERE task_id=? AND stage='outcome_review'")?
                .query_map([TASK], |row| Ok((row.get(0)?,row.get(1)?)))?
                .collect::<Result<_,_>>()?;
            if running {
                assert_eq!(active, vec![(old.to_owned(), paths.to_string())]);
            } else if parallel || already_queued {
                assert_eq!(active.len(), 1);
                assert_eq!(active[0].1, json!(["a.txt"]).to_string());
            } else {
                assert!(active.is_empty(), "final review covers the last finished producer");
            }
            Ok(())
        }).unwrap();
        assert_eq!(
            count(&store, "NODE_REVIEW_SUPERSEDED"),
            i64::from(!running || already_queued)
        );
    }
}

#[test]
fn cancelled_node_review_only_blocks_the_same_accepted_execution() {
    for (assignment, event_offset, blocked) in [
        ("exec-a", 0, true),
        ("previous-assignment", 0, false),
        ("exec-a", -1, false),
    ] {
        let project = Project::new();
        let store = project.open();
        let nodes = ["a", "b"];
        accept_plan(&store, &nodes);
        start_nodes(&store, &project.0, &nodes);
        finish(&store, &project.0, &nodes, "a");
        store
            .write(|db| {
                let event: i64 = db.query_row(
                    "SELECT id FROM runtime_events WHERE task_id=? AND type='WORKER_COMPLETED'",
                    [TASK],
                    |row| row.get(0),
                )?;
                for (node, status, execution, producer_assignment) in [
                    (
                        "_node_review_cancelled",
                        "cancelled",
                        event + event_offset,
                        assignment,
                    ),
                    (
                        "_node_review_other_completion",
                        "pending",
                        event - 2,
                        "exec-a",
                    ),
                ] {
                    db.execute(
                        "INSERT INTO runtime_nodes VALUES (?,1,?,'worker-code-reviewer','Review a',
                      '[\"a\"]','[\"a.txt\",\"b.txt\"]','outcome_review',?,NULL,NULL)",
                        (TASK, node, status),
                    )?;
                    event_tx(
                        db,
                        TASK,
                        node_review::QUEUED,
                        json!({
                            "revision":1,"node":node,"node_review":true,"producer_node":"a",
                            "execution_event":execution,"source_event":execution,
                            "execution_assignment":producer_assignment,"paths":["a.txt","b.txt"]
                        }),
                    )?;
                }
                for _ in 0..2 {
                    outcome_review::queue_tx(db, TASK)?;
                }
                let retained: i64 = db.query_row(
                    "SELECT count(*) FROM runtime_nodes WHERE task_id=? AND stage='outcome_review'
                 AND ((node_id='_node_review_cancelled' AND status='cancelled') OR
                      (node_id='_node_review_other_completion' AND status='pending'))",
                    [TASK],
                    |row| row.get(0),
                )?;
                assert_eq!(retained, 2);
                Ok(())
            })
            .unwrap();
        assert_eq!(count(&store, "NODE_REVIEW_SUPERSEDED"), 0);
        assert_eq!(count(&store, node_review::QUEUED), 2 + i64::from(!blocked));
    }
}

#[test]
fn shared_listing_excludes_only_proven_sibling_writes_from_node_review() {
    let project = Project::new();
    let store = project.open();
    let nodes = ["a", "b"];
    accept_plan(&store, &nodes);
    start_nodes(&store, &project.0, &nodes);
    store.write(|db| {
        event_tx(db, TASK, "ACCESS_GRANTED", json!({
            "assignment_ref":"exec-b","added_paths":["extra.txt"]
        }))?;
        event_tx(db, TASK, "NATIVE_WRITER_TURN_STARTED", json!({
            "channel_id":"channel-exec-a","turn":"continued"
        }))?;
        for path in ["b.txt", "extra.txt"] {
            let body = format!("updated {path}");
            fs::write(project.0.join(path), &body).unwrap();
            event_tx(db, TASK, "NATIVE_PROJECT_WRITTEN", json!({
                "channel_id":"channel-exec-b","path":path,"sha256":format!("{:x}", Sha256::digest(body))
            }))?;
        }
        event_tx(db, TASK, "NATIVE_WRITER_TURN_CHANGES", json!({
            "channel_id":"channel-exec-a","turn":"continued","native_mutation":true,
            "changed_paths":["b.txt","extra.txt"],"changed_paths_complete":true,
            "changed_paths_source":"listing_after_engine_exit"
        }))?;
        Ok(())
    }).unwrap();
    let files = ["a", "b", "extra"];
    finish(&store, &project.0, &files, "a");
    // Both the queued lease and the actual packet must leave b's work alone.
    assert_eq!(node_status(&store, "b"), "running");
    store
        .write(|db| {
            use cortex_core::scheduler::{policy::NativePolicy, SchedulingPolicy};
            outcome_review::queue_tx(db, TASK)?;
            let review: String = db.query_row(
                "SELECT node_id FROM runtime_nodes WHERE task_id=? AND stage='outcome_review'",
                [TASK],
                |row| row.get(0),
            )?;
            let policy = NativePolicy::default();
            assert!(policy.may_claim(db, TASK, &review)?);
            // An actual overlap with the sibling's grant must still prevent dispatch.
            db.execute_batch("SAVEPOINT overlap")?;
            db.execute(
                "UPDATE runtime_nodes SET scope_json=? WHERE task_id=? AND node_id=?",
                (json!(["a.txt", "extra.txt"]).to_string(), TASK, &review),
            )?;
            assert!(!policy.may_claim(db, TASK, &review)?);
            db.execute_batch("ROLLBACK TO overlap; RELEASE overlap")?;
            Ok(())
        })
        .unwrap();
    review_node(&store, &project.0, &files, "a", 1, approve("a"));
    let snapshot = finish(&store, &project.0, &files, "b");
    begin_final(&store, &snapshot);
    let packet = final_packet(&store, &observe(&project.0, &files).1);
    for path in ["b.txt", "extra.txt"] {
        let file = packet["changed_files"]["files"]
            .as_array()
            .unwrap()
            .iter()
            .find(|f| f["path"] == path)
            .unwrap();
        assert!(file["node_review_approved"].is_null());
    }
}

#[test]
fn shared_listing_keeps_ambiguous_private_and_producer_evidence() {
    let project = Project::new();
    let store = project.open();
    let nodes = ["a", "b"];
    accept_plan(&store, &nodes);
    start_nodes(&store, &project.0, &nodes);
    store.write(|db| {
        event_tx(db, TASK, "ACCESS_GRANTED", json!({
            "assignment_ref":"exec-a","added_paths":["granted.txt"]
        }))?;
        event_tx(db, TASK, "ACCESS_GRANTED", json!({
            "assignment_ref":"exec-b","added_paths":["direct.txt","private.txt","granted.txt","private-turn.txt"]
        }))?;
        for (turn, paths) in [
            ("shared", vec!["b.txt","direct.txt","private.txt","granted.txt","unknown.txt"]),
            ("isolated", vec!["private-turn.txt"]),
        ] {
            let mut start = json!({"channel_id":"channel-exec-a","turn":turn});
            if turn == "isolated" {
                start["checkout"] = json!({"id":"private-a"});
            }
            event_tx(db, TASK, "NATIVE_WRITER_TURN_STARTED", start)?;
            // b.txt was written before this interval. A listing alone cannot
            // establish which worker wrote it during the observed turn.
            for path in paths.iter().filter(|p| !matches!(**p, "b.txt" | "unknown.txt")) {
                let mut receipt = json!({"channel_id":"channel-exec-b","path":path,"sha256":"b".repeat(64)});
                if *path == "private.txt" {
                    receipt["checkout"] = json!({"id":"private-b"});
                }
                event_tx(db, TASK, "NATIVE_PROJECT_WRITTEN", receipt)?;
            }
            event_tx(db, TASK, "NATIVE_WRITER_TURN_CHANGES", json!({
                "channel_id":"channel-exec-a","turn":turn,"native_mutation":true,
                "changed_paths":paths,"changed_paths_complete":true,"changed_paths_source":"listing"
            }))?;
        }
        event_tx(db, TASK, "NATIVE_PROJECT_WRITTEN", json!({
            "channel_id":"channel-exec-a","path":"direct.txt"
        }))?;
        Ok(())
    }).unwrap();
    finish(&store, &project.0, &nodes, "a");
    store
        .write(|db| {
            outcome_review::queue_tx(db, TASK)?;
            let scope: String = db.query_row(
                "SELECT scope_json FROM runtime_nodes WHERE task_id=? AND stage='outcome_review'",
                [TASK],
                |row| row.get(0),
            )?;
            assert_eq!(
                serde_json::from_str::<Value>(&scope).unwrap(),
                json!([
                    "a.txt",
                    "b.txt",
                    "direct.txt",
                    "granted.txt",
                    "private-turn.txt",
                    "private.txt",
                    "unknown.txt"
                ])
            );
            Ok(())
        })
        .unwrap();
}

#[test]
fn two_nodes_get_a_parallel_node_review_and_the_final_review_retains_it() {
    let project = Project::new();
    let store = project.open();
    let nodes = ["a", "b"];
    accept_plan(&store, &nodes);
    start_nodes(&store, &project.0, &nodes);
    // Node a settles while b still runs: its review is queued and runs in parallel.
    finish(&store, &project.0, &nodes, "a");
    assert_eq!(node_status(&store, "b"), "running");
    let review = review_node(&store, &project.0, &nodes, "a", 1, approve("a"));
    assert_eq!(state(&store), "EXECUTING");
    assert_eq!(node_status(&store, "b"), "running");
    // The last node to finish is covered by the final review alone.
    let snapshot = finish(&store, &project.0, &nodes, "b");
    store
        .write(|db| outcome_review::queue_tx(db, TASK))
        .unwrap();
    assert_eq!(queued_reviews(&store), ["a"]);
    assert_eq!(count(&store, "NODE_REVIEW_SETTLED"), 1);
    let final_review = begin_final(&store, &snapshot);
    assert_eq!(state(&store), "REVIEWING");
    let (_, hashes) = observe(&project.0, &nodes);
    let packet = final_packet(&store, &hashes);
    assert_eq!(
        node_review::retained_nodes(&packet),
        ["a".to_owned()].into()
    );
    assert_eq!(packet["node_reviews"]["retained"][0]["review"], review);
    assert!(packet["node_reviews"]["review_again"]
        .as_array()
        .unwrap()
        .is_empty());
    let marked: Vec<_> = packet["changed_files"]["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| {
            (
                f["path"].as_str().unwrap().to_owned(),
                f["node_review_approved"].is_string(),
            )
        })
        .collect();
    assert!(marked.contains(&("a.txt".into(), true)));
    assert!(marked.contains(&("b.txt".into(), false)));
    // The approved node's bytes read by its reviewer count as read; b's do not.
    store
        .read(|db| {
            let mut listed = json!({"changed_files":{"files":[
                {"path":"a.txt","required":true,"current_sha256":hashes["a.txt"]},
                {"path":"b.txt","required":true,"current_sha256":hashes["b.txt"]}]}});
            completion::mark_reviewed_before(db, TASK, "final-review", &mut listed)?;
            assert_eq!(listed["changed_files"]["files"][0]["reviewed_before"], true);
            assert!(listed["changed_files"]["files"][1]["reviewed_before"].is_null());
            Ok(())
        })
        .unwrap();
    // A node whose files change after its approval is reviewed again by the final review.
    fs::write(project.0.join("a.txt"), "a was edited by integration\n").unwrap();
    let (_, changed) = observe(&project.0, &nodes);
    let packet = final_packet(&store, &changed);
    assert!(node_review::retained_nodes(&packet).is_empty());
    assert_eq!(packet["node_reviews"]["review_again"][0]["node"], "a");
    assert_eq!(
        packet["node_reviews"]["review_again"][0]["reason"],
        "files_changed_after_approval"
    );
    assert!(packet["changed_files"]["files"][0]["node_review_approved"].is_null());
    store
        .read(|db| {
            let mut listed = json!({"changed_files":{"files":[
                {"path":"a.txt","required":true,"current_sha256":changed["a.txt"]}]}});
            completion::mark_reviewed_before(db, TASK, "final-review", &mut listed)?;
            assert!(listed["changed_files"]["files"][0]["reviewed_before"].is_null());
            Ok(())
        })
        .unwrap();
    assert_eq!(final_review, "_review_1");
}

fn rejected(store: &Store, project: &Project, finding: Value) {
    let nodes = ["a", "b"];
    accept_plan(store, &nodes);
    start_nodes(store, &project.0, &nodes);
    finish(store, &project.0, &nodes, "a");
    review_node(
        store,
        &project.0,
        &nodes,
        "a",
        1,
        json!({"summary":"changes needed","verdict":"REQUEST_CHANGES","checks":[],"findings":[finding]}),
    );
    store
        .write(|db| outcome_review::queue_tx(db, TASK))
        .unwrap();
}

#[test]
fn a_node_local_rejection_preserves_the_producer_until_coordinator_repair() {
    let project = Project::new();
    let store = project.open();
    let nodes = ["a", "b", "c"];
    accept_plan(&store, &nodes);
    start_nodes(&store, &project.0, &nodes);
    let argv = ["/usr/bin/grep", "-q", "body", "a.txt"].map(str::to_owned);
    let check = || {
        std::process::Command::new(&argv[0])
            .args(&argv[1..])
            .current_dir(&project.0)
            .status()
            .unwrap()
            .code()
    };
    fs::write(project.0.join("a.txt"), "a omitted required text\n").unwrap();
    assert_eq!(check(), Some(1));
    let b = finish(&store, &project.0, &nodes, "b");
    let b_review = review_node(&store, &project.0, &nodes, "b", 1, approve("b"));
    let retained = || {
        store
            .read(|db| {
                Ok(db.query_row(
                    "SELECT assignment_ref,result_json FROM runtime_nodes
             WHERE task_id=? AND node_id='b' AND status='completed'",
                    [TASK],
                    |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
                )?)
            })
            .unwrap()
    };
    let b_result = retained();
    finish(&store, &project.0, &nodes, "a");
    let rejected_review = review_node(
        &store,
        &project.0,
        &nodes,
        "a",
        1,
        json!({"summary":"required text missing","verdict":"REQUEST_CHANGES","checks":[],
            "findings":[{"node":"a","files":["a.txt"],"cross_cutting":false,"fix":"Restore the body text"}]}),
    );
    store
        .write(|db| outcome_review::queue_tx(db, TASK))
        .unwrap();
    let why: String = store
        .read(|db| {
            Ok(db.query_row(
                "SELECT payload_json FROM runtime_events WHERE type='NODE_REVIEW_SETTLED'
                 AND json_extract(payload_json,'$.node')='a'",
                [],
                |r| r.get(0),
            )?)
        })
        .unwrap();
    assert_eq!(node_status(&store, "a"), "completed", "{why}");
    assert_eq!(retained(), b_result);
    assert_eq!(node_status(&store, "c"), "running");
    assert_eq!(state(&store), "EXECUTING");
    store
        .write(|db| outcome_review::queue_tx(db, TASK))
        .unwrap();
    assert_eq!(count(&store, "ASSIGNMENT_RETRIED"), 0);
    assert_eq!(count(&store, "REVIEW_CHANGES_REQUESTED"), 0);
    let mut snapshot = finish(&store, &project.0, &nodes, "c");
    let final_node = begin_final(&store, &snapshot);
    let packet = final_packet(&store, &observe(&project.0, &nodes).1);
    assert_eq!(
        packet["node_reviews"]["review_again"][0]["review"],
        rejected_review
    );
    assert_eq!(packet["node_reviews"]["retained"][0]["review"], b_review);
    store
        .write(|db| {
            event_tx(
                db,
                TASK,
                "REVIEW_PACKET",
                json!({
                    "assignment_ref":"final-review","node":final_node,
                    "packet":packet,"binding":packet["review_binding"]
                }),
            )?;
            completion::start_review_tx(db, TASK, "final-review", &snapshot)?;
            for (path, hash) in observe(&project.0, &nodes).1 {
                db.execute(
                    "INSERT INTO runtime_requests VALUES (?, ?, 'channel-final-review', 'native_file_read', 'fixture-read', ?)",
                    (TASK, format!("file-read:{:x}", Sha256::digest(path.as_bytes())),
                        json!({"sha256":hash,"complete":true,"content":"text"}).to_string()),
                )?;
            }
            Ok(())
        })
        .unwrap();
    submit_result(
        &store,
        "final-review",
        &mut snapshot,
        json!({
            "summary":"The body is absent", "checks":[], "verdict":"REQUEST_CHANGES",
            "findings":[{"node":"a","files":["a.txt"],"cross_cutting":false,"fix":"Restore the body text"}]
        }),
    );
    store
        .write(|db| {
            cortex_core::lifecycle::review::advance_tx(db, TASK)?;
            assert_eq!(
                db.query_row(
                    "SELECT count(*) FROM runtime_nodes WHERE task_id=? AND status='pending'",
                    [TASK],
                    |r| r.get::<_, i64>(0)
                )?,
                0
            );
            let decision = support::authorize_review_repair(db, TASK)?;
            assert_eq!(decision["review"], final_node);
            assert_eq!(decision["findings"][0]["fix"], "Restore the body text");
            assert_eq!(
                decision["assignments"],
                json!([{"node":"a","files":["a.txt"]}])
            );
            bind_attempt(db, "_fix_1_a", "repair-a", "worker-general")
        })
        .unwrap();
    assert_eq!(count(&store, "PLAN_ACCEPTED"), 1);
    assert_eq!(count(&store, "TARGETED_REVIEW_REPAIR_ASSIGNED"), 1);
    fs::write(project.0.join("a.txt"), "a corrected body\n").unwrap();
    store
        .write(|db| {
            event_tx(
                db,
                TASK,
                "NATIVE_PROJECT_WRITTEN",
                json!({
                    "channel_id":"channel-repair-a","path":"a.txt"
                }),
            )?;
            Ok(())
        })
        .unwrap();
    let mut repaired = observe(&project.0, &nodes).0;
    submit_result(
        &store,
        "repair-a",
        &mut repaired,
        json!({"summary":"Restored the required text in a.txt","checks":[]}),
    );
    assert_eq!(retained(), b_result);
    assert_eq!(
        observe(&project.0, &nodes).0.task_files["b.txt"],
        b.task_files["b.txt"]
    );
    let mut snapshot = repaired;
    let (_, hashes) = observe(&project.0, &nodes);
    store.write(|db| {
        completion::add_review_tx(db, TASK, &snapshot)?;
        bind_attempt(db, "_review_2", "rereview", "worker-code-reviewer")?;
        let packet = reconciliation::review_packet_tx(db,TASK,"_review_2",None,None,&hashes)?;
        event_tx(db, TASK, "REVIEW_PACKET", json!({
            "assignment_ref":"rereview","node":"_review_2",
            "packet":packet,"binding":packet["review_binding"]
        }))?;
        completion::start_review_tx(db, TASK, "rereview", &snapshot)?;
        for (path, hash) in &hashes {
            db.execute(
                "INSERT INTO runtime_requests VALUES (?, ?, 'channel-rereview', 'native_file_read', 'fixture-read', ?)",
                (TASK, format!("file-read:{:x}", Sha256::digest(path.as_bytes())),
                    json!({"sha256":hash,"complete":true,"content":"text"}).to_string()),
            )?;
        }
        Ok(())
    }).unwrap();
    submit_result(
        &store,
        "rereview",
        &mut snapshot,
        json!({"summary":"The repaired and retained results satisfy the goal", "checks":[],
            "verdict":"APPROVE","goal_coverage":[{"id":"goal","delivered":true}]}),
    );
    store
        .write(|db| cortex_core::lifecycle::review::advance_tx(db, TASK))
        .unwrap();
    assert_eq!(state(&store), "VERIFYING");
    let exit_code = check();
    assert_eq!(exit_code, Some(0));
    let key = "checked-repaired-a";
    store
        .write(|db| {
            completion::retain_check_tx(
                db,
                TASK,
                &cortex_core::ownership::OwnerEpoch {
                    owner: "owner".into(),
                    epoch: 1,
                },
                key,
                &argv,
                &cortex_core::ports::CommandObservation {
                    complete: true,
                    exit_code,
                    receipt_ref: key.into(),
                },
                &snapshot,
            )?;
            assert!(completion::record_verification_tx(
                db,
                TASK,
                &[key.into()],
                &snapshot
            )?);
            Ok(())
        })
        .unwrap();
    assert_eq!(count(&store, "VERIFICATION_PASSED"), 1);
    assert_eq!(retained(), b_result);
}

#[test]
fn a_cross_cutting_finding_is_left_to_the_final_review() {
    let project = Project::new();
    let store = project.open();
    rejected(
        &store,
        &project,
        json!({"node":"a","files":["a.txt","b.txt"],"cross_cutting":true,"fix":"The interface of a and b disagrees"}),
    );
    assert_eq!(node_status(&store, "a"), "completed");
    assert_eq!(node_status(&store, "b"), "running");
    assert_eq!(count(&store, "ASSIGNMENT_RETRIED"), 0);
    let settled: String = store
        .read(|db| {
            Ok(db.query_row(
                "SELECT json_extract(payload_json,'$.reason') FROM runtime_events WHERE task_id=? AND type='NODE_REVIEW_SETTLED'",
                [TASK],
                |r| r.get(0),
            )?)
        })
        .unwrap();
    assert_eq!(settled, "cross_cutting_or_inconclusive");
    // The final review sees the unresolved verdict and judges the node again.
    let nodes = ["a", "b"];
    let snapshot = finish(&store, &project.0, &nodes, "b");
    begin_final(&store, &snapshot);
    let packet = final_packet(&store, &observe(&project.0, &nodes).1);
    assert!(node_review::retained_nodes(&packet).is_empty());
    assert_eq!(
        packet["node_reviews"]["review_again"][0]["reason"],
        "not_approved"
    );
}

#[test]
fn a_single_node_plan_has_exactly_one_review() {
    let project = Project::new();
    let store = project.open();
    let nodes = ["a"];
    accept_plan(&store, &nodes);
    start_nodes(&store, &project.0, &nodes);
    let snapshot = finish(&store, &project.0, &nodes, "a");
    store
        .write(|db| outcome_review::queue_tx(db, TASK))
        .unwrap();
    assert!(queued_reviews(&store).is_empty());
    begin_final(&store, &snapshot);
    let packet = final_packet(&store, &observe(&project.0, &nodes).1);
    assert!(packet["node_reviews"].is_null());
    assert_eq!(
        store
            .read(|db| Ok(db.query_row(
                "SELECT count(*) FROM runtime_nodes WHERE task_id=? AND stage IN ('review','outcome_review')",
                [TASK],
                |r| r.get::<_, i64>(0),
            )?))
            .unwrap(),
        1
    );
}

#[test]
fn intermediate_reviews_are_opt_in_even_for_parallel_execution() {
    for policy in [
        None,
        Some(json!({"intermediate":false})),
        Some(json!({"intermediate":true,"nodes":[]})),
    ] {
        let project = Project::new();
        let store = project.open();
        let nodes = ["a", "b"];
        accept_with_policy(&store, &nodes, policy);
        start_nodes(&store, &project.0, &nodes);
        finish(&store, &project.0, &nodes, "a");
        store
            .write(|db| outcome_review::queue_tx(db, TASK))
            .unwrap();
        assert!(queued_reviews(&store).is_empty());
        let snapshot = finish(&store, &project.0, &nodes, "b");
        begin_final(&store, &snapshot);
        assert_eq!(state(&store), "REVIEWING");
    }
}

#[test]
fn intermediate_reviews_only_queue_selected_producers() {
    let project = Project::new();
    let store = project.open();
    let nodes = ["a", "b", "c"];
    accept_with_policy(
        &store,
        &nodes,
        Some(json!({"intermediate":true,"nodes":["b"]})),
    );
    start_nodes(&store, &project.0, &nodes);
    for node in ["a", "b"] {
        finish(&store, &project.0, &nodes, node);
        store
            .write(|db| outcome_review::queue_tx(db, TASK))
            .unwrap();
    }
    assert_eq!(queued_reviews(&store), vec!["b"]);
}

#[test]
fn narrowing_intermediate_policy_releases_unclaimed_review() {
    let project = Project::new();
    let store = project.open();
    let nodes = ["a", "b", "c"];
    accept_plan(&store, &nodes);
    start_nodes(&store, &project.0, &nodes);
    finish(&store, &project.0, &nodes, "a");
    store
        .write(|db| outcome_review::queue_tx(db, TASK))
        .unwrap();
    assert_eq!(queued_reviews(&store), vec!["a"]);
    store.write(|db| {
        let raw: String = db.query_row("SELECT plan_json FROM runtime_tasks WHERE task_id=?", [TASK], |row| row.get(0))?;
        plan::amend_active_tx(db, TASK, &json!({"expected_plan":format!("{:x}", Sha256::digest(raw.as_bytes())),"changes":{"review_policy":{"intermediate":true,"nodes":["b"]}}}))?;
        let remaining: i64 = db.query_row("SELECT count(*) FROM runtime_nodes WHERE task_id=? AND stage='outcome_review'", [TASK], |row| row.get(0))?;
        assert_eq!(remaining, 0);
        Ok(())
    }).unwrap();
    finish(&store, &project.0, &nodes, "b");
    store
        .write(|db| outcome_review::queue_tx(db, TASK))
        .unwrap();
    assert_eq!(queued_reviews(&store), vec!["a", "b"]);
}

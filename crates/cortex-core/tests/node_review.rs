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
    let plan = support::with_goal(
        &json!({"tasks":tasks,"verification":[["/usr/bin/grep","-q","body","a.txt"]]}),
    );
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
fn a_node_local_rejection_reexecutes_only_that_node() {
    let project = Project::new();
    let store = project.open();
    rejected(
        &store,
        &project,
        json!({"node":"a","files":["a.txt"],"cross_cutting":false,"fix":"Handle the empty case"}),
    );
    let why: String = store
        .read(|db| {
            Ok(db.query_row(
                "SELECT payload_json FROM runtime_events WHERE type='NODE_REVIEW_SETTLED'",
                [],
                |r| r.get(0),
            )?)
        })
        .unwrap();
    assert_eq!(node_status(&store, "a"), "pending", "{why}");
    assert_eq!(node_status(&store, "b"), "running");
    assert_eq!(state(&store), "EXECUTING");
    assert_eq!(count(&store, "ASSIGNMENT_RETRIED"), 1);
    // No full replan, no review-cycle repair node, no evidence-only continuation.
    assert_eq!(count(&store, "PLAN_ACCEPTED"), 1);
    assert_eq!(count(&store, "PLAN_AMENDED"), 0);
    assert_eq!(count(&store, "REVIEW_CHANGES_REQUESTED"), 0);
    assert_eq!(count(&store, "REVIEW_EVIDENCE_RETURNED"), 0);
    let context = store
        .read(|db| Ok(node_review::repair_context(db, TASK, 1, "a")?))
        .unwrap()
        .unwrap();
    assert_eq!(context["findings"][0]["fix"], "Handle the empty case");
    assert!(store
        .read(|db| Ok(node_review::repair_context(db, TASK, 1, "b")?))
        .unwrap()
        .is_none());
    // Running the queue again changes nothing.
    store
        .write(|db| outcome_review::queue_tx(db, TASK))
        .unwrap();
    assert_eq!(count(&store, "ASSIGNMENT_RETRIED"), 1);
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

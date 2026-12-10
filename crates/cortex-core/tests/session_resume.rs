//! Which saved engine session an attempt may continue: after an infrastructure
//! interruption, after its own review requested changes, or for the next node that
//! overlaps a node the session just finished. Quality failures, a live predecessor
//! channel, a session already continued and an oversized context start fresh.
mod support;
use cortex_core::{
    lifecycle::{event_tx, TaskMachine},
    session_resume::{self, Kind},
    CoreResult, Store,
};
use rusqlite::Transaction;
use serde_json::json;
use support::*;

fn setup() -> (Project, Store) {
    let p = Project::new();
    let s = p.open();
    TaskMachine::new(&s).create("t", "goal", "owner").unwrap();
    s.write(|db| {
        db.execute("UPDATE runtime_tasks SET state='EXECUTING',revision=1", [])?;
        Ok(())
    })
    .unwrap();
    (p, s)
}
/// A node with a configured session. `ended` revokes its channel.
fn node(
    db: &Transaction<'_>,
    node: &str,
    assignment: &str,
    status: &str,
    scope: &str,
    session: Option<&str>,
    ended: bool,
) -> CoreResult<()> {
    db.execute("INSERT INTO runtime_nodes(task_id,revision,node_id,role,objective,dependencies_json,scope_json,stage,status,assignment_ref)
        VALUES ('t',1,?,'worker-backend-dev','work','[]',?,'execution',?,?)",(node,scope,status,assignment))?;
    let channel = format!("c-{assignment}");
    db.execute("INSERT INTO trusted_channels(channel_id,secret_hash,task_id,principal_thread_id,role,assignment_id,attempt_id,owner_epoch,issued_at,revoked_at)
        VALUES (?,'fixture','t','thread','worker',?,?,1,'now',?)",
        (&channel, assignment, format!("x-{assignment}"), ended.then_some("now")))?;
    if let Some(session) = session {
        event_tx(
            db,
            "t",
            "NATIVE_SESSION_CONFIGURED",
            json!({"channel_id":channel,"session":session,
            "assignment":assignment,"engine":"codex-acp","model":"m","parameters":{},"cwd":"/w","worktree":null,
            "profile":"backend","read_only":false,"instructions_sha256":"abc"}),
        )?;
    }
    Ok(())
}
fn retried(
    db: &Transaction<'_>,
    n: &str,
    previous: &str,
    extra: serde_json::Value,
) -> CoreResult<()> {
    let mut payload = json!({"node":n,"revision":1,"previous_assignment":previous});
    payload
        .as_object_mut()
        .unwrap()
        .extend(extra.as_object().unwrap().clone());
    event_tx(db, "t", "ASSIGNMENT_RETRIED", payload)?;
    Ok(())
}
fn usage(db: &Transaction<'_>, session: &str, total: u64) -> CoreResult<()> {
    db.execute("INSERT INTO usage_records(id,task_id,attempt_id,engine_session_ref,call_sequence,basis,tokens_json,created_at)
        VALUES (?,'t','x',?,1,'engine_reported',?,'2026-12-10T00:00:00Z')",
        (format!("u-{session}-{total}"), format!("native:x:{session}"), json!({"totalTokens":total}).to_string()))?;
    Ok(())
}

#[test]
fn an_infrastructure_retry_continues_the_session_once() {
    let (_p, s) = setup();
    s.write(|db| {
        node(db, "n", "a1", "failed", "[\"src\"]", Some("S1"), true)?;
        retried(db, "n", "a1", json!({"failure_class":"owner_paused"}))?;
        node(db, "n2", "a2", "running", "[\"src\"]", None, false)?;
        // The retry is for node `n`; `a2` is the replacement assignment of that node.
        db.execute("DELETE FROM runtime_nodes WHERE node_id='n2'", [])?;
        db.execute(
            "UPDATE runtime_nodes SET assignment_ref='a2',status='running' WHERE node_id='n'",
            [],
        )?;
        Ok(())
    })
    .unwrap();
    let found = s.read(|db| session_resume::find_tx(db, "t", "a2")).unwrap();
    let c = found.candidate.expect("candidate");
    assert_eq!(
        (c.kind, c.session.as_str(), c.holder_assignment.as_str()),
        (Kind::RetryCheckpoint, "S1", "a1")
    );
    assert_eq!(
        (c.engine.as_str(), c.cwd.as_deref(), c.profile.as_deref()),
        ("codex-acp", Some("/w"), Some("backend"))
    );
    assert!(s
        .write(|db| session_resume::claim_tx(db, "t", "a2", &c))
        .unwrap());
    // One claim per holder: nothing else, including the same attempt again, loads it.
    assert!(!s
        .write(|db| session_resume::claim_tx(db, "t", "a2", &c))
        .unwrap());
    let again = s.read(|db| session_resume::find_tx(db, "t", "a2")).unwrap();
    assert!(again.candidate.is_none());
    assert_eq!(again.skipped, Some("session_already_continued"));
}

#[test]
fn a_quality_failure_or_a_live_channel_starts_fresh() {
    let (_p, s) = setup();
    s.write(|db| {
        node(db, "n", "a1", "failed", "[\"src\"]", Some("S1"), true)?;
        retried(db, "n", "a1", json!({"failure_class":"result_refused"}))?;
        db.execute(
            "UPDATE runtime_nodes SET assignment_ref='a2',status='running' WHERE node_id='n'",
            [],
        )?;
        Ok(())
    })
    .unwrap();
    let found = s.read(|db| session_resume::find_tx(db, "t", "a2")).unwrap();
    assert_eq!(
        (found.candidate.is_none(), found.skipped),
        (true, Some("quality_failure"))
    );
    let (_p, s) = setup();
    s.write(|db| {
        node(db, "n", "a1", "failed", "[\"src\"]", Some("S1"), false)?;
        retried(db, "n", "a1", json!({"failure_class":"worker_lost"}))?;
        db.execute(
            "UPDATE runtime_nodes SET assignment_ref='a2',status='running' WHERE node_id='n'",
            [],
        )?;
        Ok(())
    })
    .unwrap();
    let found = s.read(|db| session_resume::find_tx(db, "t", "a2")).unwrap();
    assert_eq!(found.skipped, Some("predecessor_channel_active"));
}

#[test]
fn a_node_review_repair_continues_the_producers_session() {
    let (_p, s) = setup();
    s.write(|db| {
        node(db, "n", "a1", "completed", "[\"src\"]", Some("S1"), true)?;
        retried(
            db,
            "n",
            "a1",
            json!({"reason":"node_review_changes_requested"}),
        )?;
        db.execute(
            "UPDATE runtime_nodes SET assignment_ref='a2',status='running' WHERE node_id='n'",
            [],
        )?;
        Ok(())
    })
    .unwrap();
    let c = s
        .read(|db| session_resume::find_tx(db, "t", "a2"))
        .unwrap()
        .candidate
        .unwrap();
    assert_eq!((c.kind, c.session.as_str()), (Kind::ReviewRepair, "S1"));
}

#[test]
fn the_next_overlapping_node_reuses_a_small_session_only() {
    let (_p, s) = setup();
    s.write(|db| {
        node(
            db,
            "first",
            "a1",
            "completed",
            "[\"src/api\"]",
            Some("S1"),
            true,
        )?;
        usage(db, "S1", 40_000)?;
        node(db, "second", "a2", "running", "[\"src\"]", None, false)?;
        node(db, "elsewhere", "a3", "running", "[\"docs\"]", None, false)?;
        Ok(())
    })
    .unwrap();
    let c = s
        .read(|db| session_resume::find_tx(db, "t", "a2"))
        .unwrap()
        .candidate
        .unwrap();
    assert_eq!((c.kind, c.session.as_str()), (Kind::SameRoleNode, "S1"));
    // Paths that do not overlap the finished node do not reuse its session.
    let none = s.read(|db| session_resume::find_tx(db, "t", "a3")).unwrap();
    assert!(none.candidate.is_none());
    // A context above the threshold does not.
    s.write(|db| usage(db, "S1", session_resume::CONTEXT_LIMIT_TOKENS + 1))
        .unwrap();
    let big = s.read(|db| session_resume::find_tx(db, "t", "a2")).unwrap();
    assert_eq!(
        (big.candidate.is_none(), big.skipped),
        (true, Some("context_too_large"))
    );
}

#[test]
fn an_unreported_context_is_not_assumed_small() {
    let (_p, s) = setup();
    s.write(|db| {
        node(
            db,
            "first",
            "a1",
            "completed",
            "[\"src\"]",
            Some("S1"),
            true,
        )?;
        node(db, "second", "a2", "running", "[\"src\"]", None, false)?;
        Ok(())
    })
    .unwrap();
    let found = s.read(|db| session_resume::find_tx(db, "t", "a2")).unwrap();
    assert_eq!(
        (found.candidate.is_none(), found.skipped),
        (true, Some("context_unknown"))
    );
}

#[test]
fn two_attempts_never_claim_the_same_session() {
    let (_p, s) = setup();
    s.write(|db| {
        node(
            db,
            "first",
            "a1",
            "completed",
            "[\"src\"]",
            Some("S1"),
            true,
        )?;
        usage(db, "S1", 1000)?;
        node(db, "second", "a2", "running", "[\"src\"]", None, false)?;
        node(db, "third", "a3", "running", "[\"src\"]", None, false)?;
        Ok(())
    })
    .unwrap();
    let for_second = s
        .read(|db| session_resume::find_tx(db, "t", "a2"))
        .unwrap()
        .candidate
        .unwrap();
    let for_third = s
        .read(|db| session_resume::find_tx(db, "t", "a3"))
        .unwrap()
        .candidate
        .unwrap();
    assert!(s
        .write(|db| session_resume::claim_tx(db, "t", "a2", &for_second))
        .unwrap());
    assert!(!s
        .write(|db| session_resume::claim_tx(db, "t", "a3", &for_third))
        .unwrap());
}

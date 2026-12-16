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
/// A turn whose engine reported `used` tokens of context in its last `usage_update`.
fn usage(db: &Transaction<'_>, session: &str, total: u64) -> CoreResult<()> {
    db.execute("INSERT INTO usage_records(id,task_id,attempt_id,engine_session_ref,call_sequence,basis,tokens_json,created_at)
        VALUES (?,'t','x',?,1,'engine_reported',?,'2026-12-10T00:00:00Z')",
        (format!("u-{session}-{total}"), format!("native:x:{session}"), json!({"contextUsed":total}).to_string()))?;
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
fn a_retry_whose_start_a_restart_cut_short_keeps_the_earlier_session() {
    // a1 saved S1 and was ended by a service stop; its replacement a2 was stopped by a
    // second restart before it configured a session; a3 still continues S1.
    let (_p, s) = setup();
    s.write(|db| {
        node(db, "n", "a1", "failed", "[\"src\"]", Some("S1"), true)?;
        retried(db, "n", "a1", json!({"failure_class":"runtime_restart"}))?;
        db.execute(
            "INSERT INTO trusted_channels(channel_id,secret_hash,task_id,principal_thread_id,role,assignment_id,attempt_id,owner_epoch,issued_at,revoked_at)
             VALUES ('c-a2','fixture','t','thread','worker','a2','x-a2',1,'now','now')",
            [],
        )?;
        retried(db, "n", "a2", json!({"failure_class":"runtime_restart"}))?;
        db.execute(
            "UPDATE runtime_nodes SET assignment_ref='a3',status='running' WHERE node_id='n'",
            [],
        )?;
        Ok(())
    })
    .unwrap();
    let c = s
        .read(|db| session_resume::find_tx(db, "t", "a3"))
        .unwrap()
        .candidate
        .expect("candidate");
    assert_eq!(
        (c.kind, c.session.as_str(), c.holder_assignment.as_str()),
        (Kind::RetryCheckpoint, "S1", "a1")
    );
    // Route selection sees the same warm session.
    let warm = s
        .read(|db| session_resume::warm_routes_tx(db, "t", "a3"))
        .unwrap();
    assert_eq!(warm.len(), 1);
    assert_eq!(warm[0].session, "S1");

    // A quality failure in the chain ends the walk: the earlier session is not offered.
    let (_p, s) = setup();
    s.write(|db| {
        node(db, "n", "a1", "failed", "[\"src\"]", Some("S1"), true)?;
        retried(db, "n", "a1", json!({"failure_class":"result_refused"}))?;
        retried(db, "n", "a2", json!({"failure_class":"runtime_restart"}))?;
        db.execute(
            "UPDATE runtime_nodes SET assignment_ref='a3',status='running' WHERE node_id='n'",
            [],
        )?;
        Ok(())
    })
    .unwrap();
    let found = s.read(|db| session_resume::find_tx(db, "t", "a3")).unwrap();
    assert_eq!(
        (found.candidate.is_none(), found.skipped),
        (true, Some("no_saved_session"))
    );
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

/// A finished or running execution node of any revision, role and dependencies.
#[allow(clippy::too_many_arguments)]
fn placed(
    db: &Transaction<'_>,
    revision: i64,
    node: &str,
    role: &str,
    deps: &str,
    assignment: &str,
    status: &str,
    scope: &str,
    session: Option<&str>,
) -> CoreResult<()> {
    db.execute("INSERT INTO runtime_nodes(task_id,revision,node_id,role,objective,dependencies_json,scope_json,stage,status,assignment_ref)
        VALUES ('t',?,?,?,'work',?,?,'execution',?,?)",(revision,node,role,deps,scope,status,assignment))?;
    let channel = format!("c-{assignment}");
    db.execute("INSERT INTO trusted_channels(channel_id,secret_hash,task_id,principal_thread_id,role,assignment_id,attempt_id,owner_epoch,issued_at,revoked_at)
        VALUES (?,'fixture','t','thread','worker',?,?,1,'now',?)",
        (&channel, assignment, format!("x-{assignment}"), (status == "completed").then_some("now")))?;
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
fn route_window(db: &Transaction<'_>, assignment: &str, window: u64) -> CoreResult<()> {
    event_tx(
        db,
        "t",
        "NATIVE_ROUTE_SELECTED",
        json!({"assignment_ref":assignment,"decision":{"context_window_tokens":window}}),
    )?;
    Ok(())
}
fn found(s: &Store, assignment: &str) -> session_resume::Lookup {
    s.read(|db| session_resume::find_tx(db, "t", assignment))
        .unwrap()
}

#[test]
fn a_node_continues_the_session_of_the_completed_node_it_depends_on() {
    let (_p, s) = setup();
    s.write(|db| {
        placed(
            db,
            1,
            "scan",
            "worker-explorer",
            "[]",
            "a1",
            "completed",
            "[\"src\"]",
            Some("S1"),
        )?;
        usage(db, "S1", 30_000)?;
        // Disjoint paths: only the dependency edge relates them.
        placed(
            db,
            1,
            "fix",
            "worker-backend-dev",
            "[\"scan\"]",
            "a2",
            "running",
            "[\"docs\"]",
            None,
        )?;
        placed(
            db,
            1,
            "other",
            "worker-backend-dev",
            "[]",
            "a3",
            "running",
            "[\"docs\"]",
            None,
        )?;
        Ok(())
    })
    .unwrap();
    let c = found(&s, "a2").candidate.expect("candidate");
    assert_eq!(
        (c.kind, c.session.as_str(), c.holder_assignment.as_str()),
        (Kind::DependencyNode, "S1", "a1")
    );
    assert_eq!(
        (c.context_tokens, c.context_basis),
        (Some(30_000), Some("reported"))
    );
    // No edge, no overlap, no earlier revision: nothing to continue.
    assert!(found(&s, "a3").candidate.is_none());
}

#[test]
fn a_dependency_finished_in_an_earlier_revision_is_still_offered() {
    let (_p, s) = setup();
    s.write(|db| {
        placed(db, 1, "scan", "worker-explorer", "[]", "a1", "completed", "[\"src\"]", Some("S1"))?;
        usage(db, "S1", 10_000)?;
        // The replan retained `scan` (no assignment in revision 2) and added `fix`.
        db.execute("INSERT INTO runtime_nodes(task_id,revision,node_id,role,objective,dependencies_json,scope_json,stage,status)
            VALUES ('t',2,'scan','worker-explorer','work','[]','[\"src\"]','execution','completed')", [])?;
        placed(db, 2, "fix", "worker-backend-dev", "[\"scan\"]", "a2", "running", "[\"docs\"]", None)?;
        Ok(())
    })
    .unwrap();
    let c = found(&s, "a2").candidate.expect("candidate");
    assert_eq!(
        (c.kind, c.holder_assignment.as_str()),
        (Kind::DependencyNode, "a1")
    );
}

#[test]
fn the_same_node_or_role_of_the_previous_revision_is_offered() {
    let (_p, s) = setup();
    s.write(|db| {
        placed(
            db,
            1,
            "api",
            "worker-backend-dev",
            "[]",
            "a1",
            "completed",
            "[\"src/api\"]",
            Some("S1"),
        )?;
        usage(db, "S1", 20_000)?;
        placed(
            db,
            1,
            "ui",
            "worker-frontend-dev",
            "[]",
            "a2",
            "completed",
            "[\"web\"]",
            Some("S2"),
        )?;
        usage(db, "S2", 20_000)?;
        // Revision 2 renames the node: the same role, disjoint paths.
        placed(
            db,
            2,
            "api2",
            "worker-backend-dev",
            "[]",
            "a3",
            "running",
            "[\"docs\"]",
            None,
        )?;
        // Same node id, another role than before.
        placed(
            db,
            2,
            "ui",
            "worker-backend-dev",
            "[]",
            "a4",
            "running",
            "[\"docs\"]",
            None,
        )?;
        // A role nothing finished before.
        placed(
            db,
            2,
            "doc",
            "worker-technical-writer",
            "[]",
            "a5",
            "running",
            "[\"docs\"]",
            None,
        )?;
        Ok(())
    })
    .unwrap();
    let by_role = found(&s, "a3").candidate.expect("same role");
    assert_eq!(
        (by_role.kind, by_role.holder_assignment.as_str()),
        (Kind::PriorRevisionNode, "a1")
    );
    let by_id = found(&s, "a4").candidate.expect("same node id");
    assert_eq!(
        (by_id.kind, by_id.holder_assignment.as_str()),
        (Kind::PriorRevisionNode, "a2")
    );
    let none = found(&s, "a5");
    assert_eq!((none.candidate.is_none(), none.skipped), (true, None));
}

#[test]
fn the_node_that_produced_a_required_report_is_offered() {
    let (_p, s) = setup();
    let sha = "a".repeat(64);
    s.write(|db| {
        placed(db, 1, "scan", "worker-explorer", "[]", "a1", "completed", "[\"src\"]", Some("S1"))?;
        db.execute(
            "UPDATE runtime_nodes SET result_json='{\"report_ref\":\"r_aaaaaaaaaaaa\"}' WHERE node_id='scan'",
            [],
        )?;
        usage(db, "S1", 10_000)?;
        placed(db, 1, "write", "worker-technical-writer", "[]", "a2", "running", "[\"docs\"]", None)?;
        let plan = json!({"tasks":[{"id":"write","required_reports":[{"report_id":"r_aaaaaaaaaaaa","sha256":sha}]}]});
        db.execute("UPDATE runtime_tasks SET plan_json=? WHERE task_id='t'", [plan.to_string()])?;
        Ok(())
    })
    .unwrap();
    let c = found(&s, "a2").candidate.expect("candidate");
    assert_eq!(
        (c.kind, c.holder_assignment.as_str()),
        (Kind::RequiredReportNode, "a1")
    );
}

#[test]
fn the_most_recently_configured_session_wins_and_refusals_are_unchanged() {
    let (_p, s) = setup();
    s.write(|db| {
        placed(
            db,
            1,
            "one",
            "worker-explorer",
            "[]",
            "a1",
            "completed",
            "[\"x\"]",
            Some("S1"),
        )?;
        usage(db, "S1", 10_000)?;
        placed(
            db,
            1,
            "two",
            "worker-explorer",
            "[]",
            "a2",
            "completed",
            "[\"y\"]",
            Some("S2"),
        )?;
        usage(db, "S2", 10_000)?;
        placed(
            db,
            1,
            "three",
            "worker-explorer",
            "[\"one\",\"two\"]",
            "a3",
            "running",
            "[\"z\"]",
            None,
        )?;
        Ok(())
    })
    .unwrap();
    let c = found(&s, "a3").candidate.expect("candidate");
    assert_eq!(c.session, "S2");
    // The newest is oversized: the older small one is offered instead.
    s.write(|db| usage(db, "S2", session_resume::CONTEXT_LIMIT_TOKENS + 1))
        .unwrap();
    assert_eq!(found(&s, "a3").candidate.expect("older").session, "S1");
    // A session already continued is not offered again.
    let c = found(&s, "a3").candidate.unwrap();
    assert!(s
        .write(|db| session_resume::claim_tx(db, "t", "a3", &c))
        .unwrap());
    let after = found(&s, "a3");
    assert_eq!(
        (after.candidate.is_none(), after.skipped),
        (true, Some("session_already_continued"))
    );
    // A live predecessor channel is refused.
    s.write(|db| {
        db.execute(
            "UPDATE trusted_channels SET revoked_at=NULL WHERE assignment_id='a1'",
            [],
        )?;
        Ok(())
    })
    .unwrap();
    assert_eq!(found(&s, "a3").skipped, Some("predecessor_channel_active"));
}

#[test]
fn an_unreported_context_is_sized_from_the_catalogue_window() {
    let (_p, s) = setup();
    s.write(|db| {
        placed(db, 1, "scan", "worker-explorer", "[]", "a1", "completed", "[\"src\"]", Some("S1"))?;
        // One turn that reported nothing; 20 kB of instructions and brief were delivered.
        db.execute("INSERT INTO usage_records(id,task_id,attempt_id,engine_session_ref,call_sequence,basis,tokens_json,created_at)
            VALUES ('u1','t','x-a1','native:x-a1:S1',1,'unknown','{}','2026-12-10T00:00:00Z')", [])?;
        event_tx(db, "t", "NATIVE_ATTEMPT_DELIVERY",
            json!({"attempt":"x-a1","instructions":{"bytes":8000},"capsule":{"bytes":0},"brief":{"bytes":12000}}))?;
        placed(db, 1, "fix", "worker-backend-dev", "[\"scan\"]", "a2", "running", "[\"docs\"]", None)?;
        Ok(())
    })
    .unwrap();
    // No window anywhere: still unknown, as before.
    let unknown = found(&s, "a2");
    assert_eq!(
        (unknown.candidate.is_none(), unknown.skipped),
        (true, Some("context_unknown"))
    );
    // 20_000 bytes / 4 + the 56_000-token first turn = 61_000 tokens, in a 200k window.
    s.write(|db| route_window(db, "a2", 200_000)).unwrap();
    let c = found(&s, "a2").candidate.expect("sized from the window");
    assert_eq!(
        (c.context_tokens, c.context_basis),
        (Some(61_000), Some("estimated"))
    );
    // A window that cannot hold it, the new brief and a fifth free: too large.
    let (_p, s2) = setup();
    s2.write(|db| {
        placed(db, 1, "scan", "worker-explorer", "[]", "a1", "completed", "[\"src\"]", Some("S1"))?;
        db.execute("INSERT INTO usage_records(id,task_id,attempt_id,engine_session_ref,call_sequence,basis,tokens_json,created_at)
            VALUES ('u1','t','x-a1','native:x-a1:S1',1,'unknown','{}','2026-12-10T00:00:00Z')", [])?;
        placed(db, 1, "fix", "worker-backend-dev", "[\"scan\"]", "a2", "running", "[\"docs\"]", None)?;
        route_window(db, "a2", 64_000)
    })
    .unwrap();
    let big = found(&s2, "a2");
    assert_eq!(
        (big.candidate.is_none(), big.skipped),
        (true, Some("context_too_large"))
    );
    assert!(session_resume::fits_window(61_000, 200_000));
    assert!(!session_resume::fits_window(61_000, 64_000));
}

#[test]
fn a_reported_context_is_also_held_to_the_catalogue_window() {
    let (_p, s) = setup();
    s.write(|db| {
        placed(
            db,
            1,
            "scan",
            "worker-explorer",
            "[]",
            "a1",
            "completed",
            "[\"src\"]",
            Some("S1"),
        )?;
        usage(db, "S1", 100_000)?;
        placed(
            db,
            1,
            "fix",
            "worker-backend-dev",
            "[\"scan\"]",
            "a2",
            "running",
            "[\"docs\"]",
            None,
        )?;
        route_window(db, "a2", 128_000)
    })
    .unwrap();
    let big = found(&s, "a2");
    assert_eq!(
        (big.candidate.is_none(), big.skipped),
        (true, Some("context_too_large"))
    );
}

/// A turn's usage as Codex reports it: totals summed over every model request of the
/// turn (one context re-read from the cache at each), plus the engine's occupancy.
fn cumulative_usage(
    db: &Transaction<'_>,
    session: &str,
    occupancy: Option<(u64, u64)>,
) -> CoreResult<()> {
    let mut tokens = json!({"cachedReadTokens":30_106_880,"cachedWriteTokens":0,
        "inputTokens":263_959,"outputTokens":58_795,"totalTokens":30_429_634});
    if let Some((used, size)) = occupancy {
        session_resume::record_occupancy(&mut tokens, used, size);
    }
    db.execute("INSERT INTO usage_records(id,task_id,attempt_id,engine_session_ref,call_sequence,basis,tokens_json,created_at)
        VALUES (?,'t','x',?,1,'engine_reported',?,'2026-12-10T00:00:00Z')",
        (format!("c-{session}"), format!("native:x:{session}"), tokens.to_string()))?;
    Ok(())
}

fn continued_with(occupancy: Option<(u64, u64)>, window: Option<u64>) -> session_resume::Lookup {
    let (_p, s) = setup();
    s.write(|db| {
        placed(db, 1, "scan", "worker-explorer", "[]", "a1", "completed", "[\"src\"]", Some("S1"))?;
        cumulative_usage(db, "S1", occupancy)?;
        event_tx(db, "t", "NATIVE_ATTEMPT_DELIVERY",
            json!({"attempt":"x","instructions":{"bytes":8000},"capsule":{"bytes":0},"brief":{"bytes":12000}}))?;
        placed(db, 1, "fix", "worker-backend-dev", "[\"scan\"]", "a2", "running", "[\"docs\"]", None)?;
        if let Some(window) = window {
            route_window(db, "a2", window)?;
        }
        Ok(())
    })
    .unwrap();
    found(&s, "a2")
}

#[test]
fn cumulative_turn_totals_are_never_the_context_size() {
    // Codex-like turn totals of 30 M tokens with a small last request: continued, sized
    // by the occupancy and the window the engine reported.
    let c = continued_with(Some((48_000, 258_000)), None)
        .candidate
        .expect("a small occupancy is continued");
    assert_eq!(
        (c.context_tokens, c.context_basis),
        (Some(48_000), Some("reported"))
    );
    // The occupancy over the limit starts fresh.
    let big = continued_with(Some((130_000, 258_000)), None);
    assert_eq!(
        (big.candidate.is_none(), big.skipped),
        (true, Some("context_too_large"))
    );
    // The engine's window holds it against the catalogue's: a 64k engine window
    // cannot carry 60k plus the brief.
    let tight = continued_with(Some((60_000, 64_000)), Some(1_000_000));
    assert_eq!(tight.skipped, Some("context_too_large"));
    // With no occupancy the 30 M totals are ignored and the estimate decides:
    // 20_000 bytes / 4 + 56_000 = 61_000 tokens.
    let c = continued_with(None, Some(200_000))
        .candidate
        .expect("the estimate path continues a one-turn session");
    assert_eq!(
        (c.context_tokens, c.context_basis),
        (Some(61_000), Some("estimated"))
    );
    // And without a window to size it against, it is unknown, never the totals.
    assert_eq!(continued_with(None, None).skipped, Some("context_unknown"));
    // The `usage_update` shape that records an occupancy.
    assert_eq!(
        session_resume::occupancy_of(
            &json!({"sessionUpdate":"usage_update","used":48_000,"size":258_000})
        ),
        Some((48_000, 258_000))
    );
    assert_eq!(
        session_resume::occupancy_of(&json!({"sessionUpdate":"plan","used":1})),
        None
    );
}

#[test]
fn route_selection_can_ask_which_sessions_are_warm() {
    let (_p, s) = setup();
    s.write(|db| {
        placed(
            db,
            1,
            "scan",
            "worker-explorer",
            "[]",
            "a1",
            "completed",
            "[\"src\"]",
            Some("S1"),
        )?;
        usage(db, "S1", 10_000)?;
        placed(
            db,
            1,
            "fix",
            "worker-backend-dev",
            "[\"scan\"]",
            "a2",
            "running",
            "[\"docs\"]",
            None,
        )?;
        Ok(())
    })
    .unwrap();
    let warm = s
        .read(|db| session_resume::warm_routes_tx(db, "t", "a2"))
        .unwrap();
    assert_eq!(warm.len(), 1);
    assert_eq!(
        (warm[0].engine.as_str(), warm[0].model.as_str()),
        ("codex-acp", "m")
    );
    // A node with nothing to continue has no warm route.
    assert!(s
        .read(|db| session_resume::warm_routes_tx(db, "t", "a1"))
        .unwrap()
        .is_empty());
}

#[test]
fn every_passing_session_is_offered_newest_first_and_an_oversized_one_is_kept_for_handoff() {
    let (_p, s) = setup();
    s.write(|db| {
        placed(
            db,
            1,
            "one",
            "worker-explorer",
            "[]",
            "a1",
            "completed",
            "[\"x\"]",
            Some("S1"),
        )?;
        usage(db, "S1", 10_000)?;
        placed(
            db,
            1,
            "two",
            "worker-explorer",
            "[]",
            "a2",
            "completed",
            "[\"y\"]",
            Some("S2"),
        )?;
        usage(db, "S2", 10_000)?;
        placed(
            db,
            1,
            "three",
            "worker-explorer",
            "[\"one\",\"two\"]",
            "a3",
            "running",
            "[\"z\"]",
            None,
        )?;
        Ok(())
    })
    .unwrap();
    // Both pass: the host can continue the older one when only it matches its route.
    let both = found(&s, "a3");
    let sessions: Vec<&str> = both.candidates.iter().map(|c| c.session.as_str()).collect();
    assert_eq!(sessions, ["S2", "S1"]);
    assert_eq!(both.candidate.unwrap().session, "S2");
    assert!(both.oversized.is_none());
    // Both too large: nothing is offered, and the newest is kept as the handoff source.
    s.write(|db| {
        usage(db, "S1", session_resume::CONTEXT_LIMIT_TOKENS + 1)?;
        usage(db, "S2", session_resume::CONTEXT_LIMIT_TOKENS + 2)
    })
    .unwrap();
    let big = found(&s, "a3");
    assert!(big.candidates.is_empty() && big.candidate.is_none());
    assert_eq!(big.skipped, Some("context_too_large"));
    let source = big.oversized.expect("oversized");
    assert_eq!(
        (source.session.as_str(), source.holder_assignment.as_str()),
        ("S2", "a2")
    );
    // The oversized session is never claimed: it is a handoff source only.
    assert!(!s
        .write(|db| session_resume::claim_tx(db, "t", "a3", &source))
        .unwrap());
}

#[test]
fn the_stable_instructions_digest_is_read_from_the_configuration() {
    let (_p, s) = setup();
    s.write(|db| {
        placed(db, 1, "one", "worker-explorer", "[]", "a1", "completed", "[\"x\"]", None)?;
        event_tx(db, "t", "NATIVE_SESSION_CONFIGURED", json!({"channel_id":"c-a1","session":"S1",
            "assignment":"a1","engine":"codex-acp","model":"m","parameters":{},"cwd":"/w","worktree":null,
            "profile":"backend","read_only":false,"instructions_sha256":"full","stable_instructions_sha256":"stable"}))?;
        usage(db, "S1", 10_000)?;
        placed(db, 1, "two", "worker-explorer", "[\"one\"]", "a2", "running", "[\"y\"]", None)?;
        Ok(())
    })
    .unwrap();
    let c = found(&s, "a2").candidate.expect("candidate");
    assert_eq!(
        (
            c.instructions_sha256.as_deref(),
            c.stable_instructions_sha256.as_deref()
        ),
        (Some("full"), Some("stable"))
    );
}

mod coordinator {
    use super::*;
    use cortex_core::{
        channels::{self, Principal},
        coordinator_resume::{claim_tx, Candidate},
        ownership,
        ports::ProcessObservation,
        scheduler::{self, Reservation, ReservationKind},
    };

    fn provision(
        db: &Transaction<'_>,
        owner: &ownership::OwnerEpoch,
    ) -> CoreResult<(channels::Credential, String, String)> {
        let c = channels::issue_tx(db, "t", owner, Principal::Coordinator)?;
        let attempt = channels::authenticate(db, &c.channel_id, c.secret(), false)?.attempt;
        let slot = scheduler::reserve_tx(
            db,
            &Reservation {
                task: "t",
                connection: "conn",
                assignment: None,
                attempt: &attempt,
                kind: ReservationKind::Coordinator,
                connection_limit: 1,
            },
        )?
        .unwrap();
        Ok((c, attempt, slot))
    }

    fn replacement(db: &Transaction<'_>) -> CoreResult<(String, String)> {
        db.execute("UPDATE runtime_tasks SET state='PLANNING'", [])?;
        let owner = ownership::OwnerEpoch {
            owner: "owner".into(),
            epoch: 1,
        };
        let (old, attempt, slot) = provision(db, &owner)?;
        configure_and_close(db, &old, &attempt, &slot, "session")?;
        let next = ownership::acquire_tx(db, "t", "new-owner", Some(owner.epoch))?;
        let (new, _, _) = provision(db, &next)?;
        Ok((old.channel_id, new.channel_id))
    }

    fn configure_and_close(
        db: &Transaction<'_>,
        old: &channels::Credential,
        attempt: &str,
        slot: &str,
        session: &str,
    ) -> CoreResult<()> {
        channels::bind_session_tx(db, old, session)?;
        event_tx(
            db,
            "t",
            "NATIVE_ACCESS_MODE_CONFIRMED",
            json!({
                "channel_id":old.channel_id,"mode":"read-only","access":"guarded","session":session
            }),
        )?;
        // The record from before ordinary_coordinator was added.
        event_tx(
            db,
            "t",
            session_resume::CONFIGURED,
            json!({
                "channel_id":old.channel_id,"session":session,"engine_session_ref":format!("native:{attempt}:{session}"),
                "engine":"codex-acp","model":"old-model","assignment":null,"profile":null,"read_only":false,
                "cwd":"/work","worktree":null,"instructions_sha256":"before-update"
            }),
        )?;
        channels::revoke_tx(db, &old.channel_id)?;
        db.execute(
            "UPDATE delegation_provisioning SET status='terminated' WHERE channel_id=?",
            [&old.channel_id],
        )?;
        scheduler::settle_tx(db, slot, ProcessObservation::ConfirmedExited)?;
        Ok(())
    }

    fn claim(db: &Transaction<'_>, channel: &str) -> CoreResult<Result<Candidate, &'static str>> {
        claim_tx(
            db,
            "t",
            channel,
            "codex-acp",
            "/work",
            None,
            "same",
            false,
            None,
            "conn",
        )
    }

    #[test]
    fn legacy_session_survives_owner_change_once_and_returns_previous_model() {
        let (_p, s) = setup();
        let (_, new) = s.write(replacement).unwrap();
        s.write(|db| {
            assert_eq!(
                claim_tx(db, "t", &new, "opencode", "/work", None, "same", false, None, "conn")?,
                Err("engine_changed")
            );
            assert_eq!(
                claim_tx(
                    db,
                    "t",
                    &new,
                    "codex-acp",
                    "/other",
                    None,
                    "same",
                    false,
                    None,
                    "conn"
                )?,
                Err("checkout_changed")
            );
            assert_eq!(
                claim_tx(
                    db,
                    "t",
                    &new,
                    "codex-acp",
                    "/work",
                    None,
                    "same",
                    true,
                    None,
                    "conn"
                )?,
                Err("access_changed")
            );
            assert_eq!(
                claim(db, &new)?,
                Ok(Candidate {
                    session: "session".into(),
                    model: "old-model".into(),
                    instructions_changed: true,
                })
            );
            Ok(())
        })
        .unwrap();
        assert_eq!(
            s.write(|db| claim(db, &new)).unwrap(),
            Err("session_already_continued")
        );
    }

    #[test]
    fn interrupted_load_allows_one_retry_per_wait_and_only_the_latest_session_survives() {
        let (_p, s) = setup();
        let (_, new) = s.write(replacement).unwrap();
        let owner = ownership::OwnerEpoch {
            owner: "new-owner".into(),
            epoch: 2,
        };
        let waiting = |db: &Transaction<'_>| {
            event_tx(
                db,
                "t",
                "COORDINATOR_SESSION_WAITING",
                json!({"channel_id":new,"session":"session","phase":"session_load","reason":"load_timeout"}),
            )
        };
        s.write(|db| {
            assert_eq!(claim(db, &new)?.unwrap().session, "session");
            waiting(db)?;
            assert_eq!(claim(db, &new)?.unwrap().session, "session");
            assert_eq!(claim(db, &new)?, Err("session_already_continued"));
            waiting(db)?;
            channels::revoke_tx(db, &new)?;
            db.execute(
                "UPDATE delegation_provisioning SET status='terminated' WHERE channel_id=?",
                [&new],
            )?;
            let slot: String = db.query_row(
                "SELECT reservation_id FROM capacity_reservations WHERE state='reserved'",
                [],
                |r| r.get(0),
            )?;
            scheduler::settle_tx(db, &slot, ProcessObservation::ConfirmedExited)?;
            Ok(())
        })
        .unwrap();
        s.write(|db| {
            let (retry, attempt, slot) = provision(db, &owner)?;
            assert_eq!(claim(db, &retry.channel_id)?.unwrap().session, "session");
            // A confirmed loss during this retry leads to a replacement session.
            configure_and_close(db, &retry, &attempt, &slot, "replacement")?;
            let (next, _, _) = provision(db, &owner)?;
            assert_eq!(claim(db, &next.channel_id)?.unwrap().session, "replacement");
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn restart_reclaims_only_a_settled_unbound_undelivered_coordinator_load() {
        let (p, s) = setup();
        let (_, holder) = s.write(replacement).unwrap();
        s.write(|db| {
            assert_eq!(claim(db, &holder)?.unwrap().session, "session");
            assert_eq!(claim(db, &holder)?, Err("session_already_continued"));
            Ok(())
        })
        .unwrap();
        // The service disappeared after claiming the load. No WAITING event
        // was written. Reopen, apply process settlement, then change owner.
        drop(s);
        let s = p.open();
        s.write(|db| {
            let (attempt, slot): (String, String) = db.query_row(
                "SELECT c.attempt_id,r.reservation_id FROM trusted_channels c
                 JOIN capacity_reservations r USING(task_id,attempt_id) WHERE c.channel_id=?",
                [&holder], |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            channels::revoke_tx(db, &holder)?;
            db.execute("UPDATE delegation_provisioning SET status='terminated' WHERE channel_id=?", [&holder])?;
            scheduler::settle_tx(db, &slot, ProcessObservation::ConfirmedExited)?;
            let owner = ownership::acquire_tx(db, "t", "restarted", Some(2))?;
            let (next, _, _) = provision(db, &owner)?;
            for change in [
                "UPDATE capacity_reservations SET release_observation='termination_unconfirmed' WHERE attempt_id=?",
                "UPDATE delegation_provisioning SET engine_session_ref='session' WHERE attempt_id=?",
                "UPDATE delegation_provisioning SET step='ready' WHERE attempt_id=?",
                "UPDATE trusted_channels SET revoked_at=NULL WHERE attempt_id=?",
                "UPDATE delegation_provisioning SET owner_epoch=1 WHERE attempt_id=?",
                "UPDATE capacity_reservations SET connection_id='other' WHERE attempt_id=?",
            ] {
                db.execute_batch("SAVEPOINT inconsistent")?;
                assert_eq!(db.execute(change, [&attempt])?, 1);
                assert_eq!(claim(db, &next.channel_id)?, Err("session_already_continued"), "{change}");
                db.execute_batch("ROLLBACK TO inconsistent; RELEASE inconsistent")?;
            }
            db.execute_batch("SAVEPOINT delivered")?;
            event_tx(db, "t", "NATIVE_ATTEMPT_DELIVERY", json!({"attempt":attempt}))?;
            assert_eq!(claim(db, &next.channel_id)?, Err("session_already_continued"));
            db.execute_batch("ROLLBACK TO delivered; RELEASE delivered")?;
            assert_eq!(claim(db, &next.channel_id)?.unwrap().session, "session");
            assert_eq!(claim(db, &next.channel_id)?, Err("session_already_continued"));
            Ok(())
        }).unwrap();
    }

    #[test]
    fn special_session_or_uncertain_predecessor_cannot_be_loaded() {
        let (_p, s) = setup();
        s.write(|db| {
            let (old, new) = replacement(db)?;
            db.execute(
                "UPDATE trusted_channels SET revoked_at=NULL WHERE channel_id=?",
                [&old],
            )?;
            assert!(claim(db, &new)?.is_err());
            channels::revoke_tx(db, &old)?;
            db.execute(
                "UPDATE capacity_reservations SET state='ambiguous' WHERE state='released'",
                [],
            )?;
            assert!(claim(db, &new)?.is_err());
            db.execute(
                "UPDATE capacity_reservations SET state='released' WHERE state='ambiguous'",
                [],
            )?;
            db.execute(
                "INSERT INTO runtime_requests VALUES ('t','key',?,'command_run','d','{}')",
                [&old],
            )?;
            assert_eq!(claim(db, &new)?, Err("unresolved_effects"));
            event_tx(
                db,
                "t",
                "NATIVE_ACTIVE_STEER_CHANNEL",
                json!({"channel_id":old}),
            )?;
            assert_eq!(claim(db, &new)?, Err("no_saved_session"));
            Ok(())
        })
        .unwrap();
    }
}

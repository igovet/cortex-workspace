mod support;

use cortex_core::lifecycle::{
    automatic,
    liveness::{self, Due, Verdict},
    TaskMachine,
};
use serde_json::json;
use support::Project;

const NOW: i64 = 1_800_000_000;

fn setup(project: &Project, nodes: &str) -> cortex_core::Store {
    let store = project.open();
    TaskMachine::new(&store)
        .create("t", "Goal", "owner")
        .unwrap();
    store
        .write(|db| {
            db.execute(
                "UPDATE runtime_tasks SET state='EXECUTING', revision=1 WHERE task_id='t'",
                [],
            )?;
            db.execute_batch(nodes)?;
            Ok(())
        })
        .unwrap();
    store
}

/// Moves every recorded event of the task `seconds` into the past of `NOW`.
fn age(store: &cortex_core::Store, seconds: i64) {
    store
        .write(|db| {
            db.execute(
                "UPDATE runtime_events SET created_at=strftime('%Y-%m-%dT%H:%M:%f+00:00',?,'unixepoch')",
                [NOW - seconds],
            )?;
            Ok(())
        })
        .unwrap();
}

const READY_UNASSIGNED: &str = "INSERT INTO runtime_nodes VALUES
    ('t',1,'a','worker-explorer','A','[]','[]','execution','completed','asg-a','{}'),
    ('t',1,'b','worker-explorer','B','[\"a\"]','[]','execution','pending',NULL,NULL);";

#[test]
fn a_ready_node_without_assignment_is_a_violation_after_the_grace() {
    let project = Project::new();
    let store = setup(&project, READY_UNASSIGNED);
    age(&store, 10);
    store
        .write(|db| {
            assert_eq!(
                liveness::verdict(db, "t")?,
                Verdict::Violation("ready_node_unassigned")
            );
            // A recent event is a driver about to launch, not yet a violation.
            assert_eq!(
                liveness::due(db, "t", NOW)?,
                Due::NotBefore(liveness::GRACE_SECS - 10)
            );
            assert!(liveness::recover_tx(db, "t", NOW)?.is_none());
            Ok(())
        })
        .unwrap();
    age(&store, liveness::GRACE_SECS + 5);
    store
        .write(|db| {
            let recovered = liveness::recover_tx(db, "t", NOW)?.expect("recovery recorded");
            assert_eq!(recovered["reason"], "ready_node_unassigned");
            assert_eq!(recovered["attempt"], 1);
            assert_eq!(recovered["graph"]["ready_unassigned"], json!(["b"]));
            // The ordinary technical stop: the task is owed a coordinator continuation
            // that names the reason.
            let owed = automatic::owed(db, "t")?.expect("a continuation is owed");
            assert_eq!(owed.evidence["reason"], "liveness_ready_node_unassigned");
            let shown = liveness::exposed(db, "t")?.expect("the owner can read the reason");
            assert_eq!(shown["owner"], false);
            assert!(shown["text"].as_str().unwrap().contains("coordinator"));
            Ok(())
        })
        .unwrap();
}

#[test]
fn a_task_waiting_on_the_owner_is_not_a_violation() {
    let project = Project::new();
    let store = setup(&project, READY_UNASSIGNED);
    age(&store, 3600);
    store
        .write(|db| {
            db.execute(
                "INSERT INTO pending_questions(id,task_id,dedup_key,text,options_json,status,created_at)
                 VALUES('q','t','k','Q?','[]','open','2026-01-01T00:00:00+00:00')",
                [],
            )?;
            assert_eq!(liveness::verdict(db, "t")?, Verdict::Waiting("owner_question"));
            assert!(liveness::recover_tx(db, "t", NOW)?.is_none());
            Ok(())
        })
        .unwrap();
}

#[test]
fn a_paused_or_finished_task_is_inactive() {
    let project = Project::new();
    let store = setup(&project, READY_UNASSIGNED);
    for state in ["PAUSED", "COMPLETED", "CANCELLED"] {
        store
            .write(|db| {
                db.execute(
                    "UPDATE runtime_tasks SET state=? WHERE task_id='t'",
                    [state],
                )?;
                assert_eq!(liveness::verdict(db, "t")?, Verdict::Inactive);
                Ok(())
            })
            .unwrap();
    }
}

#[test]
fn the_graph_names_why_nothing_can_run() {
    let project = Project::new();
    let store = setup(
        &project,
        "INSERT INTO runtime_nodes VALUES
        ('t',1,'a','worker-explorer','A','[]','[]','execution','failed','asg-a',NULL),
        ('t',1,'b','worker-explorer','B','[\"a\"]','[]','execution','pending',NULL,NULL);",
    );
    store
        .write(|db| {
            assert_eq!(
                liveness::verdict(db, "t")?,
                Verdict::Violation("dependency_never_settles")
            );
            db.execute(
                "UPDATE runtime_nodes SET status='completed' WHERE node_id IN ('a','b')",
                [],
            )?;
            assert_eq!(
                liveness::verdict(db, "t")?,
                Verdict::Violation("execution_finished_without_transition")
            );
            Ok(())
        })
        .unwrap();
}

#[test]
fn repeated_recovery_backs_off_then_shows_the_owner_a_reason() {
    let project = Project::new();
    let store = setup(&project, READY_UNASSIGNED);
    let mut now = NOW;
    age(&store, liveness::GRACE_SECS + 1);
    let mut gaps = Vec::new();
    for attempt in 1..=5 {
        let recorded = store
            .write(|db| {
                // The stop moved the task; the next failed recovery finds it active again.
                db.execute("UPDATE runtime_tasks SET state='EXECUTING',blocker=NULL WHERE task_id='t'", [])?;
                assert!(
                    matches!(liveness::due(db, "t", now)?, Due::Now { attempt: a } if a == attempt),
                    "attempt {attempt} is due"
                );
                let recovered = liveness::recover_tx(db, "t", now)?.unwrap();
                // Events carry real clock time; keep the recovery at the simulated instant.
                db.execute(
                    "UPDATE runtime_events SET created_at=strftime('%Y-%m-%dT%H:%M:%f+00:00',?,'unixepoch')
                     WHERE id=(SELECT max(id) FROM runtime_events WHERE type='TASK_LIVENESS_RECOVERY')",
                    [now],
                )?;
                // Right after a recovery nothing is due: no tight loop.
                db.execute("UPDATE runtime_tasks SET state='EXECUTING',blocker=NULL WHERE task_id='t'", [])?;
                assert!(liveness::recover_tx(db, "t", now)?.is_none());
                Ok(recovered)
            })
            .unwrap();
        gaps.push(recorded["next_gap_seconds"].as_i64().unwrap());
        assert_eq!(recorded["escalated"], attempt > liveness::ESCALATE_AFTER);
        now += gaps[gaps.len() - 1];
    }
    assert_eq!(gaps, vec![90, 180, 360, 720, 1440]);
    assert_eq!(liveness::gap_after(9), liveness::MAX_BACKOFF_SECS);
    store
        .write(|db| {
            let shown = liveness::exposed(db, "t")?.unwrap();
            assert_eq!(shown["owner"], true);
            assert!(shown["text"]
                .as_str()
                .unwrap()
                .contains("did not restore progress"));
            // Real progress ends both the count and the exposed reason.
            cortex_core::lifecycle::event_tx(db, "t", "WORKER_COMPLETED", json!({}))?;
            assert_eq!(liveness::attempts(db, "t")?, 0);
            assert!(liveness::exposed(db, "t")?.is_none());
            Ok(())
        })
        .unwrap();
}

#[test]
fn a_restart_finds_the_same_violation_from_the_store_alone() {
    let project = Project::new();
    {
        let store = setup(&project, READY_UNASSIGNED);
        age(&store, 600);
    }
    let reopened = project.open();
    reopened
        .write(|db| {
            assert!(liveness::recover_tx(db, "t", NOW)?.is_some());
            Ok(())
        })
        .unwrap();
}

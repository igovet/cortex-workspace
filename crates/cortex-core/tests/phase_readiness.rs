//! Claim, wake, conflict and owner-stop decisions against the same revision.
mod support;

use cortex_core::{
    lifecycle::{domain, event_tx, waits, TaskMachine},
    ownership::OwnerEpoch,
    scheduler::{claim_ready_tx, policy::*},
    Store,
};
use serde_json::json;
use support::Project;

fn stopped_sibling() -> (Project, Store, OwnerEpoch) {
    let project = Project::new();
    let store = project.open();
    let owner = TaskMachine::new(&store)
        .create("t", "goal", "owner")
        .unwrap();
    store.write(|db| {
        db.execute("UPDATE runtime_tasks SET state='EXECUTING',revision=1,plan_json='{}' WHERE task_id='t'", [])?;
        db.execute("INSERT INTO runtime_nodes VALUES ('t',1,'stopped','worker-backend-dev','Work','[]','[\"other\"]','execution','running','a',NULL)", [])?;
        domain::stop_assignment_tx(db, "t", "a", "owner stopped this worker")
    }).unwrap();
    (project, store, owner)
}

#[test]
fn delayed_outcome_review_survives_owner_stop_and_wakes() {
    let (_project, store, owner) = stopped_sibling();
    store.write(|db| {
        db.execute("INSERT INTO runtime_nodes VALUES ('t',1,'producer','worker-backend-dev','Work','[]','[\"x\"]','execution','completed','p',NULL)", [])?;
        db.execute("INSERT INTO runtime_nodes VALUES ('t',1,'_scoped','worker-code-reviewer','Review','[\"producer\"]','[\"x\"]','outcome_review','pending',NULL,NULL)", [])?;
        let policy = NativePolicy::default();
        let due = policy.now_seconds.ceil() + 3600.0;
        event_tx(db, "t", "ASSIGNMENT_RETRIED", json!({"revision":1,"node":"_scoped","retry_not_before":due}))?;
        assert!(!domain::owner_stopped_work_is_idle_tx(db, "t")?);
        assert!(claim_ready_tx(db, "t", &owner, "native", &policy)?.is_empty());
        assert_eq!(ready_retry_deadline_tx(db, "t", 1, "execution", due - 1.0)?, Some(due));
        assert_eq!(ready_retry_deadline_tx(db, "t", 1, "review", due - 1.0)?, None);
        assert_eq!(ready_retry_deadline_tx(db, "t", 1, "execution", due)?, None);
        let obstacles = claim_obstacles_tx(db, "t", policy.now_seconds)?;
        assert_eq!(obstacles[0]["node"], "_scoped");
        assert_eq!(obstacles[0]["reason"], "retry_backoff");
        event_tx(db, "t", "OWNER_RETRY_REQUESTED", json!({"revision":1}))?;
        assert_eq!(claim_ready_tx(db, "t", &owner, "native", &policy)?.len(), 1);
        assert!(!domain::owner_stopped_work_is_idle_tx(db, "t")?);
        db.execute("UPDATE runtime_nodes SET status='completed' WHERE node_id='_scoped'", [])?;
        assert!(domain::owner_stopped_work_is_idle_tx(db, "t")?);
        Ok(())
    }).unwrap();
}

#[test]
fn runtime_edges_and_held_waits_filter_conflicts_and_wakes() {
    let (_project, store, owner) = stopped_sibling();
    let writer = TaskMachine::new(&store)
        .create("w", "writer", "owner")
        .unwrap();
    store.write(|db| {
        db.execute("UPDATE runtime_tasks SET state='EXECUTING',revision=1 WHERE task_id='w'", [])?;
        db.execute("INSERT INTO runtime_nodes VALUES ('w',1,'writer','worker-backend-dev','Write','[]','[\"x\"]','execution','pending',NULL,NULL)", [])?;
        let policy = NativePolicy::default();
        assert_eq!(claim_ready_tx(db, "w", &writer, "native", &policy)?.len(), 1);
        db.execute("INSERT INTO runtime_nodes VALUES ('t',1,'consumer','worker-backend-dev','Work','[]','[\"x\"]','execution','pending',NULL,NULL)", [])?;
        assert_eq!(write_conflict_tx(db, "t")?.unwrap()["holder_task"], "w");
        event_tx(db, "t", "ASSIGNMENT_RETRIED", json!({"revision":1,"node":"consumer","retry_not_before":200}))?;
        let mut wait = json!({"wait_id":"handoff","task_id":"t","revision":1,
            "node_id":"consumer","kind":"dependency","status":"parked",
            "checkpoint":{"needed_result":"Observe the prerequisite"}});
        waits::change_tx(db, &mut wait)?;
        assert!(!domain::owner_stopped_work_is_idle_tx(db, "t")?);
        assert!(write_conflict_tx(db, "t")?.is_none());
        assert_eq!(ready_retry_deadline_tx(db, "t", 1, "execution", 100.0)?, None);
        assert_eq!(claim_obstacles_tx(db, "t", 100.0)?, [json!({"reason":"no_ready_nodes"})]);
        // Once the chosen producer is the stopped sibling, no independent
        // work remains. The producer edge is absent from the static plan.
        wait["producer"] = json!("stopped");
        wait["decision"] = json!("linked");
        waits::change_tx(db, &mut wait)?;
        assert!(domain::owner_stopped_work_is_idle_tx(db, "t")?);
        db.execute("UPDATE runtime_nodes SET status='completed' WHERE task_id='w'", [])?;
        assert!(claim_ready_tx(db, "t", &owner, "native", &policy)?.is_empty());
        Ok(())
    }).unwrap();
}

#[test]
fn scoped_review_reports_the_same_writer_that_blocks_claim() {
    let (_project, store, owner) = stopped_sibling();
    let writer = TaskMachine::new(&store)
        .create("w", "writer", "owner")
        .unwrap();
    store.write(|db| {
        db.execute("UPDATE runtime_tasks SET state='EXECUTING',revision=1 WHERE task_id='w'", [])?;
        db.execute("INSERT INTO runtime_nodes VALUES ('w',1,'writer','worker-backend-dev','Write','[]','[\"x\"]','execution','pending',NULL,NULL)", [])?;
        let policy = NativePolicy::default();
        assert_eq!(claim_ready_tx(db, "w", &writer, "native", &policy)?.len(), 1);
        db.execute("INSERT INTO runtime_nodes VALUES ('t',1,'_scoped','worker-code-reviewer','Review','[]','[\"x\"]','outcome_review','pending',NULL,NULL)", [])?;
        assert!(claim_ready_tx(db, "t", &owner, "native", &policy)?.is_empty());
        let conflict = write_conflict_tx(db, "t")?.unwrap();
        assert_eq!(conflict["holder_task"], "w");
        assert_eq!(conflict["node"], "_scoped");
        let blockers = claim_obstacles_tx(db, "t", policy.now_seconds)?;
        assert_eq!(blockers[0]["reason"], "held");
        assert_eq!(blockers[0]["holder_task"], "w");
        db.execute("UPDATE runtime_nodes SET status='completed' WHERE task_id='w'", [])?;
        assert!(write_conflict_tx(db, "t")?.is_none());
        assert_eq!(claim_ready_tx(db, "t", &owner, "native", &policy)?.len(), 1);
        Ok(())
    }).unwrap();
}

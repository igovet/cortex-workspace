mod support;
use cortex_core::{lifecycle::TaskMachine, OpenMode, Store, StoreChannel};
use std::time::Duration;
use support::*;

const OLD: &str = "2020-01-01T00:00:00.000000+00:00";
const IDLE: Duration = Duration::from_secs(3600);

fn task(s: &Store, id: &str, state: &str, updated: &str) {
    TaskMachine::new(s).create(id, "goal", "owner").unwrap();
    s.write(|db| {
        db.execute("UPDATE runtime_tasks SET state=?, updated_at=? WHERE task_id=?", (state, updated, id))?;
        db.execute("UPDATE tasks SET created_at=? WHERE id=?", (updated, id))?;
        for i in 0..5 {
            db.execute("INSERT INTO task_events(task_id,event_type,assignment_ref,dedup_key,payload_json,origin,created_at) VALUES (?,'progress','a',?,'{}','runtime','now')", (id, format!("k{i}")))?;
        }
        db.execute("INSERT INTO acp_host_sessions VALUES (?,?,?,'{}','{}','[]','now',NULL)", (format!("s-{id}"), s.key().root().to_str(), id))?;
        db.execute("INSERT INTO host_updates VALUES (?,1,'{}','now')", [format!("s-{id}")])?;
        Ok(())
    })
    .unwrap();
}
fn bind(s: &Store, id: &str) {
    let root = s.key().root().to_str().unwrap().to_owned();
    s.write(|db| {
        db.execute("INSERT OR IGNORE INTO workspace_projects VALUES ('p',?,'owner','now',1)", [&root])?;
        db.execute("INSERT INTO workspace_tasks(task_id,project_id,description,execution_id,created_at) VALUES ('w','p','d','x','now')", [])?;
        db.execute("INSERT INTO workspace_executions VALUES ('x','w',?,'display',1,1,'now')", [id])?;
        Ok(())
    })
    .unwrap();
}
fn exists(s: &Store, id: &str) -> bool {
    s.read(|db| Ok(db.query_row("SELECT (SELECT count(*) FROM tasks WHERE id=?1)+(SELECT count(*) FROM task_events WHERE task_id=?1)+(SELECT count(*) FROM runtime_tasks WHERE task_id=?1)+(SELECT count(*) FROM host_updates WHERE session_id='s-'||?1) ", [id], |r| r.get::<_, i64>(0))? > 0))
        .unwrap()
}

fn fixture() -> (Project, Store) {
    let p = Project::new();
    let s = p.open();
    task(&s, "gone-done", "COMPLETED", OLD);
    task(&s, "gone-paused", "PAUSED", OLD);
    task(&s, "gone-executing", "EXECUTING", OLD);
    task(&s, "live", "EXECUTING", OLD);
    task(&s, "recent", "PAUSED", &cortex_core::now());
    task(&s, "bound", "COMPLETED", OLD);
    bind(&s, "bound");
    let boot = std::fs::read_to_string("/proc/sys/kernel/random/boot_id").unwrap_or_default();
    s.write(|db| {
        db.execute("INSERT INTO attempt_process_registry(attempt_id,task_id,role,pid,pgid,start_ticks,boot_id,launch_command_digest,recorded_at) VALUES ('a','live','worker',1,1,'1',?,'d','now')", [boot.trim()])?;
        Ok(())
    })
    .unwrap();
    (p, s)
}

#[test]
fn dry_run_counts_by_state_and_changes_nothing() {
    let (_p, s) = fixture();
    let report = s.purge_unbound_tasks(true, 8, IDLE).unwrap();
    assert_eq!(report.candidates, 3);
    assert_eq!(report.by_state["PAUSED"], 1);
    assert_eq!(report.by_state["COMPLETED"], 1);
    assert_eq!(report.by_state["EXECUTING"], 1);
    assert_eq!(report.bound_untouched, 1);
    assert_eq!(report.deleted, 0);
    for id in [
        "gone-done",
        "gone-paused",
        "gone-executing",
        "live",
        "recent",
        "bound",
    ] {
        assert!(exists(&s, id), "{id}");
    }
}

#[test]
fn deletes_unbound_tasks_with_dependents_and_keeps_bound_live_and_recent() {
    let (_p, s) = fixture();
    let report = s.purge_unbound_tasks(false, 8, IDLE).unwrap();
    assert_eq!(report.deleted, 3);
    for id in ["gone-done", "gone-paused", "gone-executing"] {
        assert!(!exists(&s, id), "{id} remained");
    }
    for id in ["live", "recent", "bound"] {
        assert!(exists(&s, id), "{id} was deleted");
    }
    let mut kept: Vec<_> = report.retained.clone();
    kept.sort();
    assert_eq!(
        kept,
        vec![
            ("live".into(), "live_process".into()),
            ("recent".into(), "recently_active".into())
        ]
    );
    // A second run has nothing left to delete.
    assert_eq!(s.purge_unbound_tasks(false, 8, IDLE).unwrap().deleted, 0);
}

#[test]
fn batches_are_bounded_and_space_is_reclaimed() {
    let (_p, s) = fixture();
    let first = s.purge_unbound_tasks(false, 2, IDLE).unwrap();
    assert_eq!((first.deleted, first.more), (2, true));
    let second = s.purge_unbound_tasks(false, 2, IDLE).unwrap();
    assert_eq!((second.deleted, second.more), (1, false));
    let (before, after) = s.reclaim_space().unwrap();
    assert!(after <= before);
}

#[test]
fn dry_run_counts_while_another_handle_holds_the_store_but_deletion_is_refused() {
    let (p, held) = fixture();
    // A running service keeps the store open; a read-only open still counts.
    let reader = Store::read_for_workspace_retention(p.key()).unwrap();
    let report = reader.count_unbound_tasks(IDLE).unwrap();
    assert_eq!((report.candidates, report.bound_untouched), (3, 1));
    // The read-only handle never deletes, and the exclusive lock is unavailable.
    assert!(reader.purge_unbound_tasks(false, 8, IDLE).is_err());
    let other = Store::open_for_workspace_retention(p.key()).unwrap();
    let error = other.purge_unbound_tasks(false, 8, IDLE).unwrap_err();
    assert_eq!(error.code(), "busy");
    assert!(exists(&held, "gone-done"));
}

#[test]
fn a_store_returned_to_its_checkout_is_found_through_the_home_project_key() {
    use cortex_core::store::{administration, migration, StoreRoot};
    let project = Project::new();
    let state = Project::new();
    let root = StoreRoot::new(&state.0, StoreChannel::Release).unwrap();
    let key = root.project_key(&project.0).unwrap();
    let store = Store::open(key.clone(), OpenMode::Initialize).unwrap();
    task(&store, "old-unbound", "COMPLETED", OLD);
    task(&store, "old-bound", "COMPLETED", OLD);
    bind(&store, "old-bound");
    drop(store);
    let listed = administration::list(&root).unwrap();
    assert_eq!(listed.len(), 1);
    migration::return_to_project(&key, &listed[0].store_id, true).unwrap();
    // Returned: it no longer appears in the home listing but the same key still resolves it.
    assert!(administration::list(&root).unwrap().is_empty());
    assert!(project.0.join(".cortex/.returned-store.json").is_file());
    let reader = Store::read_for_workspace_retention(root.project_key(&project.0).unwrap()).unwrap();
    assert_eq!(reader.key().directory(), project.0.join(".cortex"));
    let report = reader.count_unbound_tasks(IDLE).unwrap();
    assert_eq!((report.candidates, report.bound_untouched), (1, 1));
    drop(reader);
    let writer = Store::open_for_workspace_retention(root.project_key(&project.0).unwrap()).unwrap();
    assert_eq!(writer.purge_unbound_tasks(false, 8, IDLE).unwrap().deleted, 1);
    assert!(exists(&writer, "old-bound"));
    assert!(!exists(&writer, "old-unbound"));
}

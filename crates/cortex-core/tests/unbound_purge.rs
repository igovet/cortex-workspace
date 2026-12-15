mod support;
use cortex_core::{
    lifecycle::TaskMachine, store::executor::StoreExecutor, OpenMode, Store, StoreChannel,
};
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
        let session = format!("s-{id}");
        let stored = cortex_core::store::journal::store_body(db, &session, 1, "update", "{}")?;
        db.execute("INSERT INTO host_updates VALUES (?,1,?,'now')", (&session, stored))?;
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
    let journals = s.key().directory().join("history-jsonl");
    assert_eq!(std::fs::read_dir(journals).unwrap().count(), 3);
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
fn unbound_file_store_purge_preserves_store_and_refreshes_open_reader() {
    let project = Project::new();
    let key = project.key();
    drop(StoreExecutor::open_workspace(key.clone()).unwrap());
    let reader = Store::read_for_workspace_retention(key.clone()).unwrap();
    assert_eq!(reader.count_unbound_tasks(IDLE).unwrap().candidates, 0);

    let writer = Store::open_for_workspace_retention(key.clone()).unwrap();
    task(&writer, "file-state", "COMPLETED", OLD);
    task(&writer, "bound", "COMPLETED", OLD);
    bind(&writer, "bound");
    let report = reader.count_unbound_tasks(IDLE).unwrap();
    assert_eq!((report.candidates, report.bound_untouched), (1, 1));

    let report = writer.purge_unbound_tasks(false, 8, IDLE).unwrap();
    assert_eq!(report.deleted, 1);
    assert!(key.directory().join("file-state").is_dir());
    let journals = key.directory().join("history-jsonl");
    assert_eq!(std::fs::read_dir(journals).unwrap().count(), 1);
    drop(writer);

    let reopened = Store::read_for_workspace_retention(key).unwrap();
    for store in [&reader, &reopened] {
        assert!(!exists(store, "file-state"));
        assert!(exists(store, "bound"));
    }
}

#[test]
fn unbound_file_store_purge_removes_peer_bodies_at_either_endpoint() {
    use sha2::{Digest, Sha256};
    let project = Project::new();
    let key = project.key();
    let store = project.open();
    task(&store, "expired", "COMPLETED", OLD);
    for id in ["first", "second"] {
        task(&store, id, "PAUSED", &cortex_core::now());
    }
    store
        .write(|db| {
            for (id, from, to) in [
                ("incoming", "first", "expired"),
                ("outgoing", "expired", "second"),
                ("unrelated", "first", "second"),
            ] {
                db.execute(
                "INSERT INTO peer_messages(message_id,request_key,source_task_id,source_attempt_id,
                    source_channel_id,source_owner_epoch,target_task_id,kind,body,state,created_at)
                 VALUES (?1,?1,?2,'attempt','channel',1,?3,'inform','body','pending','now')",
                (id, from, to),
            )?;
            }
            Ok(())
        })
        .unwrap();
    drop(store);
    drop(StoreExecutor::open_workspace(key.clone()).unwrap());
    let store = Store::open_for_workspace_retention(key.clone()).unwrap();
    let journal = |id: &str| {
        let hash = format!("{:x}", Sha256::digest(id.as_bytes()));
        key.directory()
            .join("history-jsonl")
            .join(format!("peer-{hash}.jsonl"))
    };
    for id in ["incoming", "outgoing", "unrelated"] {
        assert!(journal(id).is_file());
    }
    assert_eq!(
        store.purge_unbound_tasks(false, 8, IDLE).unwrap().deleted,
        1
    );
    assert!(!journal("incoming").exists());
    assert!(!journal("outgoing").exists());
    assert!(journal("unrelated").is_file());
    assert_eq!(count(&store, "peer_messages"), 1);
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
fn a_project_local_store_is_found_in_place_and_after_its_relocation_through_the_home_project_key() {
    use cortex_core::{
        store::{administration, StoreRoot},
        ProjectKey,
    };
    let project = Project::new();
    let state = Project::new();
    let root = StoreRoot::new(&state.0, StoreChannel::Release).unwrap();
    let key = root.project_key(&project.0).unwrap();
    let local = Store::open(
        ProjectKey::new(key.root(), key.channel()).unwrap(),
        OpenMode::Initialize,
    )
    .unwrap();
    task(&local, "old-unbound", "COMPLETED", OLD);
    task(&local, "old-bound", "COMPLETED", OLD);
    bind(&local, "old-bound");
    drop(local);
    // Still project-local: read-only retention resolves it in place.
    let reader = Store::read_for_workspace_retention(key.clone()).unwrap();
    assert_eq!(reader.key().directory(), project.0.join(".cortex"));
    drop(reader);
    // The next initializing open moves it to the state root.
    drop(Store::open(key.clone(), OpenMode::Initialize).unwrap());
    assert_eq!(administration::list(&root).unwrap().len(), 1);
    let reader = Store::read_for_workspace_retention(key.clone()).unwrap();
    assert_eq!(reader.key().directory(), key.home_directory().unwrap());
    let report = reader.count_unbound_tasks(IDLE).unwrap();
    assert_eq!((report.candidates, report.bound_untouched), (1, 1));
    drop(reader);
    let writer = Store::open_for_workspace_retention(key).unwrap();
    assert_eq!(
        writer.purge_unbound_tasks(false, 8, IDLE).unwrap().deleted,
        1
    );
    assert!(exists(&writer, "old-bound"));
    assert!(!exists(&writer, "old-unbound"));
}

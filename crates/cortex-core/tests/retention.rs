mod support;
use cortex_core::{
    store::{documents::Publisher, executor::StoreExecutor, locks::AccessLock},
    OpenMode, Store,
};
use serde_json::json;
use std::{fs, os::unix::fs::symlink, time::Duration};
use support::{count, Project};

fn setup(runtime: bool) -> (Project, Store) {
    setup_as(runtime.then_some("runtime"))
}

fn setup_as(runtime: Option<&str>) -> (Project, Store) {
    let p = Project::new();
    let s = p.open();
    s.write(|db|{
        db.execute("INSERT INTO workspace_projects VALUES ('p',?,'owner','now',1)",[p.0.to_str()])?;
        for task in ["draft","other"] {
            db.execute("INSERT INTO workspace_tasks(task_id,project_id,description,created_at) VALUES (?,'p','Fixture','now')",[task])?;
            db.execute("INSERT INTO workspace_task_options VALUES (?,'{}')",[task])?;
        }
        if let Some(runtime) = runtime {
            db.execute("INSERT INTO tasks VALUES (?,?,'now')",(runtime,p.0.to_str()))?;
            db.execute("INSERT INTO runtime_tasks(task_id,state,goal,created_at,updated_at) VALUES (?,'COMPLETED','Fixture','now','now')",[runtime])?;
            db.execute("INSERT INTO workspace_executions VALUES ('execution','draft',?,'session',1,1,'now')",[runtime])?;
            db.execute("UPDATE workspace_tasks SET execution_id='execution' WHERE task_id='draft'",[])?;
        }
        Ok(())
    }).unwrap();
    (p, s)
}
#[test]
fn scheduled_archive_requires_age_positive_closure_and_quiet_exact_execution() {
    const DAY: u64 = 86_400_000;
    let archive = json!({
        "status":"done","work":"merged","doneAt":1,
        "archive":{"at":2,"previousStatus":"done"}
    });
    let due = 2 + 30 * DAY;
    for case in [
        "eligible",
        "failed_closed",
        "cancelled_closed",
        "young",
        "unclosed",
        "active",
        "paused",
        "blocked",
        "waiting",
        "loaded",
        "unknown_start",
        "foreign_root",
        "wrong_execution",
        "adapter_only",
        "unsettled",
        "busy",
        "reserved_namespace",
    ] {
        let (p, s) = setup_as(if case == "reserved_namespace" {
            Some(".migration-backups")
        } else {
            (case != "adapter_only").then_some("t_00000000000000000000000000000001")
        });
        let store = Store::open_for_workspace_retention(s.key().clone()).unwrap();
        let mut record = archive.clone();
        if case == "unclosed" {
            record["status"] = json!("ready_to_merge");
        }
        if case != "adapter_only" && case != "reserved_namespace" {
            s.write(|db| {
                db.execute("INSERT INTO task_owners VALUES ('t_00000000000000000000000000000001','owner',1,'now')", [])?;
                db.execute(
                    "INSERT INTO acp_host_sessions VALUES ('session',?,'t_00000000000000000000000000000001','{\"name\":\"cortex-native\"}','{}','[]','now',NULL)",
                    [p.0.to_str()],
                )?;
                let stored = cortex_core::store::journal::store_body(db, "session", 1, "text", "private")?;
                db.execute("INSERT INTO host_transcript(session_id,seq,kind,text,created_at) VALUES ('session',1,'user_message',?,'now')",[stored])?;
                let tool = json!({"sessionUpdate":"tool_call","toolCallId":"attempt-a:read"});
                let tool = cortex_core::store::journal::DisplayUpdate::new(&tool);
                let stored = tool.store_worker(db, "session", 3, "attempt-a")?;
                db.execute("INSERT INTO host_updates VALUES ('session',3,?,'now')", [stored])?;
                tool.store_worker(db, "unrelated-session", 1, "attempt-a")?;
                let tool = json!({"sessionUpdate":"tool_call","toolCallId":"attempt-b:read"});
                // This append has no index entry for retention to discover.
                cortex_core::store::journal::DisplayUpdate::new(&tool)
                    .store_worker(db, "session", 4, "attempt-b")?;
                match case {
                    "active" | "paused" | "blocked" | "waiting" | "failed_closed" | "cancelled_closed" => {
                        let state = match case {
                            "active" => "EXECUTING",
                            "paused" => "PAUSED",
                            "blocked" => "BLOCKED",
                            "waiting" => "WAITING_USER",
                            "failed_closed" => "FAILED",
                            _ => "CANCELLED",
                        };
                        db.execute("UPDATE runtime_tasks SET state=?", [state])?;
                    }
                    "loaded" => {
                        db.execute("INSERT INTO acp_host_sessions VALUES ('loaded',?,'t_00000000000000000000000000000001','{\"name\":\"cortex-rust-acp\"}','{}','[]','now',NULL)", [p.0.to_str()])?;
                    }
                    "unknown_start" => {
                        db.execute("INSERT INTO workspace_starts VALUES ('execution','draft','p','owner','request','owner','source','unknown',1,'now')", [])?;
                    }
                    "foreign_root" => {
                        db.execute("UPDATE tasks SET project_root='/foreign' WHERE id='t_00000000000000000000000000000001'", [])?;
                    }
                    "wrong_execution" => {
                        db.execute("UPDATE workspace_tasks SET execution_id='other-execution' WHERE task_id='draft'", [])?;
                    }
                    "unsettled" => {
                        db.execute("INSERT INTO delegation_provisioning(idempotency_key,task_id,role_id,step,status,owner_epoch,created_at,updated_at) VALUES ('pending','t_00000000000000000000000000000001','orchestrator','ready','ready',1,'now','now')", [])?;
                    }
                    _ => {}
                }
                Ok(())
            }).unwrap();
            // Purge must also unlink a stream that was never published.
            cortex_core::store::journal::stream::append(
                &s.key().directory(),
                "session",
                2,
                "reply",
                "private",
                "now",
            )
            .unwrap();
        }
        let busy = (case == "busy").then(|| {
            AccessLock::acquire(
                &s.key().directory().join(".access.lock"),
                false,
                false,
                Duration::ZERO,
            )
            .unwrap()
        });
        let draft = (case == "eligible").then(|| {
            Publisher::new(&s)
                .create_draft(
                    "t_00000000000000000000000000000001",
                    "owner",
                    "implementation",
                    "expire",
                )
                .unwrap()
                .draft_path
        });
        let backup = s
            .key()
            .directory()
            .join(".migration-backups")
            .join("sentinel");
        fs::create_dir_all(backup.parent().unwrap()).unwrap();
        fs::write(&backup, b"keep").unwrap();

        let at = if case == "young" { due - 1 } else { due };
        let deleted = store.purge_expired_workspace_archive("p", "draft", &record, at, 30);
        let expected = matches!(case, "eligible" | "failed_closed" | "cancelled_closed");
        assert_eq!(deleted.is_ok(), expected, "{case}: {deleted:?}");
        assert_eq!(
            count(&s, "workspace_tasks"),
            if expected { 1 } else { 2 },
            "{case}"
        );
        assert_eq!(count(&s, "pending_deletions"), 0, "{case}");
        assert_eq!(fs::read(backup).unwrap(), b"keep");
        if !matches!(case, "adapter_only" | "reserved_namespace") {
            let journals = s.key().directory().join("history-jsonl");
            assert_eq!(
                fs::read_dir(journals).unwrap().count(),
                if expected { 1 } else { 5 },
                "{case}"
            );
        }
        if let Some(draft) = draft {
            assert!(!draft.exists());
        }
        if case == "busy" {
            drop(busy);
            store
                .purge_expired_workspace_archive("p", "draft", &record, at, 30)
                .unwrap();
        }
    }
}

#[test]
fn draft_and_settled_runtime_purge_are_exact_and_emit_public_removal() {
    for runtime in [false, true] {
        let (_p, s) = setup(runtime);
        let published = if runtime {
            let pubr = Publisher::new(&s);
            Some(
                pubr.create_draft("runtime", "owner", "implementation", "create")
                    .unwrap(),
            )
        } else {
            None
        };
        let result = s.purge_workspace_task("p", "draft", true).unwrap();
        assert_eq!(result["deleted"], true);
        assert!(matches!(
            result["vacuum_status"].as_str(),
            Some("completed" | "not_needed")
        ));
        assert_eq!(count(&s, "workspace_tasks"), 1);
        assert_eq!(count(&s, "workspace_task_options"), 1);
        assert_eq!(count(&s, "runtime_tasks"), 0);
        assert_eq!(count(&s, "tasks"), 0);
        assert_eq!(count(&s, "pending_deletions"), 0);
        if let Some(d) = published {
            assert!(!d.draft_path.exists());
        }
        s.read(|db| {
            let n: i64 = db.query_row(
                "SELECT count(*) FROM workspace_outbox WHERE entity_id='draft' AND kind='task'",
                [],
                |r| r.get(0),
            )?;
            assert!(n > 0);
            assert!(db
                .prepare("PRAGMA foreign_key_check")?
                .query([])?
                .next()?
                .is_none());
            Ok(())
        })
        .unwrap();
        assert_eq!(
            s.purge_workspace_task("p", "draft", true)
                .unwrap_err()
                .code(),
            "not_found"
        );
    }
}

#[test]
fn transaction_worker_stream_reopens_and_purges_with_its_task() {
    use cortex_core::store::journal::{is_reference, resolve, DisplayUpdate};
    use sha2::{Digest, Sha256};
    let (project, legacy) = setup(true);
    drop(legacy);
    let key = project.key();
    drop(StoreExecutor::open_workspace(key.clone()).unwrap());
    let store = project.open();
    let dir = key.directory().join("history-jsonl");
    let tool = json!({"sessionUpdate":"tool_call_update","toolCallId":"a:call",
        "rawOutput":"private result"});
    store.write(|db| {
        db.execute("INSERT INTO acp_host_sessions VALUES ('session',?,'runtime','{}','{}','[]','now',NULL)",
            [project.0.to_str()])?;
        DisplayUpdate::new(&tool).store_worker(db, "session", 0, "a")?;
        DisplayUpdate::new(&tool).store_worker(db, "other-session", 0, "a")?;
        Ok(())
    }).unwrap();
    let name = |session: &str| {
        dir.join(format!(
            "{:x}-{:x}.jsonl",
            Sha256::digest(session.as_bytes()),
            Sha256::digest(b"a")
        ))
    };
    let held = fs::File::open(name("session")).unwrap();
    held.lock().unwrap();
    for seq in 1..=2 {
        store
            .write(|db| {
                let raw = DisplayUpdate::new(&tool).store_worker(db, "session", seq, "a")?;
                assert!(is_reference("update", &raw));
                assert!(!raw.contains("private result"));
                db.execute(
                    "INSERT INTO host_updates VALUES ('session',?,?, 'now')",
                    (seq, raw),
                )?;
                Ok(())
            })
            .unwrap();
    }
    assert_eq!(fs::read_dir(&dir).unwrap().count(), 3);
    drop(held);
    drop(store);
    let store = project.open();
    store
        .read(|db| {
            for seq in 1..=2 {
                let raw: String = db.query_row(
                    "SELECT update_json FROM host_updates WHERE seq=?",
                    [seq],
                    |row| row.get(0),
                )?;
                assert!(resolve(db, "session", seq + 1, "update", raw.clone()).is_err());
                assert_eq!(
                    resolve(db, "session", seq, "update", raw)?,
                    tool.to_string()
                );
            }
            Ok(())
        })
        .unwrap();
    store.purge_workspace_task("p", "draft", true).unwrap();
    assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
    assert!(name("other-session").exists());
}

#[test]
fn workspace_file_store_purge_retires_old_generation_and_survives_reopen() {
    let (project, legacy) = setup(true);
    let draft = Publisher::new(&legacy)
        .create_draft("runtime", "owner", "implementation", "create")
        .unwrap()
        .draft_path;
    drop(legacy);

    let key = project.key();
    drop(StoreExecutor::open_workspace(key.clone()).unwrap());
    let state_dir = key.directory().join("file-state");
    let mut generations = fs::read_dir(&state_dir).unwrap();
    let old_generation = generations.next().unwrap().unwrap().path();
    assert!(generations.next().is_none());
    let reader = Store::read_for_workspace_retention(key.clone()).unwrap();
    assert_eq!(count(&reader, "workspace_tasks"), 2);

    let writer = Store::open_for_workspace_retention(key.clone()).unwrap();
    let result = writer.purge_workspace_task("p", "draft", true).unwrap();
    assert_eq!(result["deleted"], true);
    assert_eq!(result["vacuum_status"], "not_needed");
    assert!(!draft.exists());
    assert!(!old_generation.exists());
    assert_eq!(fs::read_dir(state_dir).unwrap().count(), 1);
    drop(writer);

    let reopened = Store::read_for_workspace_retention(key).unwrap();
    for store in [&reader, &reopened] {
        store
            .read(|db| {
                let task: String =
                    db.query_row("SELECT task_id FROM workspace_tasks", [], |row| row.get(0))?;
                assert_eq!(task, "other");
                Ok(())
            })
            .unwrap();
        assert_eq!(count(store, "workspace_tasks"), 1);
        assert_eq!(count(store, "tasks"), 0);
        assert_eq!(count(store, "pending_deletions"), 0);
    }
}

#[test]
fn retention_never_removes_active_foreign_or_symlink_sources_and_replays_only_its_intent() {
    let (_p, s) = setup(true);
    assert_eq!(
        s.purge_workspace_task("foreign", "draft", false)
            .unwrap_err()
            .code(),
        "not_found"
    );
    s.write(|db| {
        db.execute("UPDATE runtime_tasks SET state='PAUSED'", [])?;
        Ok(())
    })
    .unwrap();
    assert_eq!(
        s.purge_workspace_task("p", "draft", false)
            .unwrap_err()
            .code(),
        "active_execution"
    );
    assert_eq!(count(&s, "pending_deletions"), 0);
    s.write(|db| {
        db.execute("UPDATE runtime_tasks SET state='COMPLETED'", [])?;
        Ok(())
    })
    .unwrap();
    let d = Publisher::new(&s)
        .create_draft("runtime", "owner", "general", "create")
        .unwrap();
    let outside = s.key().root().join("owner.txt");
    fs::write(&outside, "keep").unwrap();
    fs::remove_file(&d.draft_path).unwrap();
    symlink(&outside, &d.draft_path).unwrap();
    assert!(s.purge_workspace_task("p", "draft", false).is_err());
    assert_eq!(count(&s, "pending_deletions"), 1);
    assert_eq!(fs::read_to_string(&outside).unwrap(), "keep");
    assert_eq!(count(&s, "runtime_tasks"), 1);
    fs::remove_file(&d.draft_path).unwrap();
    assert_eq!(
        s.purge_workspace_task("p", "draft", false).unwrap()["deleted"],
        true
    );
    assert_eq!(fs::read_to_string(&outside).unwrap(), "keep");
}
#[test]
fn owner_purge_waits_for_a_short_reader_before_checking_the_task() {
    let (_project, store) = setup(false);
    let reader = AccessLock::acquire(
        &store.key().directory().join(".access.lock"),
        false,
        false,
        Duration::ZERO,
    )
    .unwrap();
    let release = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(50));
        drop(reader);
    });
    let result = store.purge_workspace_task("p", "draft", false);
    release.join().unwrap();
    assert_eq!(result.unwrap()["deleted"], true);
    assert_eq!(count(&store, "workspace_tasks"), 1);
    assert_eq!(count(&store, "pending_deletions"), 0);
}

#[test]
fn exclusive_access_and_unknown_starts_refuse_without_initializing_or_mutating() {
    let (p, s) = setup(false);
    let reader = Store::open(p.key(), OpenMode::LiveReadOnly).unwrap();
    assert_eq!(
        reader
            .purge_workspace_task("p", "draft", false)
            .unwrap_err()
            .code(),
        "inspection_read_only"
    );
    let lock = AccessLock::acquire(
        &s.key().directory().join(".access.lock"),
        false,
        false,
        Duration::ZERO,
    )
    .unwrap();
    assert_eq!(
        s.purge_workspace_task("p", "draft", false)
            .unwrap_err()
            .code(),
        "busy"
    );
    drop(lock);
    s.write(|db|{
        db.execute("INSERT INTO workspace_starts VALUES ('e','draft','p','owner','r','origin','event','unknown',1,'now')",[])?;
        Ok(())
    }).unwrap();
    assert_eq!(
        s.purge_workspace_task("p", "draft", false)
            .unwrap_err()
            .code(),
        "active_execution"
    );
    assert_eq!(count(&s, "workspace_tasks"), 2);
    assert_eq!(count(&s, "pending_deletions"), 0);
}
#[test]
fn adapter_reclamation_reports_busy_without_disguising_committed_deletion() {
    let (_p, s) = setup(false);
    let observer = rusqlite::Connection::open(s.key().database()).unwrap();
    observer
        .execute_batch("BEGIN; SELECT count(*) FROM workspace_tasks;")
        .unwrap();
    let result = s.purge_workspace_task("p", "draft", true).unwrap();
    assert_eq!(result["deleted"], true);
    assert_eq!(result["vacuum_status"], "failed");
    assert_eq!(
        result["vacuum_error"],
        "space reclamation failed; deletion remains committed"
    );
    assert_eq!(count(&s, "workspace_tasks"), 1);
    assert_eq!(count(&s, "workspace_task_options"), 1);
    assert_eq!(
        s.purge_workspace_task("p", "draft", true)
            .unwrap_err()
            .code(),
        "not_found"
    );
    observer.execute_batch("ROLLBACK").unwrap();
}

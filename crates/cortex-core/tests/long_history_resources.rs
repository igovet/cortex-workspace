#![cfg(target_os = "linux")]

mod support;

use cortex_core::{
    lifecycle::TaskMachine,
    projections::ProjectionReader,
    store::{executor::StoreExecutor, journal},
    OpenMode, ProjectKey, Store, StoreChannel,
};
use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{fs, io::Write, os::unix::fs::MetadataExt, path::Path, process::Command, time::Instant};
use support::Project;
use workspace_protocol::{
    core::{CoreQuery, Page},
    read::{HistoryRow, QueryReply, ReadPage},
};

const MIB: u64 = 1024 * 1024;
const SHORT: i64 = 256;
const LONG: i64 = 8192;
const VISIBLE: i64 = 32;
const PAGE: u16 = 8;
const AT: &str = "2026-11-11T00:00:00Z";
const CHILD_PHASE: &str = "CORTEX_LONG_HISTORY_TEST_PHASE";

fn key(root: &Path) -> ProjectKey {
    ProjectKey::new(root, StoreChannel::Dev).unwrap()
}

fn visible_body(seq: i64) -> String {
    format!("Owner retained message {seq}")
}

fn seed(root: &Path, rows: i64) {
    let store = Store::open(key(root), OpenMode::Initialize).unwrap();
    TaskMachine::new(&store)
        .create(
            "runtime",
            "Preserve conversation through activation",
            "owner",
        )
        .unwrap();
    store.write(|db| {
        db.execute("INSERT INTO workspace_projects VALUES ('p',?,'owner',?,1)", (root.to_str(), AT))?;
        db.execute("INSERT INTO acp_host_sessions VALUES ('session',?,'runtime','{}','{}','[]',?,NULL)", (root.to_str(), AT))?;
        db.execute("INSERT INTO workspace_tasks(task_id,project_id,description,version,execution_id,created_at)
                    VALUES ('task','p','Long conversation',1,'execution',?)", [AT])?;
        db.execute("INSERT INTO workspace_executions VALUES ('execution','task','runtime','session',1,1,?)", [AT])?;
        Ok(())
    }).unwrap();

    // Format-12 inline rows, with large messages and terminal output in the
    // old range. Leave short owner messages in the visible range.
    let payload = "Collected terminal output for a completed step.\n".repeat(176);
    for start in (0..rows).step_by(128) {
        store.write(|db| {
            let mut text = db.prepare("INSERT INTO host_transcript(session_id,seq,kind,text,created_at) VALUES ('session',?,?,?,?)")?;
            let mut update = db.prepare("INSERT INTO host_updates VALUES ('session',?,?,?)")?;
            for seq in start..(start + 128).min(rows) {
                if seq >= rows - VISIBLE {
                    text.execute((seq, "user_message", visible_body(seq), AT))?;
                } else if seq % 2 == 0 {
                    text.execute((seq, "agent_message", format!("Retained message {seq}\n{payload}"), AT))?;
                } else {
                    let body = json!({
                        "sessionUpdate": "tool_call_update",
                        "toolCallId": format!("command-{seq}"),
                        "status": "completed",
                        "rawOutput": payload,
                    });
                    update.execute((seq, body.to_string(), AT))?;
                }
            }
            Ok(())
        }).unwrap();
    }
}

fn history(
    reader: &ProjectionReader,
    operation: impl FnOnce(Page) -> CoreQuery,
    cursor: Option<String>,
) -> ReadPage<HistoryRow> {
    let reply = reader
        .query(operation(Page {
            target: "task".into(),
            cursor,
            limit: PAGE,
        }))
        .unwrap();
    let QueryReply::History(page) = reply.data else {
        panic!("missing conversation page");
    };
    page
}

fn assert_window(page: &ReadPage<HistoryRow>, first: i64) {
    assert_eq!(page.items.len(), usize::from(PAGE));
    for (offset, row) in page.items.iter().enumerate() {
        let seq = first + offset as i64;
        assert_eq!(row.sequence.get(), seq + 1);
        assert_eq!(row.text.as_deref(), Some(visible_body(seq).as_str()));
    }
}

fn read_visible(
    root: &Path,
    cache: &Path,
    rows: i64,
    old_body_corrupt: bool,
    metrics: &mut Metrics,
) {
    let start = Instant::now();
    let store = Store::open(key(root), OpenMode::LiveReadOnly).unwrap();
    let reader = ProjectionReader::new(store, "p".into(), "owner".into()).unwrap();
    metrics.open_us = start.elapsed().as_micros() as u64;
    metrics.measure_scratch(cache);

    let start = Instant::now();
    let tail = history(&reader, CoreQuery::HistoryTailCompact, None);
    let earlier = history(&reader, CoreQuery::HistoryEarlier, tail.prev_cursor.clone());
    metrics.visible_pages_us = start.elapsed().as_micros() as u64;
    assert!(tail.prev_cursor.is_some());
    assert_window(&tail, rows - i64::from(PAGE));
    assert_window(&earlier, rows - 2 * i64::from(PAGE));
    if old_body_corrupt {
        let error = reader
            .query(CoreQuery::History(Page {
                target: "task".into(),
                cursor: None,
                limit: PAGE,
            }))
            .unwrap_err();
        assert_eq!(error.code(), "journal_digest_mismatch");
    } else {
        let first = history(&reader, CoreQuery::History, None);
        let text = first.items.first().unwrap().text.as_deref().unwrap();
        assert!(text.contains("Retained message 0"));
        assert!(text.contains("Collected terminal output"));
    }
}

fn assert_durable_migration(root: &Path) {
    let durable = Connection::open_with_flags(
        key(root).database(),
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .unwrap();
    let version: i64 = durable
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .unwrap();
    assert_eq!(version, 13);
    let migrations: i64 = durable
        .query_row(
            "SELECT count(*) FROM format_history WHERE from_version=12 AND to_version=13",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(migrations, 1);
}

fn assert_reference_rows(store: &Store, rows: i64) {
    store
        .read(|db| {
            for (table, column, kind, expected) in [
                ("host_transcript", "text", "text", (rows + VISIBLE) / 2),
                (
                    "host_updates",
                    "update_json",
                    "update",
                    (rows - VISIBLE) / 2,
                ),
            ] {
                let mut query = db.prepare(&format!("SELECT {column} FROM {table}"))?;
                let mut records = query.query([])?;
                let mut count = 0;
                while let Some(record) = records.next()? {
                    let raw: String = record.get(0)?;
                    assert!(journal::is_reference(kind, &raw));
                    count += 1;
                }
                assert_eq!(count, expected);
            }
            Ok(())
        })
        .unwrap();
}

fn allocated_bytes(path: &Path) -> u64 {
    disk_usage(path).0
}

fn disk_usage(path: &Path) -> (u64, u64) {
    let meta = path.symlink_metadata().unwrap();
    assert!(meta.is_file() || meta.is_dir());
    let mut total = meta.blocks() * 512;
    let mut history_index = 0;
    if meta.is_dir() {
        for entry in fs::read_dir(path).unwrap() {
            let (bytes, index_bytes) = disk_usage(&entry.unwrap().path());
            total += bytes;
            history_index += index_bytes;
        }
    } else if path.file_name().is_some_and(|name| name == "history.index") {
        history_index = total;
    }
    (total, history_index)
}

fn peak_rss_bytes() -> u64 {
    fs::read_to_string("/proc/self/status")
        .unwrap()
        .lines()
        .find_map(|line| line.strip_prefix("VmHWM:"))
        .unwrap()
        .split_whitespace()
        .next()
        .unwrap()
        .parse::<u64>()
        .unwrap()
        * 1024
}

// Linux counts the bytes submitted to write syscalls, even when the kernel
// serves them in memory. Report that separately from allocated blocks.
fn process_writes() -> (u64, u64) {
    let io = fs::read_to_string("/proc/self/io").unwrap();
    let number = |name| -> u64 {
        io.lines()
            .find_map(|line| line.strip_prefix(name))
            .unwrap()
            .trim()
            .parse()
            .unwrap()
    };
    (number("wchar:"), number("syscw:"))
}

#[derive(Debug, Default, Deserialize, Serialize)]
struct Metrics {
    rss_bytes: u64,
    scratch_bytes: u64,
    history_index_bytes: u64,
    open_us: u64,
    visible_pages_us: u64,
    write_bytes: u64,
    write_calls: u64,
}

impl Metrics {
    fn measure_scratch(&mut self, cache: &Path) {
        (self.scratch_bytes, self.history_index_bytes) = disk_usage(cache);
    }
}

// Each phase has a separate process peak and an empty journal read cache.
// The parent keeps ownership of the fixture and all subprocess output.
fn run_phase(root: &Path, cache: &Path, rows: i64, phase: &str) -> Metrics {
    let result = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "history_resource_child",
            "--ignored",
            "--nocapture",
        ])
        .env(CHILD_PHASE, phase)
        .env("CORTEX_LONG_HISTORY_TEST_ROOT", root)
        .env("CORTEX_LONG_HISTORY_TEST_ROWS", rows.to_string())
        .env("XDG_CACHE_HOME", cache)
        .output()
        .unwrap();
    let output = String::from_utf8(result.stdout).unwrap();
    assert!(
        result.status.success(),
        "{phase} ({rows})\n{output}{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let line = output
        .lines()
        .find_map(|line| {
            line.split_once("resource_metrics ")
                .map(|(_, metrics)| metrics)
        })
        .unwrap();
    serde_json::from_str(line).unwrap()
}

#[test]
#[ignore = "resource scenario with a disposable long history"]
fn long_history_resource_budget() {
    assert!(!cortex_core::project_tmp::is_system_temp(
        &std::env::temp_dir()
    ));
    let mut peaks = Vec::new();
    for rows in [SHORT, LONG] {
        let project = Project::new();
        let cache = project.0.join("cache");
        fs::create_dir(&cache).unwrap();
        let directory = key(&project.0).directory();
        run_phase(&project.0, &cache, rows, "seed");
        let before = allocated_bytes(&directory);
        // Block state generation creation after the journal conversion. The
        // next process must reuse the durable backup and already written bodies.
        let blocker = directory.join("file-state");
        fs::File::create_new(&blocker).unwrap();
        let interrupted = run_phase(&project.0, &cache, rows, "interrupt");
        let journals = directory.join("history-jsonl");
        let interrupted_journal = allocated_bytes(&journals);
        assert!(interrupted_journal > before / 2);
        let backups = directory.join(".migration-backups");
        assert_eq!(fs::read_dir(&backups).unwrap().count(), 1);
        fs::remove_file(blocker).unwrap();
        let migration = run_phase(&project.0, &cache, rows, "migrate");
        assert_eq!(fs::read_dir(backups).unwrap().count(), 1);
        assert_eq!(allocated_bytes(&journals), interrupted_journal);
        let after = allocated_bytes(&directory);
        let reopened = run_phase(&project.0, &cache, rows, "reopen");
        let restarted = allocated_bytes(&directory);

        println!(
            "rows={rows} legacy_disk_bytes={before} journal_disk_bytes={interrupted_journal} migrated_disk_bytes={after} restarted_disk_bytes={restarted}\ninterrupted={interrupted:?}\nmigration={migration:?}\nreopened={reopened:?}"
        );
        assert!(
            after <= 3 * before + MIB,
            "store grew beyond the source, one backup and indexes"
        );
        assert!(
            migration.scratch_bytes.max(reopened.scratch_bytes) < before / 4 + MIB,
            "disposable projection and history index exceeded the disk budget"
        );
        assert!(
            migration.history_index_bytes > 0,
            "activation did not materialize the scratch history index"
        );
        assert!(
            reopened.history_index_bytes > 0,
            "cold reopening did not materialize the scratch history index"
        );
        assert!(
            restarted <= after + 64 * 1024,
            "clean restart grew durable storage"
        );
        peaks.push((
            interrupted.rss_bytes.max(migration.rss_bytes),
            reopened.rss_bytes,
        ));

        if rows == LONG {
            let mut journals = fs::read_dir(journals).unwrap();
            let first = journals.next().unwrap().unwrap().path();
            assert!(journals.next().is_none());
            // The old first body must fail when explicitly read. Both newest
            // windows must still work, proving no dependency on that body.
            let mut file = fs::OpenOptions::new().write(true).open(first).unwrap();
            file.write_all(b"!").unwrap();
            file.sync_all().unwrap();
            drop(file);
            run_phase(&project.0, &cache, rows, "bounded");
        }
    }
    assert!(
        peaks[1].0 <= peaks[0].0 + 32 * MIB,
        "migration RSS scaled with history: {peaks:?}"
    );
    assert!(
        peaks[1].1 <= peaks[0].1 + 16 * MIB,
        "reopen and paging RSS scaled with history: {peaks:?}"
    );
}

#[test]
#[ignore = "subprocess of long_history_resource_budget"]
fn history_resource_child() {
    let Ok(phase) = std::env::var(CHILD_PHASE) else {
        return;
    };
    let root = std::env::var_os("CORTEX_LONG_HISTORY_TEST_ROOT").unwrap();
    let root = Path::new(&root);
    let rows = std::env::var("CORTEX_LONG_HISTORY_TEST_ROWS")
        .unwrap()
        .parse()
        .unwrap();
    let cache = std::env::var_os("XDG_CACHE_HOME").unwrap();
    let cache = Path::new(&cache);
    let mut metrics = Metrics::default();
    let (start_bytes, start_calls) = process_writes();
    match phase.as_str() {
        "seed" => {
            seed(root, rows);
        }
        "interrupt" => {
            assert!(StoreExecutor::open_workspace(key(root)).is_err());
            let store = Store::open(key(root), OpenMode::LiveReadOnly).unwrap();
            store
                .read(|db| {
                    let version: i64 =
                        db.pragma_query_value(None, "user_version", |row| row.get(0))?;
                    assert_eq!(version, 12);
                    let text: String = db.query_row(
                        "SELECT text FROM host_transcript WHERE session_id='session' AND seq=0",
                        [],
                        |row| row.get(0),
                    )?;
                    assert!(text.starts_with("Retained message 0"));
                    Ok(())
                })
                .unwrap();
        }
        "migrate" => {
            let start = Instant::now();
            let executor = StoreExecutor::open_workspace(key(root)).unwrap();
            metrics.open_us = start.elapsed().as_micros() as u64;
            metrics.measure_scratch(cache);
            assert_reference_rows(&executor.screen_reader().unwrap(), rows);
        }
        "reopen" => {
            assert_durable_migration(root);
            read_visible(root, cache, rows, false, &mut metrics);
        }
        "bounded" => {
            read_visible(root, cache, rows, true, &mut metrics);
        }
        _ => panic!("unexpected resource phase {phase}"),
    };
    let (end_bytes, end_calls) = process_writes();
    metrics.write_bytes = end_bytes - start_bytes;
    metrics.write_calls = end_calls - start_calls;
    metrics.rss_bytes = peak_rss_bytes();
    println!(
        "resource_metrics {}",
        serde_json::to_string(&metrics).unwrap()
    );
}

use super::{is_reference, resolve, store_body, tests::Scratch};
use crate::{
    store::{
        executor::{StoreExecutor, StreamAppend, StreamPublish},
        OpenMode, ProjectKey, Store, StoreChannel,
    },
    CoreError, CoreResult,
};
use rusqlite::Connection;
use std::{
    sync::{mpsc, Barrier},
    thread,
    time::{Duration, Instant},
};

const SESSIONS: [&str; 4] = ["session-a", "session-b", "session-c", "session-d"];
const WAVES: i64 = 8;
const TRIPLETS_PER_WAVE: i64 = 16;
const TRIPLETS: i64 = WAVES * TRIPLETS_PER_WAVE;
const BODY_MARKER: &str = "fixture-body/";

fn text(session: &str, seq: i64) -> String {
    format!("{BODY_MARKER}{session}/{seq}: \"é\"\n")
}

fn tool_update(session: &str, seq: i64) -> String {
    serde_json::json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": format!("tool-{seq}"),
        "status": "completed",
        "rawOutput": format!("{}{}", text(session, seq), "résultat\n".repeat(128)),
    })
    .to_string()
}

fn append(db: &Connection, session: &str, triplet: i64, external: bool) -> CoreResult<()> {
    let pack = |seq, kind, raw: String| {
        if external {
            store_body(db, session, seq, kind, &raw)
        } else {
            Ok(raw)
        }
    };
    let first = 3 * triplet + 1;
    for (seq, role) in [(first, "user_message"), (first + 1, "agent_message")] {
        let packed = pack(seq, "text", text(session, seq))?;
        db.execute(
            "INSERT INTO host_transcript(session_id,seq,kind,text,created_at)
             VALUES (?,?,?,?,'now')",
            (session, seq, role, packed),
        )?;
    }
    let seq = first + 2;
    let packed = pack(seq, "update", tool_update(session, seq))?;
    db.execute(
        "INSERT INTO host_updates VALUES (?,?,?,'now')",
        (session, seq, packed),
    )?;
    Ok(())
}

fn verify_triplets(
    db: &Connection,
    session: &str,
    start: i64,
    end: i64,
    external: bool,
) -> CoreResult<()> {
    let mut statement = db.prepare(
        "SELECT seq,kind,text FROM host_transcript
         WHERE session_id=?1 AND seq>?2 AND seq<=?3
         UNION ALL
         SELECT seq,'update',update_json FROM host_updates
         WHERE session_id=?1 AND seq>?2 AND seq<=?3
         ORDER BY seq",
    )?;
    let mut rows = statement.query((session, 3 * start, 3 * end))?;
    for seq in 3 * start + 1..=3 * end {
        let row = rows.next()?.expect("every sequence must have a row");
        assert_eq!(row.get::<_, i64>(0)?, seq, "session {session}");
        let (role, kind, expected) = match seq % 3 {
            1 => ("user_message", "text", text(session, seq)),
            2 => ("agent_message", "text", text(session, seq)),
            _ => ("update", "update", tool_update(session, seq)),
        };
        assert_eq!(row.get::<_, String>(1)?, role);
        let raw: String = row.get(2)?;
        assert_eq!(is_reference(kind, &raw), external);
        assert_eq!(raw.contains(BODY_MARKER), !external);
        if kind == "update" {
            let projected: serde_json::Value = serde_json::from_str(&raw)?;
            assert_eq!(projected["toolCallId"], format!("tool-{seq}"));
            assert_eq!(projected["status"], "completed");
            assert_eq!(projected.get("rawOutput").is_none(), external);
        }
        assert_eq!(resolve(db, session, seq, kind, raw)?, expected);
    }
    assert!(rows.next()?.is_none());
    Ok(())
}

#[test]
fn parallel_task_history_reopens_in_order_without_sqlite_bodies() -> CoreResult<()> {
    // Same executor and SQL workload, first with legacy inline rows, then
    // external bodies. Timings are diagnostic and never a pass criterion.
    exercise(false)?;
    exercise(true)
}
fn fixture() -> CoreResult<(Scratch, ProjectKey, StoreExecutor)> {
    let project = Scratch::new();
    let key = ProjectKey::new(project.0.canonicalize()?, StoreChannel::Dev)?;
    // Start from an empty, already migrated store in both cases.
    Store::open(key.clone(), OpenMode::Initialize)?.write(|db| {
        db.execute(
            "INSERT INTO history_jsonl_progress VALUES ('text','',0,1),('update','',0,1)",
            [],
        )?;
        Ok(())
    })?;
    let executor = StoreExecutor::open(key.clone())?;
    let path = key.root().to_string_lossy().into_owned();
    executor
        .write(move |db| {
            db.execute(
                "INSERT INTO workspace_projects VALUES ('project',?,'owner','now',1)",
                [&path],
            )?;
            for session in SESSIONS {
                let task = format!("task-{session}");
                let execution = format!("execution-{session}");
                let runtime = format!("runtime-{session}");
                db.execute("INSERT INTO tasks VALUES (?,?,'now')", (&runtime, &path))?;
                db.execute(
                    "INSERT INTO workspace_tasks(task_id,project_id,description,execution_id,created_at)
                     VALUES (?,'project','fixture',?,'now')",
                    (&task, &execution),
                )?;
                db.execute(
                    "INSERT INTO acp_host_sessions VALUES (?,?,?,'{}','{}','[]','now',NULL)",
                    (session, &path, &runtime),
                )?;
                db.execute(
                    "INSERT INTO workspace_executions VALUES (?,?,?,?,1,1,'now')",
                    (&execution, &task, &runtime, session),
                )?;
            }
            Ok(())
        })?
        .blocking_recv()
        .expect("fixture commit reply")?;

    Ok((project, key, executor))
}

fn exercise(external: bool) -> CoreResult<()> {
    let (_project, key, executor) = fixture()?;
    let writes = Instant::now();
    for wave in 0..WAVES {
        thread::scope(|scope| {
            let executor = &executor;
            let producers: Vec<_> = SESSIONS
                .into_iter()
                .map(|session| {
                    scope.spawn(move || -> CoreResult<()> {
                        let first = wave * TRIPLETS_PER_WAVE;
                        for triplet in first..first + TRIPLETS_PER_WAVE {
                            executor
                                .write_deferred(move |db| append(db, session, triplet, external))?;
                        }
                        Ok(())
                    })
                })
                .collect();
            for producer in producers {
                producer.join().expect("history producer")?;
            }
            Ok::<_, CoreError>(())
        })?;
        // The FIFO writer fence drains this wave before the next one starts.
        executor
            .publication(|_| Ok(()))?
            .blocking_recv()
            .expect("deferred wave commit fence")?;
    }
    let write_time = writes.elapsed();

    let session = SESSIONS[0];
    let (staged, observed) = mpsc::channel();
    let (release, gate) = mpsc::channel();
    let rolled_back = executor.write(move |db| -> CoreResult<()> {
        append(db, session, TRIPLETS, external)?;
        verify_triplets(db, session, TRIPLETS, TRIPLETS + 1, external)?;
        staged.send(()).expect("writer phase observed");
        gate.recv_timeout(Duration::from_secs(5))
            .map_err(|_| CoreError::Refused("fixture_reader_timeout"))?;
        Err(CoreError::Refused("fixture_rollback"))
    })?;
    observed
        .recv_timeout(Duration::from_secs(5))
        .expect("writer must resolve all staged rows before releasing them");
    executor
        .read(move |db| {
            verify_triplets(db, session, TRIPLETS - 1, TRIPLETS, external)?;
            let pending: bool = db.query_row(
                "SELECT EXISTS(
                    SELECT 1 FROM host_transcript WHERE session_id=?1 AND seq>?2
                    UNION ALL
                    SELECT 1 FROM host_updates WHERE session_id=?1 AND seq>?2
                 )",
                (session, 3 * TRIPLETS),
                |row| row.get(0),
            )?;
            assert!(
                !pending,
                "reader must not see the writer's uncommitted rows"
            );
            Ok(())
        })?
        .blocking_recv()
        .expect("concurrent reader reply")?;
    release.send(()).expect("release test writer");
    assert_eq!(
        rolled_back
            .blocking_recv()
            .expect("rollback reply")
            .unwrap_err()
            .code(),
        "fixture_rollback"
    );
    drop(executor);

    let reopened = Store::open(key, OpenMode::LiveReadOnly)?;
    let reads = Instant::now();
    reopened.read(|db| {
        let task_count = SESSIONS.len() as i64;
        for (table, count) in [
            ("workspace_executions", task_count),
            ("host_transcript", 2 * task_count * TRIPLETS),
            ("host_updates", task_count * TRIPLETS),
        ] {
            let sql = format!("SELECT count(*) FROM {table}");
            assert_eq!(db.query_row(&sql, [], |row| row.get::<_, i64>(0))?, count);
        }
        for session in SESSIONS {
            let binding: String = db.query_row(
                "SELECT e.task_id FROM workspace_executions e
                 JOIN acp_host_sessions s ON s.session_id=e.acp_session_id AND s.task_id=e.runtime_task_id
                 JOIN workspace_tasks t ON t.task_id=e.task_id AND t.execution_id=e.execution_id
                 WHERE s.session_id=?",
                [session],
                |row| row.get(0),
            )?;
            assert_eq!(binding, format!("task-{session}"));
            verify_triplets(db, session, 0, TRIPLETS, external)?;
        }
        Ok(())
    })?;
    eprintln!(
        "external={external}: {} rows across {} sessions, write and commit {write_time:?}, read and hydrate {:?}",
        3 * SESSIONS.len() as i64 * TRIPLETS,
        SESSIONS.len(),
        reads.elapsed()
    );
    let warm = Instant::now();
    reopened.read(|db| {
        for session in SESSIONS {
            verify_triplets(db, session, 0, TRIPLETS, external)?;
        }
        Ok(())
    })?;
    eprintln!("external={external}: second read {:?}", warm.elapsed());
    Ok(())
}

/// Separate arrival-to-callback latency (includes admission and BEGIN) from
/// arrival-to-acknowledgement. Each producer waits for its own durable reply.
/// The direct-file control has no SQLite publication or outbox, so it only
/// measures the file portion and cannot stand in for the service.
#[test]
fn concurrent_durable_latency_by_session() -> CoreResult<()> {
    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Mode {
        Inline,
        IndexedJournal,
        FilesOnly,
    }
    const N: i64 = 64;
    for mode in [Mode::Inline, Mode::IndexedJournal, Mode::FilesOnly] {
        let (_project, key, executor) = fixture()?;
        let root = key.directory();
        let start = std::sync::Barrier::new(SESSIONS.len());
        let samples = thread::scope(|scope| {
            let producers = SESSIONS.map(|session| {
                let start = &start;
                let executor = &executor;
                let root = &root;
                scope.spawn(move || -> CoreResult<_> {
                    let mut samples = Vec::new();
                    let mut pointers = Vec::new();
                    start.wait();
                    for i in 0..N {
                        let submitted = Instant::now();
                        let queue = if mode == Mode::FilesOnly {
                            let seq = 3 * i + 1;
                            pointers.push(super::pack_batch(
                                root,
                                session,
                                &[
                                    (seq, "text", &text(session, seq)),
                                    (seq + 1, "text", &text(session, seq + 1)),
                                    (seq + 2, "update", &tool_update(session, seq + 2)),
                                ],
                            )?);
                            None
                        } else {
                            Some(
                                executor
                                    .write(move |db| {
                                        let wait = submitted.elapsed();
                                        append(db, session, i, mode == Mode::IndexedJournal)?;
                                        Ok(wait)
                                    })?
                                    .blocking_recv()
                                    .unwrap()?,
                            )
                        };
                        samples.push((queue, submitted.elapsed()));
                    }
                    Ok((session, samples, pointers))
                })
            });
            producers
                .into_iter()
                .map(|t| t.join().unwrap())
                .collect::<CoreResult<Vec<_>>>()
        })?;
        drop(executor);
        let store = Store::open(key, OpenMode::LiveReadOnly)?;
        for (session, samples, pointers) in samples {
            let percentile = |mut v: Vec<Duration>| {
                v.sort_unstable();
                v.get((95 * v.len()).div_ceil(100).saturating_sub(1))
                    .copied()
            };
            let wait = percentile(samples.iter().filter_map(|s| s.0).collect());
            let total = percentile(samples.iter().map(|s| s.1).collect()).unwrap();
            eprintln!("{mode:?} {session} p95 to_body={wait:?} to_ack={total:?}");
            store.read(|db| {
                if mode != Mode::FilesOnly {
                    return verify_triplets(db, session, 0, N, mode == Mode::IndexedJournal);
                }
                assert_eq!(pointers.len(), N as usize);
                for (i, p) in pointers.into_iter().enumerate() {
                    assert_eq!(p.len(), 3);
                    for (j, raw) in p.into_iter().enumerate() {
                        let seq = (3 * i + j + 1) as i64;
                        let (kind, expected) = if j == 2 {
                            ("update", tool_update(session, seq))
                        } else {
                            ("text", text(session, seq))
                        };
                        assert_eq!(resolve(db, session, seq, kind, raw)?, expected);
                    }
                }
                Ok(())
            })?;
        }
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DisplayMode {
    Inline,
    IndexedJournal,
    Stream,
    WorkspaceFiles,
}

const DISPLAY_ROUNDS: i64 = 64;
const DISPLAY_CREATED_AT: &str = "2026-12-15T00:00:00Z";

fn next_display_seq(db: &Connection, session: &str) -> CoreResult<i64> {
    Ok(db.query_row(
        "SELECT max(
             coalesce((SELECT max(seq) FROM host_transcript WHERE session_id=?1),-1),
             coalesce((SELECT max(seq) FROM host_updates WHERE session_id=?1),-1)
         )+1",
        [session],
        |row| row.get(0),
    )?)
}

fn enqueue_display(
    executor: &StoreExecutor,
    mode: DisplayMode,
    task: &str,
    session: &'static str,
    message: i64,
) -> CoreResult<()> {
    let indexed = mode != DisplayMode::Inline;
    let body = text(session, message);
    let message_id = format!("message-{message}");
    let stream_source = (body.clone(), message_id.clone());
    let fallback = move |db: &rusqlite::Transaction<'_>| {
        let seq = next_display_seq(db, session)?;
        let packed = if indexed {
            store_body(db, session, seq, "text", &body)?
        } else {
            body
        };
        db.execute(
            "INSERT INTO host_transcript(session_id,seq,kind,text,message_id,created_at)
             VALUES (?,?,'agent_message',?,?,?)",
            (session, seq, packed, message_id, DISPLAY_CREATED_AT),
        )?;
        Ok(())
    };
    if matches!(mode, DisplayMode::Stream | DisplayMode::WorkspaceFiles) {
        executor.write_stream(
            task,
            move |db| -> CoreResult<StreamAppend> {
                let seq = next_display_seq(db, session)?;
                let root = super::directory(db).expect("file-backed display fixture");
                let (body, message_id) = stream_source;
                Ok(Box::new(move || -> CoreResult<StreamPublish> {
                    let pointer = super::stream::append(
                        &root,
                        session,
                        seq,
                        &message_id,
                        &body,
                        DISPLAY_CREATED_AT,
                    )?;
                    Ok(Box::new(move |db| {
                        super::stream::publish(
                            db,
                            session,
                            seq,
                            &message_id,
                            &pointer,
                            DISPLAY_CREATED_AT,
                        )
                    }))
                }))
            },
            fallback,
        )?;
    } else {
        executor.write_deferred(fallback)?;
    }
    Ok(())
}

/// Four tasks in one project submit matching display workloads and fence each
/// burst with a durable SQLite or file commit. Timing is diagnostic. Reopened content and
/// use of the stream publication path are assertions.
#[test]
fn four_task_display_latency_to_durable_publication() -> CoreResult<()> {
    for mode in [
        DisplayMode::Inline,
        DisplayMode::IndexedJournal,
        DisplayMode::Stream,
        DisplayMode::WorkspaceFiles,
    ] {
        let (_project, key, executor) = fixture()?;
        let executor = if mode == DisplayMode::WorkspaceFiles {
            drop(executor);
            StoreExecutor::open_workspace(key.clone())?
        } else {
            executor
        };
        let mut latencies = Vec::new();
        let start = Barrier::new(SESSIONS.len());
        for round in 0..DISPLAY_ROUNDS {
            let submissions = thread::scope(|scope| {
                let producers = SESSIONS.map(|session| {
                    let executor = &executor;
                    let start = &start;
                    scope.spawn(move || {
                        let task = format!("task-{session}");
                        start.wait();
                        let submitted = Instant::now();
                        enqueue_display(executor, mode, &task, session, round)?;
                        Ok(submitted)
                    })
                });
                producers
                    .into_iter()
                    .map(|producer| producer.join().expect("display producer"))
                    .collect::<CoreResult<Vec<_>>>()
            })?;
            let committed = executor
                .publication(move |store| {
                    store.write(|db| {
                        db.execute(
                            "UPDATE workspace_projects SET version=? WHERE project_id='project'",
                            [round + 2],
                        )?;
                        Ok(())
                    })?;
                    Ok(Instant::now())
                })?
                .blocking_recv()
                .expect("durable display publication")?;
            latencies.extend(submissions.into_iter().map(|sent| committed - sent));
        }
        drop(executor);

        let store = Store::open(key, OpenMode::LiveReadOnly)?;
        let streamed = store.read(|db| {
            let mut statement = db.prepare(
                "SELECT seq,kind,text,message_id,created_at FROM host_transcript
                 WHERE session_id=? ORDER BY seq",
            )?;
            let mut streamed = 0;
            for session in SESSIONS {
                let mut rows = statement.query([session])?;
                let mut session_streamed = 0;
                for seq in 0..DISPLAY_ROUNDS {
                    let row = rows.next()?.expect("published display row");
                    assert_eq!(row.get::<_, i64>(0)?, seq, "{mode:?} {session}");
                    assert_eq!(row.get::<_, String>(1)?, "agent_message");
                    let raw: String = row.get(2)?;
                    assert_eq!(row.get::<_, String>(3)?, format!("message-{seq}"));
                    assert_eq!(row.get::<_, String>(4)?, DISPLAY_CREATED_AT);
                    assert_eq!(is_reference("text", &raw), mode != DisplayMode::Inline);
                    assert_eq!(raw.contains(BODY_MARKER), mode == DisplayMode::Inline);
                    session_streamed += usize::from(raw.starts_with(super::stream::PREFIX));
                    assert_eq!(resolve(db, session, seq, "text", raw)?, text(session, seq));
                }
                assert!(rows.next()?.is_none());
                assert_eq!(
                    session_streamed > 0,
                    matches!(mode, DisplayMode::Stream | DisplayMode::WorkspaceFiles),
                    "{session}"
                );
                streamed += session_streamed;
            }
            Ok(streamed)
        })?;
        latencies.sort_unstable();
        let p95 = latencies[(95 * latencies.len()).div_ceil(100) - 1];
        eprintln!(
            "{mode:?}: {} display rows across {} tasks, {streamed} stream publications, p95 to durable publication {p95:?}",
            latencies.len(),
            SESSIONS.len(),
        );
    }
    Ok(())
}

#[test]
fn failed_stream_publication_fences_the_next_write_until_recovery() -> CoreResult<()> {
    let (_project, key, executor) = fixture()?;
    let root = key.directory();
    let session = SESSIONS[0];
    let (release, start) = mpsc::channel();
    let gate = executor.publication(move |_| {
        start.recv_timeout(Duration::from_secs(5)).unwrap();
        Ok(())
    })?;
    executor.write_stream(
        session,
        move |_| {
            Ok(Box::new(move || {
                let pointer = super::stream::append(&root, session, 0, "m", "preserved", "now")?;
                Ok(Box::new(move |db| {
                    super::stream::publish(db, session, 0, "m", &pointer, "now")?;
                    Err(CoreError::Refused("fixture_index_failure"))
                }))
            }))
        },
        |_| panic!("unexpected fallback"),
    )?;
    let barrier = executor.write(move |db| {
        db.execute(
            "INSERT INTO host_updates VALUES (?,0,'{}','later')",
            [session],
        )?;
        Ok(())
    })?;
    release.send(()).unwrap();
    gate.blocking_recv().unwrap()?;
    assert_eq!(
        barrier.blocking_recv().unwrap().unwrap_err().code(),
        "fixture_index_failure"
    );
    drop(executor);
    let reopened = StoreExecutor::open(key)?;
    reopened
        .write(move |db| {
            let raw: String = db.query_row(
                "SELECT text FROM host_transcript WHERE session_id=? AND seq=0",
                [session],
                |r| r.get(0),
            )?;
            assert_eq!(resolve(db, session, 0, "text", raw)?, "preserved");
            assert_eq!(next_display_seq(db, session)?, 1);
            assert_eq!(
                db.query_row("SELECT count(*) FROM host_updates", [], |r| r
                    .get::<_, i64>(0))?,
                0
            );
            Ok(())
        })?
        .blocking_recv()
        .unwrap()?;
    Ok(())
}

/// Separate the price of an uncontended commit from contention for each
/// durable store. Each producer emits both messages and a full tool result.
#[test]
fn four_task_contention_comparison() -> CoreResult<()> {
    for (files, blocker) in [
        (false, "none"),
        (false, "sqlite"),
    ] {
        let (_project, key, executor) = fixture()?;
        let executor = if files {
            drop(executor);
            StoreExecutor::open_workspace(key.clone())?
        } else {
            executor
        };
        let disk = Connection::open(key.database())?;
        if blocker == "sqlite" {
            disk.execute_batch("BEGIN IMMEDIATE")?;
        }
        let lock = if blocker == "file" {
            Some(crate::store::locks::AccessLock::acquire(
                &key.directory().join(".file-state.lock"),
                false,
                true,
                Duration::ZERO,
            )?)
        } else {
            None
        };
        let gate = Barrier::new(SESSIONS.len() + 1);
        let (committed, released) = thread::scope(|scope| -> CoreResult<_> {
            let producers = SESSIONS.map(|session| {
                let gate = &gate;
                let executor = &executor;
                scope.spawn(move || -> CoreResult<()> {
                    gate.wait();
                    for i in 0..TRIPLETS_PER_WAVE {
                        executor.write_deferred(move |db| append(db, session, i, files))?;
                    }
                    Ok(())
                })
            });
            let begin = Instant::now();
            gate.wait();
            let release = scope.spawn(move || -> CoreResult<_> {
                if blocker != "none" {
                    thread::sleep(Duration::from_secs(1));
                }
                let releasing = begin.elapsed();
                drop(lock);
                if blocker == "sqlite" {
                    disk.execute_batch("ROLLBACK")?;
                }
                Ok(releasing)
            });
            for producer in producers {
                producer.join().unwrap()?;
            }
            executor.write(|_| Ok(()))?.blocking_recv().unwrap()?;
            let committed = begin.elapsed();
            executor
                .read(move |db| {
                    for session in SESSIONS {
                        verify_triplets(db, session, 0, TRIPLETS_PER_WAVE, files)?;
                    }
                    Ok(())
                })?
                .blocking_recv()
                .unwrap()?;
            let read = begin.elapsed();
            let released = release.join().unwrap()?;
            eprintln!("files={files} blocker={blocker} confirmed={committed:?} verified={read:?} releasing={released:?}");
            Ok((committed, released))
        })?;
        if blocker == "file" || (!files && blocker == "sqlite") {
            assert!(committed >= released);
        }
    }
    Ok(())
}

/// A fifth task must get a real durable receipt while the other four still
/// have tool output to publish. The control uses the former ordered owner API.
#[test]
fn fifth_draft_during_four_busy_conversations() -> CoreResult<()> {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    for (files, priority) in [(false, false), (true, false), (true, true)] {
        let (_project, key, executor) = fixture()?;
        let executor = if files {
            drop(executor);
            StoreExecutor::open_workspace(key.clone())?
        } else {
            executor
        };
        let command = serde_json::json!({"protocol":{"major":1,"minor":8},
            "requestId":"fifth","projectId":"project","actorId":"owner",
            "operation":"tasks.create","target":"project","expectedVersion":"0","ownerEpoch":null,
            "payload":{"description":"Number five","checkout":{"kind":"main"}}});
        let (entered, ready) = mpsc::channel();
        let (release, gate) = mpsc::channel();
        let active = executor.publication(move |_| {
            entered.send(()).unwrap();
            gate.recv_timeout(Duration::from_secs(10)).unwrap();
            Ok(())
        })?;
        ready.recv_timeout(Duration::from_secs(5)).unwrap();
        let written = Arc::new(AtomicUsize::new(0));
        const N: i64 = 32;
        thread::scope(|scope| {
            for session in SESSIONS {
                let ex = &executor;
                let written = written.clone();
                scope.spawn(move || {
                    for i in 0..N {
                        let count = written.clone();
                        ex.write_display(session, move |db| {
                            append(db, session, i, files)?;
                            count.fetch_add(1, Ordering::SeqCst);
                            Ok(())
                        })
                        .unwrap();
                    }
                });
            }
        });
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        runtime.block_on(async {
            let mut create = Box::pin(async {
                if priority {
                    executor
                        .create_owner_draft("project".into(), "owner".into(), command.clone())
                        .await
                } else {
                    let request = command.clone();
                    executor
                        .owner_publication(move |store| {
                            Ok(
                                crate::workspace::create_draft(store, "project", "owner", &request)?
                                    .receipt,
                            )
                        })
                        .await
                }
            });
            assert!(
                std::future::poll_fn(|cx| std::task::Poll::Ready(
                    std::future::Future::poll(create.as_mut(), cx).is_pending()
                ))
                .await
            );
            let start = Instant::now();
            release.send(()).unwrap();
            active.await.unwrap()?;
            let receipt = create.await?;
            let latency = start.elapsed();
            assert_eq!(receipt["outcome"], "recorded");
            let done = written.load(Ordering::SeqCst);
            let id = receipt["target"].as_str().unwrap().to_owned();
            let visible_id = id.clone();
            executor
                .read_store(move |store| {
                    use crate::store::owner_commands;
                    use rusqlite::OptionalExtension;
                    let _pin = owner_commands::pin(store)?;
                    store.read(|db| {
                        let description = db.query_row(
                            "SELECT description FROM workspace_tasks WHERE task_id=?",
                            [&visible_id],
                            |row| row.get::<_, String>(0)
                        ).optional()?;
                        let pending = owner_commands::pending_drafts(db, "project", "owner", store.key().checkout_root())?;
                        let mut matches = pending.iter().filter(|draft| draft.id == visible_id);
                        let draft = matches.next();
                        assert!(matches.next().is_none());
                        assert_ne!(description.is_some(), draft.is_some());
                        assert_eq!(description.as_deref().or_else(|| draft.map(|d| d.description.as_str())), Some("Number five"));
                        Ok(())
                    })
                })?
                .await
                .unwrap()?;
            let visible = start.elapsed();
            executor.wait_draft_projection(&id).await?;
            executor.read(move |db| {
                assert_eq!(db.query_row("SELECT description FROM workspace_tasks WHERE task_id=?", [id], |row| row.get::<_, String>(0))?, "Number five");
                Ok(())
            })?.await.unwrap()?;
            executor.write(|_| Ok(()))?.await.unwrap()?;
            let drained = start.elapsed();
            eprintln!("fifth files={files} priority={priority} receipt={latency:?} visible={visible:?} drain={drained:?} background={done}/128");
            assert_eq!(written.load(Ordering::SeqCst), 128);
            if !priority {
                assert_eq!(done, 128);
            }
            Ok::<(), CoreError>(())
        })?;
        drop(executor);
        let store = Store::open(key, OpenMode::LiveReadOnly)?;
        store.read(|db| {
            assert_eq!(
                db.query_row("SELECT count(*) FROM workspace_tasks", [], |row| row
                    .get::<_, i64>(0))?,
                5
            );
            for session in SESSIONS {
                verify_triplets(db, session, 0, N, files)?;
            }
            Ok(())
        })?;
    }
    Ok(())
}

fn append_tool_update(db: &Connection, session: &str, seq: i64) -> CoreResult<i64> {
    let update = store_body(db, session, seq, "update", &tool_update(session, seq))?;
    db.execute(
        "INSERT INTO host_updates VALUES (?,?,?,?)",
        (session, seq, &update, DISPLAY_CREATED_AT),
    )?;
    let staged: (i64, String, String) = db.query_row(
        "SELECT seq,update_json,created_at FROM host_updates WHERE session_id=? AND seq=?",
        (session, seq),
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )?;
    if staged != (seq, update, DISPLAY_CREATED_AT.to_owned()) {
        return Err(CoreError::Refused("fixture_update_readback_mismatch"));
    }
    Ok(seq)
}

fn verify_tool_updates(db: &Connection, session: &str, count: i64) -> CoreResult<()> {
    let mut statement = db.prepare(
        "SELECT seq,update_json,created_at FROM host_updates WHERE session_id=? ORDER BY seq",
    )?;
    let mut rows = statement.query([session])?;
    for seq in 0..count {
        let row = rows.next()?.expect("published tool update");
        assert_eq!(row.get::<_, i64>(0)?, seq, "{session}");
        let raw: String = row.get(1)?;
        assert_eq!(row.get::<_, String>(2)?, DISPLAY_CREATED_AT);
        assert!(is_reference("update", &raw));
        assert_eq!(
            resolve(db, session, seq, "update", raw)?,
            tool_update(session, seq)
        );
    }
    assert!(rows.next()?.is_none());
    Ok(())
}

#[test]
#[ignore = "diagnostic timings for sustained typed history writes and cold replay"]
fn four_typed_history_writers_with_fifth_draft_timings() -> CoreResult<()> {
    const UPDATES: i64 = 32;

    let (_project, key, legacy) = fixture()?;
    drop(legacy);
    let executor = StoreExecutor::open_workspace(key.clone())?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()?;
    let request = serde_json::json!({"protocol":{"major":1,"minor":8},
        "requestId":"fifth-typed-timings","projectId":"project","actorId":"owner",
        "operation":"tasks.create","target":"project","expectedVersion":"0","ownerEpoch":null,
        "payload":{"description":"Number five","checkout":{"kind":"main"}}});
    let (started, mut first_acks) = tokio::sync::mpsc::channel(SESSIONS.len());
    let write = |session: &'static str| {
        let started = started.clone();
        let executor = &executor;
        async move {
            let task = format!("runtime-{session}");
            let mut timings = Vec::new();
            for seq in 0..UPDATES {
                let submitted = Instant::now();
                let result = executor
                    .write_task_history(&task, move |db| append_tool_update(db, session, seq))?
                    .await
                    .expect("tool update acknowledgement")?;
                timings.push(submitted.elapsed());
                assert_eq!(result, seq);
                if seq == 0 {
                    started.send(session).await.expect("first update observed");
                }
            }
            Ok::<_, CoreError>(timings)
        }
    };
    let draft = async {
        for _ in SESSIONS {
            first_acks
                .recv()
                .await
                .expect("first writer acknowledgement");
        }
        let submitted = Instant::now();
        let receipt = executor
            .create_owner_draft("project".into(), "owner".into(), request)
            .await?;
        let elapsed = submitted.elapsed();
        assert_eq!(receipt["outcome"], "recorded");
        Ok::<_, CoreError>((receipt, elapsed))
    };
    let started_at = Instant::now();
    let [a, b, c, d] = SESSIONS;
    let (a, b, c, d, draft) = runtime.block_on(async {
        tokio::time::timeout(Duration::from_secs(30), async {
            tokio::join!(write(a), write(b), write(c), write(d), draft)
        })
        .await
        .expect("four sustained history writers and one draft")
    });
    let workload = started_at.elapsed();
    let (receipt, draft_elapsed) = draft?;
    let draft = receipt["target"].as_str().expect("draft identity");
    drop(executor);

    let started_at = Instant::now();
    let reopened = Store::open(key, OpenMode::LiveReadOnly)?;
    reopened.read(|db| {
        for session in SESSIONS {
            verify_tool_updates(db, session, UPDATES)?;
        }
        let description: String = db.query_row(
            "SELECT description FROM workspace_tasks WHERE task_id=? AND execution_id IS NULL",
            [draft],
            |row| row.get(0),
        )?;
        assert_eq!(description, "Number five");
        Ok(())
    })?;
    let replay_elapsed = started_at.elapsed();
    for (session, timings) in SESSIONS.into_iter().zip([a, b, c, d]) {
        let mut timings = timings?;
        timings.sort_unstable();
        let percentile = |p: usize| timings[(p * timings.len()).div_ceil(100) - 1];
        eprintln!(
            "{session}: {UPDATES} typed acknowledgements, p50={:?} p95={:?} max={:?}",
            percentile(50),
            percentile(95),
            timings.last().expect("acknowledgement timings"),
        );
    }
    eprintln!(
        "typed history: total workload={workload:?}, fifth draft acknowledgement={draft_elapsed:?}, cold replay and readback={replay_elapsed:?}"
    );
    Ok(())
}

/// Explicitly exercise four consecutive 15-second writer waits. Keep this
/// outside the default suite: the injected outage itself exceeds one minute.
#[test]
#[ignore = "holds real competing writer locks for 65 seconds"]
fn fifth_draft_during_sustained_writer_contention() -> CoreResult<()> {
    fn task_displays() -> CoreResult<()> {
        use crate::store::{locks::AccessLock, owner_commands};

        let (_project, key, legacy) = fixture()?;
        drop(legacy);
        let executor = StoreExecutor::open_workspace(key.clone())?;
        let guard = AccessLock::acquire(
            &key.directory().join(".file-state.lock"),
            false,
            true,
            Duration::ZERO,
        )?;
        for session in SESSIONS {
            executor.write_display(&format!("runtime-{session}"), move |db| {
                append(db, session, 0, true)
            })?;
        }
        let limit = Duration::from_secs(5);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()?;
        let request = serde_json::json!({"protocol":{"major":1,"minor":8},
            "requestId":"fifth-typed","projectId":"project","actorId":"owner",
            "operation":"tasks.create","target":"project","expectedVersion":"0","ownerEpoch":null,
            "payload":{"description":"Number five","checkout":{"kind":"main"}}});
        let receipt = runtime.block_on(async {
            tokio::time::timeout(limit, async {
                while !executor.independent_owner_window_open() {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .expect("task display did not reserve the projection window");
            let create =
                || executor.create_owner_draft("project".into(), "owner".into(), request.clone());
            let admission = Instant::now();
            let receipt = tokio::time::timeout(limit, create())
                .await
                .expect("draft waited on the format 13 projection lock")?;
            let elapsed = admission.elapsed();
            eprintln!("fifth task-scoped draft under file lock acknowledged in {elapsed:?}");
            assert!(
                elapsed <= Duration::from_millis(100),
                "draft admission took {elapsed:?}"
            );
            assert_eq!(receipt["outcome"], "recorded");
            let start = Instant::now();
            let task = receipt["target"].as_str().unwrap().to_owned();
            let root = key.checkout_root().to_owned();
            let read = executor.read_store(move |store| {
                let _pin = owner_commands::pin(store)?;
                store.read(|db| {
                    let drafts = owner_commands::pending_drafts(db, "project", "owner", &root)?;
                    assert_eq!(drafts.len(), 1);
                    assert_eq!(drafts[0].id, task);
                    assert_eq!(drafts[0].description, "Number five");
                    assert_eq!(
                        db.query_row("SELECT count(*) FROM workspace_tasks", [], |r| r
                            .get::<_, i64>(0))?,
                        4
                    );
                    Ok(())
                })
            })?;
            tokio::time::timeout(limit, read)
                .await
                .expect("pending draft was not readable while projection was locked")
                .unwrap()?;
            // Hold the real lock beyond the ordinary two-second projection deadline.
            tokio::time::sleep(Duration::from_secs(3).saturating_sub(start.elapsed())).await;
            let replay = tokio::time::timeout(limit, create())
                .await
                .expect("draft replay waited on the format 13 projection lock")?;
            assert_eq!(replay, receipt);
            let mut changed = request.clone();
            changed["payload"]["description"] = "Changed request".into();
            let conflict = tokio::time::timeout(
                limit,
                executor.create_owner_draft("project".into(), "owner".into(), changed),
            )
            .await
            .expect("draft replay conflict waited on the projection lock")?;
            assert_eq!(conflict["outcome"], "payload_conflict");
            Ok::<_, CoreError>(receipt)
        })?;
        drop(guard);
        let task = receipt["target"].as_str().unwrap().to_owned();
        runtime.block_on(async {
            tokio::time::timeout(limit, executor.wait_draft_projection(&task))
                .await
                .expect("draft did not materialize after projection lock released")?;
            let fence = executor.write(move |db| {
                assert_eq!(
                    db.query_row("SELECT count(*) FROM workspace_tasks", [], |r| r
                        .get::<_, i64>(0))?,
                    5
                );
                assert_eq!(
                    db.query_row(
                        "SELECT task_id FROM workspace_tasks WHERE execution_id IS NULL",
                        [],
                        |r| r.get::<_, String>(0)
                    )?,
                    task
                );
                for session in SESSIONS {
                    verify_triplets(db, session, 0, 1, true)?;
                }
                Ok(())
            })?;
            tokio::time::timeout(limit, fence)
                .await
                .expect("display writes did not survive the projection lock")
                .unwrap()
        })?;
        Ok(())
    }

    fn run(files: bool, file_lock: bool) -> CoreResult<()> {
        let (_project, key, legacy) = fixture()?;
        let executor = if files {
            drop(legacy);
            StoreExecutor::open_workspace(key.clone())?
        } else {
            legacy
        };
        let disk = Connection::open(key.database())?;
        let guard = if file_lock {
            Some(crate::store::locks::AccessLock::acquire(
                &key.directory().join(".file-state.lock"),
                false,
                true,
                Duration::ZERO,
            )?)
        } else {
            disk.execute_batch("BEGIN IMMEDIATE")?;
            None
        };
        let release = thread::spawn(move || -> CoreResult<()> {
            thread::sleep(Duration::from_secs(65));
            if guard.is_none() {
                disk.execute_batch("ROLLBACK")?;
            }
            drop(guard);
            Ok(())
        });
        let mut writes = Vec::new();
        for session in SESSIONS {
            writes.push(
                executor
                    .publication(move |store| store.write(|db| append(db, session, 0, files)))?,
            );
        }
        let request = serde_json::json!({"protocol":{"major":1,"minor":8},
            "requestId":"fifth","projectId":"project","actorId":"owner",
            "operation":"tasks.create","target":"project","expectedVersion":"0","ownerEpoch":null,
            "payload":{"description":"Number five","checkout":{"kind":"main"}}});
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let start = Instant::now();
        let receipt =
            rt.block_on(executor.create_owner_draft("project".into(), "owner".into(), request));
        let elapsed = start.elapsed();
        let mut refused = Vec::new();
        for write in writes {
            if let Err(e) = write.blocking_recv().unwrap() {
                refused.push(e.code().to_owned());
            }
        }
        eprintln!("fifth files={files} file_lock={file_lock} elapsed={elapsed:?} worker_refusals={refused:?}");
        release.join().unwrap()?;
        if file_lock {
            let receipt = receipt?;
            assert_eq!(receipt["outcome"], "recorded");
            rt.block_on(executor.wait_draft_projection(receipt["target"].as_str().unwrap()))?;
            assert!(elapsed < Duration::from_secs(5));
            assert_eq!(refused, ["busy"; 4]);
            // After release a new submission must immediately get through.
            executor.write(|_| Ok(()))?.blocking_recv().unwrap()?;
            return Ok(());
        }
        assert_eq!(receipt?["outcome"], "recorded");
        if files && !file_lock {
            assert!(elapsed < Duration::from_secs(15));
            assert!(refused.is_empty());
        } else {
            assert!(elapsed >= Duration::from_secs(60));
            assert_eq!(refused.len(), 4);
        }
        Ok(())
    }
    let trials = [(false, false), (true, false), (true, true)]
        .map(|(files, file_lock)| thread::spawn(move || run(files, file_lock)));
    let task_displays = thread::spawn(task_displays);
    for trial in trials {
        trial.join().unwrap()?;
    }
    task_displays.join().unwrap()?;
    Ok(())
}

#[test]
fn format_13_draft_pages_continue_across_committed_and_pending_cards() -> CoreResult<()> {
    use crate::{projections::ProjectionReader, store::owner_commands};
    use workspace_protocol::{
        core::{CoreQuery, Page},
        read::QueryReply,
    };

    let project = Scratch::new();
    let key = ProjectKey::new(project.0.canonicalize()?, StoreChannel::Dev)?;
    Store::open(key.clone(), OpenMode::Initialize)?.write(|db| {
        db.execute(
            "INSERT INTO workspace_projects VALUES ('project',?,'owner','now',1)",
            [key.root().to_str().unwrap()],
        )?;
        Ok(())
    })?;
    drop(StoreExecutor::open_workspace(key.clone())?);
    let store = Store::open_waiting(key.clone(), OpenMode::RuntimeValidate)?;
    let submit = |order: u64| {
        let request = serde_json::json!({
            "protocol":{"major":1,"minor":17},
            "requestId":format!("page-draft-{order}"),"projectId":"project","actorId":"owner",
            "operation":"tasks.create","target":"project","expectedVersion":"0","ownerEpoch":null,
            "payload":{"description":format!("Draft {order}"),"checkout":{"kind":"main"}}
        });
        owner_commands::claimed(
            &store,
            None,
            order,
            |s| owner_commands::draft(s, "project", "owner", &request, |_| {}),
            || {},
        )
    };
    let committed = submit(0)?;
    owner_commands::initialize(&store)?;
    let pending = [submit(1)?, submit(2)?];
    let reader = ProjectionReader::new(
        Store::open_waiting(key, OpenMode::LiveReadOnly)?,
        "project".into(),
        "owner".into(),
    )?;
    let request = |cursor| Page {
        target: "project".into(),
        cursor,
        limit: 1,
    };
    let QueryReply::Tasks(first) = reader
        .query(CoreQuery::ProjectSnapshot(request(None)))?
        .data
    else {
        panic!("missing project snapshot")
    };
    assert_eq!(first.items.len(), 1);
    assert_eq!(
        first.items[0].task_id,
        committed["target"].as_str().unwrap()
    );
    assert!(first.next_cursor.as_deref().unwrap().starts_with("nt2."));
    let QueryReply::Tasks(second) = reader
        .query(CoreQuery::TasksPage(request(first.next_cursor)))?
        .data
    else {
        panic!("missing second page")
    };
    assert_eq!(second.items.len(), 1);
    assert_eq!(
        second.items[0].task_id,
        pending[0]["target"].as_str().unwrap()
    );
    assert!(second.next_cursor.as_deref().unwrap().starts_with("nt3."));
    let QueryReply::Tasks(third) = reader
        .query(CoreQuery::TasksPage(request(second.next_cursor.clone())))?
        .data
    else {
        panic!("missing third page")
    };
    assert_eq!(third.items.len(), 1);
    assert_eq!(
        third.items[0].task_id,
        pending[1]["target"].as_str().unwrap()
    );
    assert!(third.next_cursor.is_none());

    let prefix = second
        .next_cursor
        .as_deref()
        .unwrap()
        .rsplit_once('.')
        .unwrap()
        .0;
    assert_eq!(
        reader
            .query(CoreQuery::TasksPage(request(Some(format!("{prefix}.bad")))))
            .unwrap_err()
            .code(),
        "invalid_cursor",
    );
    owner_commands::initialize(&store)?;
    assert_eq!(
        reader
            .query(CoreQuery::TasksPage(request(second.next_cursor)))
            .unwrap_err()
            .code(),
        "snapshot_expired",
    );
    Ok(())
}

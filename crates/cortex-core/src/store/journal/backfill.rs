//! Move inline display history in one bounded, interruptible pass per executor.
//! Each cursor advances in the same commit that publishes its references.

use super::{is_reference, pack_batch, MAX_RECORD};
use crate::{
    error::refuse,
    store::{outbox, OpenMode, ProjectKey, Store},
    CoreResult,
};
use rusqlite::{types::ValueRef, Connection, OptionalExtension, Statement};
use serde::Deserialize;
use std::{
    io::{BufRead, BufReader, Read},
    path::Path,
    sync::mpsc::{self, Receiver, RecvTimeoutError},
    thread::{self, JoinHandle},
    time::Duration,
};

pub(crate) struct Backfill {
    stop: mpsc::Sender<()>,
    thread: Option<JoinHandle<()>>,
}

impl Drop for Backfill {
    fn drop(&mut self) {
        let _ = self.stop.send(());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

pub(crate) fn start(key: ProjectKey) -> CoreResult<Backfill> {
    let (stop, receiver) = mpsc::channel();
    let thread = thread::Builder::new()
        .name("cortex-history-backfill".into())
        .spawn(move || {
            // Busy foreground writers take priority. Resume at the last
            // committed cursor after contention, without blocking shutdown.
            for retry in 0..=5 {
                let Err(error) = run(key.clone(), &receiver) else {
                    break;
                };
                if error.code() == "busy" && retry < 5 {
                    if matches!(
                        receiver.recv_timeout(Duration::from_millis(100 << retry)),
                        Err(RecvTimeoutError::Timeout)
                    ) {
                        continue;
                    }
                    break;
                }
                // A failed append leaves the original inline row readable. Retry
                // on the next activation, without logging any session or body.
                eprintln!("history backfill deferred ({})", error.code());
                break;
            }
        })?;
    Ok(Backfill {
        stop,
        thread: Some(thread),
    })
}

struct Source {
    kind: &'static str,
    table: &'static str,
    candidate: &'static str,
    replace: &'static str,
}

const TEXT: Source = Source {
    kind: "text",
    table: "host_transcript",
    candidate: "CASE WHEN octet_length(text)<=?5 THEN text END",
    replace: "UPDATE host_transcript SET text=?1
              WHERE session_id=?2 AND seq=?3 AND text=?4 RETURNING 1",
};
const UPDATE: Source = Source {
    kind: "update",
    table: "host_updates",
    candidate: "CASE WHEN octet_length(update_json)<=?5 THEN update_json END",
    replace: "UPDATE host_updates SET update_json=?1
              WHERE session_id=?2 AND seq=?3 AND update_json=?4 RETURNING 1",
};

// Count matched logical rows even when an INSTEAD OF trigger writes the
// underlying history index. A concurrent edit matches no row.
fn replace_body(
    statement: &mut Statement<'_>,
    reference: &str,
    session: &str,
    seq: i64,
    raw: &str,
) -> CoreResult<bool> {
    Ok(statement
        .query_one((reference, session, seq, raw), |_| Ok(()))
        .optional()?
        .is_some())
}

type Cursor = (String, i64);
type Body = (i64, String);

fn verified_body(
    db: &Connection,
    session: &str,
    seq: i64,
    kind: &str,
    reference: &str,
) -> CoreResult<String> {
    let body = super::resolve(db, session, seq, kind, reference.to_owned())?;
    // SQL consumers select tool calls and results by the fields beside the
    // pointer. Resolving its byte range alone cannot detect a stale index.
    if kind == "update" {
        let mut indexed: serde_json::Value = serde_json::from_str(reference)?;
        indexed
            .as_object_mut()
            .and_then(|object| object.remove(super::FIELD))
            .ok_or(super::INVALID)?;
        if super::projection(kind, &body).as_ref() != Some(&indexed) {
            return Err(super::INVALID);
        }
    }
    Ok(body)
}

/// Called once with the exclusive access fence, triggers disabled, and the
/// cutover transaction open. Check old ranges before appending anything. A
/// missing tail must never become valid by coincidence during the import.
pub(in crate::store) fn prepare_cutover(db: &Connection, root: &Path) -> CoreResult<()> {
    let _readers = super::ReadScope::start();
    for (source, column) in [
        (TEXT, "text,kind,message_id,created_at"),
        (UPDATE, "update_json"),
    ] {
        let mut query = db.prepare(&format!(
            "SELECT session_id,seq,{column} FROM {}",
            source.table
        ))?;
        let mut rows = query.query([])?;
        while let Some(row) = rows.next()? {
            let ValueRef::Text(raw) = row.get_ref(2)? else {
                continue;
            };
            let Ok(raw) = std::str::from_utf8(raw) else {
                continue;
            };
            if !is_reference(source.kind, raw) {
                continue;
            }
            let session: String = row.get(0)?;
            let seq = row.get(1)?;
            if source.kind == "text" && raw.starts_with(super::stream::PREFIX) {
                if row.get::<_, String>(3)? != "agent_message" {
                    return Err(super::INVALID);
                }
                super::stream::verify_index(
                    root,
                    &session,
                    seq,
                    raw,
                    &row.get::<_, Option<String>>(4)?.ok_or(super::INVALID)?,
                    &row.get::<_, String>(5)?,
                )?;
            } else {
                verified_body(db, &session, seq, source.kind, raw)?;
            }
        }
    }

    // Ignore any background cursor. Even sessions preceding it can have
    // inline rows from an older writer. Read each new line back from disk.
    for source in [TEXT, UPDATE] {
        let Some(end) = source.tail(db)? else {
            continue;
        };
        let mut after = (String::new(), i64::MIN);
        let mut first = true;
        let mut scanned_session = None;
        let mut replace = db.prepare(source.replace)?;
        while first || after < end {
            let before = after.clone();
            let mut bodies = source.page(db, &mut after, &end, first)?;
            if !first && after <= before {
                return refuse("migration_integrity_failed");
            }
            let session = &after.0;
            if !bodies.is_empty() && scanned_session.as_ref() != Some(session) {
                if reuse_cutover_rows(db, root, &source, session, &mut replace)? {
                    // Re-read only this page's original range. Later pages
                    // already skip the references installed during the scan.
                    let mut page_start = before;
                    bodies = source.page(db, &mut page_start, &after, first)?;
                }
                scanned_session = Some(session.clone());
            }
            first = false;
            let rows: Vec<_> = bodies
                .iter()
                .map(|(seq, raw)| (*seq, source.kind, raw.as_str()))
                .collect();
            let packed = pack_batch(root, session, &rows)?;
            if packed.len() != bodies.len() {
                return refuse("migration_integrity_failed");
            }
            for ((seq, raw), reference) in bodies.iter().zip(packed) {
                if reference != *raw
                    && (verified_body(db, session, *seq, source.kind, &reference)? != *raw
                        || !replace_body(&mut replace, &reference, session, *seq, raw)?)
                {
                    return refuse("migration_integrity_failed");
                }
            }
        }
        source.checkpoint(db, &after, true)?;
    }
    Ok(())
}

/// An interrupted cutover can leave complete lines in the regular session
/// journal. Reuse a line only when its exact body is still an inline SQLite
/// row at the same session, kind and sequence. No line creates a new row.
fn reuse_cutover_rows(
    db: &Connection,
    root: &Path,
    source: &Source,
    session: &str,
    replace: &mut Statement<'_>,
) -> CoreResult<bool> {
    let file = match super::files::reader(root, &super::stream_name(session, None)) {
        Ok(file) => file,
        Err(error) if error.code() == "jsonl_body_missing" => return Ok(false),
        Err(error) => return Err(error),
    };
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct ExistingLine {
        session: String,
        attempt: Option<String>,
        seq: i64,
        kind: String,
        body: String,
    }

    let mut reader = BufReader::new(file);
    let mut line = Vec::new();
    let mut offset = 0u64;
    let mut changed = false;
    loop {
        line.clear();
        let start = offset;
        let read = (&mut reader)
            .take((MAX_RECORD + 1) as u64)
            .read_until(b'\n', &mut line)?;
        if read == 0 {
            break;
        }
        offset += read as u64;
        if !line.ends_with(b"\n") {
            offset += reader.skip_until(b'\n')? as u64;
            continue;
        }
        if line.len() > MAX_RECORD {
            continue;
        }
        let Ok(record) = serde_json::from_slice::<ExistingLine>(&line) else {
            continue;
        };
        if record.session != session
            || record.kind != source.kind
            || record.attempt.is_some()
            || is_reference(source.kind, &record.body)
        {
            continue;
        }
        let Some(mut meta) = super::projection(source.kind, &record.body) else {
            continue;
        };
        let pointer = super::Pointer(start, line.len(), crate::digest(&line));
        let reference = if meta.is_null() {
            format!("{}{}", super::PREFIX, serde_json::to_string(&pointer)?)
        } else {
            meta[super::FIELD] = serde_json::to_value(pointer)?;
            meta.to_string()
        };
        if replace_body(replace, &reference, session, record.seq, &record.body)? {
            if !changed {
                // The interrupted writer may have exited before syncing this
                // otherwise complete line.
                reader.get_ref().sync_data()?;
            }
            if verified_body(db, session, record.seq, source.kind, &reference)? != record.body {
                return refuse("migration_integrity_failed");
            }
            changed = true;
        }
    }
    Ok(changed)
}

fn run(key: ProjectKey, stop: &Receiver<()>) -> CoreResult<()> {
    let wait = Duration::from_millis(100);
    let store = Store::open_with_wait(key, OpenMode::RuntimeValidate, wait, wait)?;
    // Only the initializing writer installs the optional progress table.
    if !store.read(|db| {
        Ok(db.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='history_jsonl_progress')",
            [], |row| row.get::<_, bool>(0),
        )?)
    })? {
        return Ok(());
    }
    for source in [TEXT, UPDATE] {
        let Some(mut after) = store.read(|db| source.resume(db))? else {
            continue;
        };
        let end = store.read(|db| source.tail(db))?;
        if end.is_none() && after.0.is_empty() {
            continue;
        }
        let end = end.unwrap_or_default();
        if after >= end {
            // A purge may have removed the remainder between activations.
            store.write_tracked(true, |tx| {
                source.checkpoint(tx, &after, true)?;
                Ok(((), false))
            })?;
        }
        while after < end {
            if !matches!(
                stop.recv_timeout(Duration::from_millis(5)),
                Err(RecvTimeoutError::Timeout)
            ) {
                return Ok(());
            }
            // Keep the shared access fence across the entire page, including
            // file I/O, so an exclusive purge cannot unlink then race a new
            // append. No SQLite transaction spans the append or its sync.
            let _guard = store.access()?;
            let before = after.clone();
            let bodies = store.read(|db| source.page(db, &mut after, &end, false))?;
            if before == after {
                after = end.clone(); // The remainder was purged between pages.
            }
            let session = &after.0;
            let rows: Vec<_> = bodies
                .iter()
                .map(|(seq, raw)| (*seq, source.kind, raw.as_str()))
                .collect();
            let packed = pack_batch(&store.key().directory(), session, &rows)?;
            // Skip transactions for pages of already published references
            // and malformed updates. Always persist completion.
            let changed = !packed.iter().eq(bodies.iter().map(|(_, raw)| raw));
            if !changed && after < end {
                continue;
            }
            store.write_tracked(true, |tx| {
                if changed {
                    source.publish(tx, session, &bodies, &packed)?;
                }
                source.checkpoint(tx, &after, after == end)?;
                Ok(((), false)) // No observable change or commit signal.
            })?;
        }
    }
    Ok(())
}

impl Source {
    fn tail(&self, db: &Connection) -> CoreResult<Option<Cursor>> {
        let tail = format!(
            "SELECT session_id,seq FROM {} ORDER BY session_id DESC,seq DESC LIMIT 1",
            self.table
        );
        Ok(db
            .query_row(&tail, [], |row| Ok((row.get(0)?, row.get(1)?)))
            .optional()?)
    }

    fn resume(&self, db: &Connection) -> CoreResult<Option<Cursor>> {
        let state = db
            .query_row(
                "SELECT session_id,seq,complete FROM history_jsonl_progress WHERE kind=?",
                [self.kind],
                |row| Ok((row.get(0)?, row.get(1)?, row.get::<_, bool>(2)?)),
            )
            .optional()?;
        Ok(match state {
            Some((_, _, true)) => None,
            Some((session, seq, false)) => Some((session, seq)),
            None => Some((String::new(), i64::MIN)),
        })
    }

    fn checkpoint(&self, db: &Connection, cursor: &Cursor, complete: bool) -> CoreResult<()> {
        let (session, seq) = if complete {
            ("", 0)
        } else {
            (cursor.0.as_str(), cursor.1)
        };
        db.execute(
            "INSERT INTO history_jsonl_progress(kind,session_id,seq,complete) VALUES (?,?,?,?)
             ON CONFLICT(kind) DO UPDATE SET session_id=excluded.session_id,
             seq=excluded.seq,complete=excluded.complete
             WHERE complete=0 AND (excluded.complete=1 OR (session_id,seq)<(excluded.session_id,excluded.seq))",
            (self.kind, session, seq, complete),
        )?;
        Ok(())
    }

    /// Limit scanned rows even in an already migrated database. Stop at a
    /// session boundary once collecting bodies, and at 1 MiB or one larger row.
    fn page(
        &self,
        db: &Connection,
        after: &mut Cursor,
        end: &Cursor,
        first: bool,
    ) -> CoreResult<Vec<Body>> {
        let lower = if first { ">=" } else { ">" };
        let sql = format!(
            "SELECT session_id,seq,{} FROM {}
             WHERE (session_id,seq){lower}(?1,?2) AND (session_id,seq)<=(?3,?4)
             ORDER BY session_id,seq LIMIT 512",
            self.candidate, self.table
        );
        let mut query = db.prepare(&sql)?;
        let mut rows = query.query((&after.0, after.1, &end.0, end.1, MAX_RECORD as i64))?;
        let mut bodies = Vec::new();
        let mut bytes = 0;
        while let Some(row) = rows.next()? {
            let session = row.get::<_, String>(0)?;
            if !bodies.is_empty() && session != after.0 {
                break;
            }
            let seq = row.get(1)?;
            let ValueRef::Text(raw) = row.get_ref(2)? else {
                *after = (session, seq);
                continue;
            };
            if bytes > 0 && bytes + raw.len() > 1024 * 1024 {
                break;
            }
            *after = (session, seq);
            bytes += raw.len();
            let Ok(raw) = std::str::from_utf8(raw) else {
                continue;
            };
            if is_reference(self.kind, raw) {
                continue;
            }
            bodies.push((seq, raw.to_owned()));
            if bodies.len() == 64 {
                break;
            }
        }
        Ok(bodies)
    }

    fn publish(
        &self,
        db: &Connection,
        session: &str,
        bodies: &[Body],
        packed: &[String],
    ) -> CoreResult<()> {
        outbox::suppress_for_transaction(db, "history_reset", session)?;
        let mut replace = db.prepare(self.replace)?;
        for ((seq, raw), reference) in bodies.iter().zip(packed) {
            // A foreground edit wins. The unmatched append remains unreachable,
            // just as when a process exits between append and SQLite commit.
            if reference != raw {
                replace_body(&mut replace, reference, session, *seq, raw)?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{
        journal::{resolve, tests::Scratch},
        StoreChannel,
    };

    #[test]
    fn backfills_all_sizes_across_pages_without_notifying() -> CoreResult<()> {
        let project = Scratch::new();
        let key = ProjectKey::new(project.0.canonicalize()?, StoreChannel::Dev)?;
        let store = Store::open(key.clone(), OpenMode::Initialize)?;
        let text = "ю".repeat(1024);
        let update = serde_json::json!({
            "sessionUpdate": "tool_call", "toolCallId": "c", "title": "Build", "rawOutput": text
        })
        .to_string();
        let notice = serde_json::json!({"sessionUpdate":"workspace_runtime_notice", "text":text})
            .to_string();
        let snapshot = serde_json::json!({
            "sessionUpdate":"workspace_result",
            "resultSnapshot":{"sourceEventId":123,"summary":"done"}
        })
        .to_string();
        let outbox_count = |db: &Connection| -> rusqlite::Result<i64> {
            db.query_row("SELECT count(*) FROM workspace_outbox", [], |row| {
                row.get(0)
            })
        };
        let before = store.write(|db| {
            db.execute_batch(
                "INSERT INTO acp_host_sessions VALUES ('s','/fixture',NULL,'{}','{}','[]','now',NULL);
                 INSERT INTO workspace_projects VALUES ('p','/fixture','owner','now',1);
                 INSERT INTO workspace_tasks(task_id,project_id,description,created_at)
                  VALUES ('task','p','description','now');
                 INSERT INTO workspace_executions VALUES ('exec','task','runtime','s',1,1,'now');
                 WITH RECURSIVE n(i) AS (SELECT 0 UNION ALL SELECT i+1 FROM n WHERE i<512)
                  INSERT INTO host_updates SELECT 's',i,'{}','now' FROM n;"
            )?;
            db.execute(
                "INSERT INTO host_transcript(session_id,seq,kind,text,created_at)
                 VALUES ('s',513,'user_message','Hi','now'),('s',514,'agent_message',?1,'now')",
                [&text],
            )?;
            db.execute("INSERT INTO host_updates VALUES ('s',515,?,'now')", [&text])?;
            db.execute(
                "WITH RECURSIVE n(i) AS (SELECT 516 UNION ALL SELECT i+1 FROM n WHERE i<580)
                 INSERT INTO host_updates SELECT 's',i,?,'now' FROM n",
                [&update],
            )?;
            db.execute("INSERT INTO host_updates VALUES ('s',581,?,'now')", [&notice])?;
            db.execute("INSERT INTO host_updates VALUES ('s',582,?,'now')", [&snapshot])?;
            Ok(outbox_count(db)?)
        })?;
        assert!(before > 0);
        let migrate = || -> CoreResult<_> {
            let (_stop, receiver) = mpsc::channel();
            run(key.clone(), &receiver)?;
            store.read(|db| {
                assert_eq!(outbox_count(db)?, before);
                assert!(TEXT.resume(db)?.is_none() && UPDATE.resume(db)?.is_none());
                let read = |sql: &str| db.query_row(sql, [], |row| row.get::<_, String>(0));
                let owner = read("SELECT text FROM host_transcript WHERE seq=513")?;
                assert!(is_reference("text", &owner));
                assert_eq!(resolve(db, "s", 513, "text", owner.clone())?, "Hi");
                assert_eq!(
                    read("SELECT update_json FROM host_updates WHERE seq=515")?,
                    text
                );
                let tiny = read("SELECT update_json FROM host_updates WHERE seq=512")?;
                assert!(is_reference("update", &tiny));
                assert_eq!(resolve(db, "s", 512, "update", tiny.clone())?, "{}");
                let runtime = read("SELECT update_json FROM host_updates WHERE seq=581")?;
                assert!(is_reference("update", &runtime));
                assert_eq!(resolve(db, "s", 581, "update", runtime.clone())?, notice);
                let result = read(
                    "SELECT update_json FROM host_updates WHERE seq=582
                     AND json_extract(update_json,'$.resultSnapshot.sourceEventId')=123
                     AND json_type(update_json,'$.resultSnapshot.summary') IS NULL"
                )?;
                assert!(is_reference("update", &result));
                assert_eq!(resolve(db, "s", 582, "update", result.clone())?, snapshot);
                assert_eq!(
                    db.query_row(
                        "SELECT count(*) FROM host_updates WHERE session_id='s'
                         AND json_valid(update_json) AND json_extract(update_json,'$.toolCallId')='c'
                         AND json_extract(update_json,'$.title')='Build'
                         AND json_type(update_json,'$.rawOutput') IS NULL",
                        [], |row| row.get::<_, i64>(0)
                    )?,
                    65
                );
                let message = read("SELECT text FROM host_transcript WHERE seq=514")?;
                assert!(is_reference("text", &message));
                assert_eq!(resolve(db, "s", 514, "text", message.clone())?, text);
                let mut references = vec![message, owner, tiny, runtime, result];
                for seq in 516..=580 {
                    let raw: String = db.query_row(
                        "SELECT update_json FROM host_updates WHERE session_id='s' AND seq=?",
                        [seq],
                        |row| row.get(0),
                    )?;
                    assert!(is_reference("update", &raw));
                    assert_eq!(resolve(db, "s", seq, "update", raw.clone())?, update);
                    references.push(raw);
                }
                Ok(references)
            })
        };
        assert_eq!(
            migrate()?,
            migrate()?,
            "restart must preserve committed references"
        );
        Ok(())
    }

    #[test]
    fn old_schema_waits_for_initialize_and_incomplete_cursor_resumes() -> CoreResult<()> {
        let project = Scratch::new();
        let key = ProjectKey::new(project.0.canonicalize()?, StoreChannel::Dev)?;
        let store = Store::open(key.clone(), OpenMode::Initialize)?;
        store.write(|db| {
            db.execute_batch(
                "DROP TABLE history_jsonl_progress;
                 INSERT INTO acp_host_sessions VALUES ('s','/fixture',NULL,'{}','{}','[]','now',NULL);
                 INSERT INTO host_transcript(session_id,seq,kind,text,created_at)
                 VALUES ('s',1,'user_message','one','now'),('s',2,'agent_message','two','now');",
            )?;
            Ok(())
        })?;
        drop(store);
        let (_stop, receiver) = mpsc::channel();
        run(key.clone(), &receiver)?;
        let reader = Store::open(key.clone(), OpenMode::LiveReadOnly)?;
        reader.read(|db| {
            assert!(!crate::store::schema::tables(db)?.contains("history_jsonl_progress"));
            Ok(())
        })?;
        drop(reader);
        let store = Store::open(key.clone(), OpenMode::Initialize)?;
        let first = pack_batch(&key.directory(), "s", &[(1, "text", "one")])?;
        store.write(|db| {
            TEXT.publish(db, "s", &[(1, "one".into())], &first)?;
            TEXT.checkpoint(db, &("s".into(), 1), false)?;
            assert_eq!(TEXT.resume(db)?, Some(("s".into(), 1)));
            Ok(())
        })?;
        let (_stop, receiver) = mpsc::channel();
        run(key, &receiver)?;
        store.read(|db| {
            assert!(TEXT.resume(db)?.is_none());
            let read = |seq: i64| {
                db.query_row(
                    "SELECT text FROM host_transcript WHERE seq=?",
                    [seq],
                    |row| row.get::<_, String>(0),
                )
            };
            assert_eq!(read(1)?, first[0]);
            let second = read(2)?;
            assert!(is_reference("text", &second));
            assert_eq!(resolve(db, "s", 2, "text", second)?, "two");
            Ok(())
        })
    }

    #[test]
    fn foreground_change_after_scan_wins() -> CoreResult<()> {
        let db = Connection::open_in_memory()?;
        db.execute_batch(
            "CREATE TABLE host_transcript(session_id TEXT,seq INTEGER,kind TEXT,text TEXT);
             INSERT INTO host_transcript VALUES ('s',1,'agent_message','edited'),
                                                ('s',2,'user_message','new');",
        )?;
        let tx = db.unchecked_transaction()?;
        TEXT.publish(
            &tx,
            "s",
            &[(1, "old".into()), (2, "old".into())],
            &["replacement".into(), "replacement".into()],
        )?;
        tx.commit()?;
        assert_eq!(db.total_changes(), 2);
        Ok(())
    }
}

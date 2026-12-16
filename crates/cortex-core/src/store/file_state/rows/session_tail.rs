//! Inspect stream recovery positions from a committed generation. Retain
//! one candidate per session unless a historical edit requires reconstruction.
use super::{live::LiveState, scan::GenerationScan, Cell, Change, Record};
use crate::store::file_state::log;
use crate::{store::journal::stream::PREFIX, CoreError, CoreResult};
use std::{
    collections::{BTreeMap, HashMap},
    path::Path,
};

const INVALID: CoreError = CoreError::Refused("unsupported_storage");
const REBUILD_REQUIRED: &str = "session_tail_rebuild_required";

#[derive(Debug, PartialEq, Eq)]
pub(in crate::store) struct StreamPointer {
    pub(in crate::store) seq: i64,
    pub(in crate::store) raw: String,
    pub(in crate::store) message_id: String,
    pub(in crate::store) created_at: String,
}

#[derive(Debug, PartialEq, Eq)]
pub(in crate::store) struct SessionTail {
    pub(in crate::store) task: Option<String>,
    pub(in crate::store) last_seq: i64,
    pub(in crate::store) pointer: Option<StreamPointer>,
}

struct Session {
    active: bool,
    task: Option<String>,
    transcript: i64,
    updates: i64,
    pointer: Option<StreamPointer>,
}

impl Session {
    fn new(task: Option<String>) -> Self {
        Self {
            active: true,
            task,
            transcript: -1,
            updates: -1,
            pointer: None,
        }
    }

    fn last_seq(&self) -> i64 {
        self.transcript.max(self.updates)
    }

    fn check_activity(&self, task: &str, seq: i64) -> CoreResult<()> {
        if !self.active
            || self.task.as_deref() != Some(task)
            || self.last_seq().checked_add(1) != Some(seq)
        {
            return Err(CoreError::Refused("invalid_task_history"));
        }
        Ok(())
    }

    fn advance(&mut self, transcript: bool, seq: i64) -> CoreResult<()> {
        let latest = if transcript {
            &mut self.transcript
        } else {
            &mut self.updates
        };
        // Imports may have populated the same session out of sequence order.
        // A keyed rebuild distinguishes that from an older duplicate.
        if seq <= *latest {
            return needs_rebuild();
        }
        *latest = seq;
        Ok(())
    }

    fn observe_pointer(
        &mut self,
        seq: i64,
        kind: &str,
        raw: &str,
        message_id: Option<&str>,
        created_at: &str,
    ) -> CoreResult<()> {
        if kind == "agent_message" && raw.starts_with(PREFIX) {
            self.pointer = Some(StreamPointer {
                seq,
                raw: raw.to_owned(),
                message_id: message_id
                    .ok_or(CoreError::Refused(REBUILD_REQUIRED))?
                    .to_owned(),
                created_at: created_at.to_owned(),
            });
        }
        Ok(())
    }
}

#[derive(Default)]
struct TailScan {
    sessions: BTreeMap<String, Session>,
    keys: HashMap<i64, String>,
    transcript_key: i64,
    update_key: i64,
    transcript_counter: i64,
}

fn needs_rebuild<T>() -> CoreResult<T> {
    Err(CoreError::Refused(REBUILD_REQUIRED))
}

fn field<'a>(columns: &[String], row: &'a [Cell], name: &str) -> CoreResult<&'a Cell> {
    super::column(columns, name)
        .and_then(|i| row.get(i))
        .ok_or(INVALID)
}

fn integer(cell: &Cell) -> CoreResult<i64> {
    match cell {
        Cell::Integer(value) => Ok(*value),
        _ => Err(INVALID),
    }
}

fn string(cell: &Cell) -> CoreResult<&str> {
    match cell {
        Cell::Text(value) => Ok(value),
        _ => Err(INVALID),
    }
}

fn optional_string(cell: &Cell) -> CoreResult<Option<&str>> {
    match cell {
        Cell::Null => Ok(None),
        _ => string(cell).map(Some),
    }
}

impl TailScan {
    fn observe(&mut self, table: &str, columns: &[String], row: &[Cell]) -> CoreResult<()> {
        let get = |name| field(columns, row, name);
        match table {
            "acp_host_sessions" => {
                let key = integer(get("rowid")?)?;
                let session_id = string(get("session_id")?)?;
                let task = optional_string(get("task_id")?)?.map(str::to_owned);
                if let Some(previous) = self.keys.get(&key) {
                    if previous != session_id {
                        return needs_rebuild();
                    }
                    let session = self.sessions.get_mut(session_id).ok_or(INVALID)?;
                    session.active = true;
                    session.task = task;
                } else {
                    if self.sessions.contains_key(session_id) {
                        return needs_rebuild();
                    }
                    self.keys.insert(key, session_id.to_owned());
                    self.sessions
                        .insert(session_id.to_owned(), Session::new(task));
                }
            }
            "host_transcript" | "host_updates" => {
                let transcript = table == "host_transcript";
                let watermark = if transcript {
                    &mut self.transcript_key
                } else {
                    &mut self.update_key
                };
                let key = integer(get(if transcript { "id" } else { "rowid" })?)?;
                if key <= *watermark {
                    return needs_rebuild();
                }
                *watermark = key;
                let id = string(get("session_id")?)?;
                let Some(session) = self.sessions.get_mut(id).filter(|session| session.active)
                else {
                    // In a snapshot, sessions precede both history tables.
                    // Replay handles any exceptional cross-table ordering.
                    return needs_rebuild();
                };
                let seq = integer(get("seq")?)?;
                session.advance(transcript, seq)?;
                let created_at = string(get("created_at")?)?;
                if transcript {
                    if columns.len() != 8 {
                        return Err(INVALID);
                    }
                    let kind = string(get("kind")?)?;
                    if !matches!(kind, "agent_message" | "user_message") {
                        return Err(INVALID);
                    }
                    optional_string(get("attachments_json")?)?;
                    session.observe_pointer(
                        seq,
                        kind,
                        string(get("text")?)?,
                        optional_string(get("message_id")?)?,
                        created_at,
                    )?;
                } else {
                    if columns.len() != 5 {
                        return Err(INVALID);
                    }
                    string(get("update_json")?)?;
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn delta(
        &mut self,
        table: &str,
        columns: &[String],
        touched: &[Record],
        rows: &[Record],
    ) -> CoreResult<()> {
        if !matches!(
            table,
            "acp_host_sessions" | "host_updates" | "host_transcript"
        ) {
            return Ok(());
        }
        // Routed deltas can apply touched keys and their replacement rows
        // in separate records. History edits at existing keys may remove
        // older candidates, so rebuild the keyed tails.
        let mut previous = None;
        for touched in touched {
            let [Cell::Integer(expected)] = touched.as_slice() else {
                return Err(INVALID);
            };
            if previous.is_some_and(|last| last >= *expected) {
                return Err(INVALID);
            }
            previous = Some(*expected);
            match table {
                "acp_host_sessions" => {
                    if let Some(session) = self.keys.get(expected) {
                        self.sessions.get_mut(session).ok_or(INVALID)?.active = false;
                    }
                }
                "host_transcript" if *expected <= self.transcript_key => return needs_rebuild(),
                "host_updates" if *expected <= self.update_key => return needs_rebuild(),
                _ => {}
            }
        }
        for row in rows {
            self.observe(table, columns, row)?;
        }
        Ok(())
    }
}

fn observe_tail(scan: &mut TailScan, change: Change<'_>) -> CoreResult<()> {
    match change {
        Change::Reset => {
            *scan = TailScan::default();
            Ok(())
        }
        Change::Row {
            table,
            columns,
            row,
        } => scan.observe(table, columns, row),
        Change::Delta {
            table,
            columns,
            touched,
            rows,
        } => scan.delta(table, columns, touched, rows),
        Change::Sequences(Some(sequences)) => {
            scan.transcript_counter = sequences
                .iter()
                .find(|(_, name, _)| name == "host_transcript")
                .map_or(0, |(_, _, sequence)| *sequence);
            Ok(())
        }
        Change::Sequences(None) => Ok(()),
        Change::Activity(activity) => {
            for row in &activity.rows {
                let session = scan.sessions.get_mut(&row.session).ok_or(INVALID)?;
                session.check_activity(&activity.task_activity, row.seq)?;
                session.updates = row.seq;
                scan.update_key = scan.update_key.checked_add(1).ok_or(INVALID)?;
            }
            for row in &activity.transcript {
                let session = scan.sessions.get_mut(&row.session).ok_or(INVALID)?;
                session.check_activity(&activity.task_activity, row.seq)?;
                session.transcript = row.seq;
                session.observe_pointer(
                    row.seq,
                    &row.kind,
                    &row.text,
                    row.message_id.as_deref(),
                    &row.created,
                )?;
                scan.transcript_key = scan
                    .transcript_key
                    .max(scan.transcript_counter)
                    .checked_add(1)
                    .ok_or(INVALID)?;
                scan.transcript_counter = scan.transcript_key;
            }
            Ok(())
        }
    }
}

struct PointerCandidate {
    session: String,
    seq: i64,
    raw: String,
    message_id: Option<String>,
    created_at: String,
}

fn remember_pointer(
    pointers: &mut BTreeMap<i64, PointerCandidate>,
    key: i64,
    session: &str,
    seq: i64,
    kind: &str,
    raw: &str,
    message_id: Option<&str>,
    created_at: &str,
) {
    if kind == "agent_message" && raw.starts_with(PREFIX) {
        pointers.insert(
            key,
            PointerCandidate {
                session: session.to_owned(),
                seq,
                raw: raw.to_owned(),
                message_id: message_id.map(str::to_owned),
                created_at: created_at.to_owned(),
            },
        );
    }
}

fn remember_row(
    pointers: &mut BTreeMap<i64, PointerCandidate>,
    columns: &[String],
    row: &[Cell],
) -> CoreResult<()> {
    let get = |name| field(columns, row, name);
    remember_pointer(
        pointers,
        integer(get("id")?)?,
        string(get("session_id")?)?,
        integer(get("seq")?)?,
        string(get("kind")?)?,
        string(get("text")?)?,
        optional_string(get("message_id")?)?,
        string(get("created_at")?)?,
    );
    Ok(())
}

fn edited_session_tails(
    scan: &mut GenerationScan<'_>,
) -> CoreResult<BTreeMap<String, SessionTail>> {
    let mut state = LiveState::rebuilding();
    let mut pointers = BTreeMap::new();
    scan.scan(|change| {
        match change {
            Change::Reset => pointers.clear(),
            Change::Row {
                table: "host_transcript",
                columns,
                row,
            } => remember_row(&mut pointers, columns, row)?,
            Change::Delta {
                table: "host_transcript",
                columns,
                touched,
                rows,
            } => {
                for key in touched {
                    let [Cell::Integer(key)] = key.as_slice() else {
                        return Err(INVALID);
                    };
                    pointers.remove(key);
                }
                for row in rows {
                    remember_row(&mut pointers, columns, row)?;
                }
            }
            Change::Activity(activity) => {
                let mut key = state.transcript_key();
                for row in &activity.transcript {
                    key = key.checked_add(1).ok_or(INVALID)?;
                    remember_pointer(
                        &mut pointers,
                        key,
                        &row.session,
                        row.seq,
                        &row.kind,
                        &row.text,
                        row.message_id.as_deref(),
                        &row.created,
                    );
                }
            }
            _ => {}
        }
        state.observe(change)
    })?;
    let mut latest = HashMap::<String, PointerCandidate>::new();
    for candidate in pointers.into_values() {
        let session = candidate.session.clone();
        if latest
            .get(&session)
            .is_none_or(|row| row.seq < candidate.seq)
        {
            latest.insert(session, candidate);
        }
    }
    state
        .sessions()
        .map(|(id, task)| {
            let pointer = match latest.remove(id) {
                Some(row) => Some(StreamPointer {
                    seq: row.seq,
                    raw: row.raw,
                    message_id: row.message_id.ok_or(INVALID)?,
                    created_at: row.created_at,
                }),
                None => None,
            };
            Ok((
                id.to_owned(),
                SessionTail {
                    task: task.map(str::to_owned),
                    last_seq: state.last(id),
                    pointer,
                },
            ))
        })
        .collect()
}

/// Inspect one committed prefix. Keep one candidate per session for the
/// append-only path. Reconstruct physical row keys from the same prefix if
/// an import or edit can invalidate a tail.
pub(in crate::store) fn session_tails(
    root: &Path,
    generation: &str,
    project_root: &str,
) -> CoreResult<BTreeMap<String, SessionTail>> {
    let cursor = log::Cursor::default();
    let mut generation = GenerationScan::new(root, generation, project_root, &cursor)?;
    let mut scan = TailScan::default();
    match generation.scan(|change| observe_tail(&mut scan, change)) {
        Err(CoreError::Refused(REBUILD_REQUIRED)) => edited_session_tails(&mut generation),
        Err(error) => Err(error),
        Ok(()) => Ok(scan
            .sessions
            .into_iter()
            .filter(|(_, session)| session.active)
            .map(|(id, session)| {
                (
                    id,
                    SessionTail {
                        last_seq: session.last_seq(),
                        pointer: session.pointer,
                        task: session.task,
                    },
                )
            })
            .collect()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{
        file_state::{activity, log, memory, replay, rows::Catalog, scratch, scratch_db},
        journal::tests::Scratch,
    };
    use rusqlite::{Connection, OptionalExtension};

    fn projected_tail(db: &Connection, session: &str) -> CoreResult<SessionTail> {
        let task = db.query_row(
            "SELECT task_id FROM acp_host_sessions WHERE session_id=?1",
            [session],
            |row| row.get(0),
        )?;
        let last_seq = db.query_row(
            "SELECT max(
                coalesce((SELECT max(seq) FROM host_transcript WHERE session_id=?1),-1),
                coalesce((SELECT max(seq) FROM host_updates WHERE session_id=?1),-1))",
            [session],
            |row| row.get(0),
        )?;
        let pointer = db
            .query_row(
                "SELECT seq,text,message_id,created_at FROM host_transcript
                 WHERE session_id=?1 AND kind='agent_message' AND substr(text,1,length(?2))=?2
                 ORDER BY seq DESC LIMIT 1",
                (session, PREFIX),
                |row| {
                    Ok(StreamPointer {
                        seq: row.get(0)?,
                        raw: row.get(1)?,
                        message_id: row.get(2)?,
                        created_at: row.get(3)?,
                    })
                },
            )
            .optional()?;
        Ok(SessionTail {
            task,
            last_seq,
            pointer,
        })
    }

    #[test]
    fn cold_tails_match_ordered_sql_replay_after_deleting_latest_pointer() -> CoreResult<()> {
        let state = Scratch::new();
        let root = &state.0;
        let id = uuid::Uuid::new_v4().simple().to_string();
        let source = memory()?;
        source.execute_batch(
            "INSERT INTO tasks VALUES ('task','/fixture','now');
             INSERT INTO acp_host_sessions VALUES
                ('s','/fixture','task','{}','{}','[]','now',NULL),
                ('empty','/fixture',NULL,'{}','{}','[]','now',NULL);
             INSERT INTO host_transcript(id,session_id,seq,kind,text,created_at) VALUES
                (42,'s',0,'user_message','hello','t0');
             DELETE FROM host_transcript WHERE id=42;",
        )?;
        source.execute(
            "INSERT INTO host_transcript(id,session_id,seq,kind,text,message_id,created_at)
             VALUES (7,'s',0,'agent_message',?,'msg0','t0')",
            [format!("{PREFIX}snapshot-pointer")],
        )?;
        let mut writer = log::create(root, &id, &Catalog::load(&source)?.snapshot(&source)?)?;

        let update = activity::Activity {
            task_activity: "task".into(),
            seed: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into(),
            at: "t1".into(),
            rows: vec![activity::Update {
                session: "s".into(),
                seq: 1,
                body: "{}".into(),
                created: "t1".into(),
            }],
            transcript: Vec::new(),
        };
        let transcript = activity::Activity {
            task_activity: "task".into(),
            seed: "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".into(),
            at: "t2".into(),
            rows: Vec::new(),
            transcript: vec![activity::Transcript {
                session: "s".into(),
                seq: 2,
                kind: "agent_message".into(),
                text: format!("{PREFIX}typed-pointer"),
                attachments: None,
                message_id: Some("msg2".into()),
                created: "t2".into(),
            }],
        };
        for activity in [update, transcript] {
            log::append_routed(
                root,
                &id,
                &mut writer,
                Some("task"),
                &serde_json::to_vec(&activity)?,
            )?;
        }

        let file = scratch::Scratch::new(root)?;
        let reader = scratch_db(&file, true)?;
        let catalog = Catalog::load(&reader)?;
        catalog.install(&reader)?;
        let mut cursor = log::Cursor::default();
        replay(&reader, root, &id, &mut cursor, &catalog)?;
        let compare = || -> CoreResult<()> {
            let tails = session_tails(root, &id, "/fixture")?;
            assert_eq!(tails.len(), 2);
            for session in ["s", "empty"] {
                assert_eq!(tails[session], projected_tail(&reader, session)?);
            }
            assert_eq!(tails["s"].pointer.as_ref().unwrap().seq, 2);
            Ok(())
        };
        compare()?;
        let tx = reader.unchecked_transaction()?;
        let inserted = tx.query_row(
            "INSERT INTO host_transcript(session_id,seq,kind,text,created_at)
             VALUES ('s',3,'user_message','next','t3') RETURNING seq",
            [],
            |row| row.get::<_, i64>(0),
        )?;
        assert_eq!(inserted, 3);
        let delta = catalog.take(&tx)?;
        tx.rollback()?;
        log::append(root, &id, &mut writer, &delta)?;
        replay(&reader, root, &id, &mut cursor, &catalog)?;
        compare()?;

        let tx = reader.unchecked_transaction()?;
        tx.execute(
            "DELETE FROM host_transcript WHERE session_id='s' AND seq=2",
            [],
        )?;
        let delta = catalog.take(&tx)?;
        tx.rollback()?;
        log::append(root, &id, &mut writer, &delta)?;
        replay(&reader, root, &id, &mut cursor, &catalog)?;
        let replayed = projected_tail(&reader, "s")?;
        assert_eq!(replayed.pointer.as_ref().unwrap().seq, 0);
        assert_eq!(session_tails(root, &id, "/fixture")?["s"], replayed);
        Ok(())
    }
}

//! An independently durable log for validated, display-only agent text.
//! The scheduler owner serializes appends per session. A complete line is
//! committed even if the process exits before publishing its SQLite index.
use super::{cache, files, Pointer, INVALID, MAX_RECORD};
use crate::{digest, store::Store, CoreError, CoreResult};
use rusqlite::{Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs::File,
    io::{BufRead, BufReader, Read, Seek, SeekFrom, Write},
    os::unix::fs::{FileExt, MetadataExt},
    path::Path,
};

pub const PREFIX: &str = "\u{1e}cortex-stream-v1:";
const KIND: &str = "agent_message";

pub(in crate::store) fn name(session: &str) -> String {
    digest(format!("agent_message\0{session}").as_bytes())
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Message<T> {
    session: T,
    seq: i64,
    kind: T,
    message_id: T,
    created_at: T,
    body: T,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "present_offset"
    )]
    continuation_offset: Option<usize>,
    checksum: String,
}

// Only absence denotes a first line. An explicit null is malformed.
fn present_offset<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<usize>, D::Error> {
    usize::deserialize(d).map(Some)
}

impl<T: Serialize> Message<T> {
    fn checksum(&self) -> CoreResult<String> {
        let (s, n, k, id, at, body) = (
            &self.session,
            self.seq,
            &self.kind,
            &self.message_id,
            &self.created_at,
            &self.body,
        );
        let bytes = match self.continuation_offset {
            None => serde_json::to_vec(&(s, n, k, id, at, body))?,
            Some(offset) => serde_json::to_vec(&(s, n, k, id, at, body, offset))?,
        };
        Ok(digest(&bytes))
    }
}

impl<T: AsRef<str>> Message<T> {
    fn check_continuation(&self, len: usize, seq: i64, id: &str, at: &str) -> CoreResult<()> {
        if self.continuation_offset != Some(len)
            || self.seq != seq
            || self.message_id.as_ref() != id
            || self.created_at.as_ref() != at
        {
            return Err(INVALID);
        }
        Ok(())
    }
}

fn decode(line: &[u8], session: &str) -> CoreResult<Message<String>> {
    let record: Message<String> = serde_json::from_slice(line)?;
    if record.session != session
        || record.kind != KIND
        || record.seq < 0
        || record.message_id.is_empty()
        || record.created_at.is_empty()
        || record.checksum != record.checksum()?
    {
        return Err(INVALID);
    }
    Ok(record)
}

fn decode_range(bytes: &[u8], session: &str) -> CoreResult<Message<String>> {
    let mut lines = bytes.split_inclusive(|&byte| byte == b'\n');
    let first = lines.next().ok_or(INVALID)?;
    let mut message = decode(first, session)?;
    if message.continuation_offset.is_some() {
        return Err(INVALID);
    }
    let mut len = first.len();
    for line in lines {
        let part = decode(line, session)?;
        part.check_continuation(len, message.seq, &message.message_id, &message.created_at)?;
        message.body.push_str(&part.body);
        len += line.len();
    }
    Ok(message)
}

fn parse(raw: &str) -> CoreResult<Pointer> {
    let p: Pointer = serde_json::from_str(raw.strip_prefix(PREFIX).ok_or(INVALID)?)?;
    if !(1..=MAX_RECORD).contains(&p.1) || p.2.len() != 64 || p.0.checked_add(p.1 as u64).is_none()
    {
        return Err(INVALID);
    }
    Ok(p)
}

// A group's byte count and hash include every terminating LF. Recovery uses
// the same accumulator as the writer and never retains the pending bodies.
struct Group {
    seq: i64,
    id: String,
    at: String,
    offset: u64,
    len: usize,
    hash: Sha256,
}

impl Group {
    fn new(offset: u64, seq: i64, id: String, at: String) -> Self {
        Self {
            seq,
            id,
            at,
            offset,
            len: 0,
            hash: Sha256::new(),
        }
    }

    fn include(&mut self, line: &[u8]) {
        self.hash.update(line);
        self.len += line.len();
    }

    fn pointer(&self) -> CoreResult<String> {
        let p = Pointer(
            self.offset,
            self.len,
            format!("{:x}", self.hash.clone().finalize()),
        );
        Ok(format!("{PREFIX}{}", serde_json::to_string(&p)?))
    }
}

/// One unpublished message. The scheduler owner serializes pushes per
/// session under the store access fence and stops on an uncertain outcome.
#[derive(Default)]
pub struct Range {
    group: Option<Group>,
    session: String,
    file: (u64, u64),
}

impl Range {
    pub fn push(
        &mut self,
        root: &Path,
        session: &str,
        seq: i64,
        message_id: &str,
        text: &str,
        created_at: &str,
    ) -> CoreResult<()> {
        let previous = self.group.as_ref();
        let len = previous.map_or(0, |g| g.len);
        if seq < 0
            || session.is_empty()
            || message_id.is_empty()
            || created_at.is_empty()
            || text.len() > MAX_RECORD
        {
            return Err(INVALID);
        }
        if previous.is_some() && self.session != session {
            return Err(INVALID);
        }
        if [session, message_id, created_at, text]
            .iter()
            .try_fold(MAX_RECORD - len, |remaining, field| {
                remaining.checked_sub(field.len())
            })
            .is_none()
        {
            return Err(CoreError::Refused("history_stream_record_too_large"));
        }
        let mut record = Message {
            session,
            seq,
            kind: KIND,
            message_id,
            created_at,
            body: text,
            continuation_offset: previous.map(|g| g.len),
            checksum: String::new(),
        };
        if let Some(g) = previous {
            record.check_continuation(g.len, g.seq, &g.id, &g.at)?;
        }
        record.checksum = record.checksum()?;
        let mut line = serde_json::to_vec(&record)?;
        line.push(b'\n');
        if line.len() > MAX_RECORD - len {
            return Err(CoreError::Refused("history_stream_record_too_large"));
        }
        let (mut file, offset) = files::locked_writer(root, &name(session), previous.is_none())?;
        let metadata = file.metadata()?;
        let identity = (metadata.dev(), metadata.ino());
        if let Some(g) = previous {
            if identity != self.file || offset != g.offset + g.len as u64 {
                return Err(CoreError::Refused("history_stream_recovery_required"));
            }
        }
        if offset != 0 {
            let mut last = [0];
            file.read_exact_at(&mut last, offset - 1)?;
            if last != [b'\n'] {
                return Err(CoreError::Refused("history_stream_recovery_required"));
            }
        }
        file.write_all(&line)?;
        file.sync_data()?;
        if previous.is_none() {
            self.file = identity;
            self.session = session.into();
        }
        self.group
            .get_or_insert_with(|| Group::new(offset, seq, message_id.into(), created_at.into()))
            .include(&line);
        Ok(())
    }

    /// Once published, this range is immutable. Start another for later text.
    pub fn pointer(&self) -> CoreResult<String> {
        self.group.as_ref().ok_or(INVALID)?.pointer()
    }
}

/// Append one independently durable, single-line message.
pub fn append(
    root: &Path,
    session: &str,
    seq: i64,
    message_id: &str,
    text: &str,
    created_at: &str,
) -> CoreResult<String> {
    let mut range = Range::default();
    range.push(root, session, seq, message_id, text, created_at)?;
    range.pointer()
}

/// Publish the trusted result of append without any file I/O. Both display
/// tables share a sequence even though each has its own unique constraint.
pub fn publish(
    db: &Connection,
    session: &str,
    seq: i64,
    message_id: &str,
    pointer: &str,
    created_at: &str,
) -> CoreResult<()> {
    parse(pointer)?;
    // INSTEAD OF triggers on history views do not increment SQLite changes().
    // A sequence conflict still selects no row on both tables and views.
    let inserted = db
        .query_one(
            "INSERT INTO host_transcript(session_id,seq,kind,text,message_id,created_at)
         SELECT ?1,?2,'agent_message',?3,?4,?5 WHERE ?2 = 1 + max(
            coalesce((SELECT max(seq) FROM host_transcript WHERE session_id=?1),-1),
            coalesce((SELECT max(seq) FROM host_updates WHERE session_id=?1),-1))
         RETURNING seq",
            (session, seq, pointer, message_id, created_at),
            |row| row.get::<_, i64>(0),
        )
        .optional()?;
    if inserted != Some(seq) {
        return Err(CoreError::Refused("history_stream_sequence_conflict"));
    }
    Ok(())
}

pub(super) fn resolve(root: &Path, session: &str, seq: i64, raw: &str) -> CoreResult<String> {
    let Pointer(offset, len, hash) = parse(raw)?;
    cache::get(
        root,
        &name(session),
        offset,
        len,
        &hash,
        (seq, KIND),
        |line| {
            let record = decode_range(line, session)?;
            if record.seq != seq {
                return Err(INVALID);
            }
            Ok(record.body)
        },
    )
}

// Migration verifies every row directly against disk, including the message
// identity and timestamp which are not part of the display cache key.
pub(super) fn verify_index(
    root: &Path,
    session: &str,
    seq: i64,
    raw: &str,
    id: &str,
    at: &str,
) -> CoreResult<()> {
    let file = files::reader(root, &name(session))?;
    verified_end(&file, session, seq, raw, id, at)?;
    Ok(())
}

fn verified_end(
    file: &File,
    session: &str,
    seq: i64,
    raw: &str,
    id: &str,
    at: &str,
) -> CoreResult<u64> {
    let Pointer(offset, len, hash) = parse(raw)?;
    let bytes = files::read_range(file, offset, len)?;
    if digest(&bytes) != hash {
        return Err(INVALID);
    }
    let record = decode_range(&bytes, session)?;
    if record.seq != seq || record.message_id != id || record.created_at != at {
        return Err(INVALID);
    }
    Ok(offset + len as u64)
}

fn indexed_end(db: &Connection, file: &File, session: &str) -> CoreResult<u64> {
    let last = db
        .query_row(
            "SELECT seq,text,message_id,created_at FROM host_transcript
         WHERE session_id=?1 AND kind='agent_message' AND substr(text,1,length(?2))=?2
         ORDER BY seq DESC LIMIT 1",
            (session, PREFIX),
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                ))
            },
        )
        .optional()?;
    let Some((seq, raw, id, at)) = last else {
        return Ok(0);
    };
    verified_end(file, session, seq, &raw, &id, &at)
}

fn tail(store: &Store, root: &Path, session: &str) -> CoreResult<Vec<Group>> {
    let (mut file, size) = match files::locked_writer(root, &name(session), false) {
        Err(CoreError::Refused("jsonl_body_missing")) => return Ok(Vec::new()),
        other => other?,
    };
    let mut offset = store.read(|db| indexed_end(db, &file, session))?;
    let mut pending: Vec<Group> = Vec::new();
    if offset == size {
        return Ok(pending);
    }
    file.seek(SeekFrom::Start(offset))?;
    let mut reader = BufReader::new(&file);
    let mut line = Vec::new();
    while offset < size {
        line.clear();
        reader
            .by_ref()
            .take(MAX_RECORD as u64 + 1)
            .read_until(b'\n', &mut line)?;
        if line.len() > MAX_RECORD || line.is_empty() {
            return Err(INVALID);
        }
        if !line.ends_with(b"\n") {
            // Only an unterminated suffix past the verified index is torn.
            // Never separate it with a newline and turn it into a record.
            file.set_len(offset)?;
            break;
        }
        let record = decode(&line, session)?;
        if record.continuation_offset.is_some() {
            let g = pending.last().ok_or(INVALID)?;
            record.check_continuation(g.len, g.seq, &g.id, &g.at)?;
            if line.len() > MAX_RECORD - g.len {
                return Err(INVALID);
            }
        } else {
            pending.push(Group::new(
                offset,
                record.seq,
                record.message_id,
                record.created_at,
            ));
        }
        pending.last_mut().ok_or(INVALID)?.include(&line);
        offset += line.len() as u64;
    }
    // A previous process may have died before syncing a complete last line.
    file.sync_data()?;
    Ok(pending)
}

/// Called on the writer lane after acquiring the scheduler lease, before
/// releasing any work. The access fence excludes purge across scan + commit.
/// An unlinked session's file can never bring that session back to life.
pub(in crate::store) fn recover(store: &Store) -> CoreResult<()> {
    let _guard = store.access()?;
    let root = store.key().directory();
    if !root.join("history-jsonl").try_exists()? {
        return Ok(());
    }
    let sessions = store.read(|db| {
        let mut stmt = db.prepare("SELECT session_id FROM acp_host_sessions")?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    })?;
    for session in sessions {
        let pending = tail(store, &root, &session)?;
        if !pending.is_empty() {
            store.write(|db| {
                for row in pending {
                    publish(db, &session, row.seq, &row.id, &row.pointer()?, &row.at)?;
                }
                Ok(())
            })?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{
        executor::StoreExecutor,
        journal::{self, tests::Scratch},
        OpenMode, ProjectKey, StoreChannel,
    };
    use std::{fs, path::PathBuf};

    fn setup() -> CoreResult<(Scratch, Store, PathBuf)> {
        let project = Scratch::new();
        let key = ProjectKey::new(project.0.canonicalize()?, StoreChannel::Dev)?;
        let store = Store::open(key.clone(), OpenMode::Initialize)?;
        store.write(|db| {
            db.execute_batch(
                "INSERT INTO acp_host_sessions VALUES ('s','/fixture',NULL,'{}','{}','[]','now',NULL);"
            )?;
            Ok(())
        })?;
        let file = key
            .directory()
            .join("history-jsonl")
            .join(format!("{}.jsonl", name("s")));
        Ok((project, store, file))
    }

    #[test]
    fn migration_verifies_each_index_binding_after_warming_the_cache() -> CoreResult<()> {
        let (_project, store, file) = setup()?;
        let root = store.key().directory();
        let mut range = Range::default();
        for part in ["start", "end"] {
            range.push(&root, "s", 0, "a", part, "t0")?;
        }
        let raw = range.pointer()?;
        let next = append(&root, "s", 1, "b", "later", "t1")?;
        assert_eq!(resolve(&root, "s", 0, &raw)?, "startend");
        verify_index(&root, "s", 0, &raw, "a", "t0")?;
        assert!(verify_index(&root, "s", 1, &raw, "a", "t0").is_err());
        assert!(verify_index(&root, "s", 0, &raw, "b", "t0").is_err());
        assert!(verify_index(&root, "s", 0, &raw, "a", "t1").is_err());
        let damaged = fs::read_to_string(&file)?.replace("start", "other");
        fs::write(&file, damaged)?;
        assert!(verify_index(&root, "s", 0, &raw, "a", "t0").is_err());
        verify_index(&root, "s", 1, &next, "b", "t1")
    }

    #[test]
    fn grouped_tail_recovers_one_exact_pointer_and_reopens() -> CoreResult<()> {
        let (_project, store, file) = setup()?;
        let root = store.key().directory();
        let previous = append(&root, "s", 0, "a", "old", "t0")?;
        store.write(|db| publish(db, "s", 0, "a", &previous, "t0"))?;
        let offset = file.metadata()?.len();
        let mut range = Range::default();
        assert!(range.pointer().is_err());
        let parts = ["строка\n", "\"hello\"", "🌍"];
        for part in parts {
            range.push(&root, "s", 1, "b", part, "t1")?;
        }
        let reference = range.pointer()?;
        let bytes = fs::read(&file)?;
        let data = &bytes[offset as usize..];
        let Pointer(start, len, hash) = parse(&reference)?;
        assert_eq!((start, len, hash), (offset, data.len(), digest(data)));
        let mut position = 0;
        for line in data.split_inclusive(|&byte| byte == b'\n') {
            let record: serde_json::Value = serde_json::from_slice(line)?;
            if position == 0 {
                assert!(record.get("continuation_offset").is_none());
                assert_eq!(
                    record["checksum"],
                    digest(&serde_json::to_vec(&("s", 1, KIND, "b", "t1", parts[0]))?)
                );
            } else {
                assert_eq!(record["continuation_offset"], position);
            }
            position += line.len();
        }
        // A crash during another push loses only the torn continuation.
        fs::OpenOptions::new()
            .append(true)
            .open(&file)?
            .write_all(b"{\"session\":")?;
        for _ in 0..2 {
            recover(&store)?;
            assert_eq!(fs::read(&file)?, bytes);
            store.read(|db| {
                let raw: String = db.query_row(
                    "SELECT text FROM host_transcript WHERE session_id='s' AND seq=1 AND message_id='b' AND created_at='t1'",
                    [],
                    |row| row.get(0),
                )?;
                assert_eq!(raw, reference);
                assert_eq!(journal::resolve(db, "s", 1, "text", raw)?, parts.concat());
                Ok(())
            })?;
        }
        Ok(())
    }

    #[test]
    fn orphaned_repeated_reordered_or_rebound_continuations_fail_closed() -> CoreResult<()> {
        let (_project, store, file) = setup()?;
        let root = store.key().directory();
        let mut range = Range::default();
        for part in ["start", "middle", "end"] {
            range.push(&root, "s", 0, "a", part, "t0")?;
        }
        let data = fs::read_to_string(&file)?;
        let mut lines = data.split_inclusive('\n');
        let first = lines.next().unwrap();
        let second = lines.next().unwrap();
        let third = lines.next().unwrap();
        let mut changed = decode(second.as_bytes(), "s")?;
        changed.message_id = "b".into();
        changed.checksum = changed.checksum()?;
        for invalid in [
            second.to_owned(),
            format!("{first}{second}{second}"),
            format!("{first}{third}{second}"),
            format!("{first}{}\n", serde_json::to_string(&changed)?),
            format!("{first}{}", second.replace("middle", "edited")),
        ] {
            fs::write(&file, &invalid)?;
            assert!(recover(&store).is_err());
            // Even a matching outer digest cannot legitimize invalid members.
            let p = Pointer(0, invalid.len(), digest(invalid.as_bytes()));
            let raw = format!("{PREFIX}{}", serde_json::to_string(&p)?);
            assert!(resolve(&root, "s", 0, &raw).is_err());
        }
        fs::write(&file, &data)?;
        recover(&store)?;
        assert_eq!(resolve(&root, "s", 0, &range.pointer()?)?, "startmiddleend");
        Ok(())
    }

    #[test]
    fn push_refuses_changed_identity_and_intervening_writes() -> CoreResult<()> {
        let (_project, store, file) = setup()?;
        let root = store.key().directory();
        let mut range = Range::default();
        range.push(&root, "s", 0, "a", "start", "t0")?;
        let reference = range.pointer()?;
        for (session, seq, id, at) in [
            ("other", 0, "a", "t0"),
            ("s", 1, "a", "t0"),
            ("s", 0, "b", "t0"),
            ("s", 0, "a", "t1"),
        ] {
            assert!(range.push(&root, session, seq, id, "bad", at).is_err());
        }
        append(&root, "s", 1, "b", "another row", "t1")?;
        let size = file.metadata()?.len();
        assert!(range.push(&root, "s", 0, "a", "bad", "t0").is_err());
        assert_eq!(file.metadata()?.len(), size);
        assert_eq!(range.pointer()?, reference);
        recover(&store)?;
        Ok(())
    }

    #[test]
    fn writer_reopens_flushed_tail_once_and_leaves_v1_rollback_invisible() -> CoreResult<()> {
        let (_project, store, file) = setup()?;
        let key = store.key().clone();
        let root = key.directory();
        let first = append(&root, "s", 0, "a", "published", "t0")?;
        store.write(|db| {
            publish(db, "s", 0, "a", &first, "t0")?;
            db.execute("INSERT INTO host_updates VALUES ('s',1,'{}','t1')", [])?;
            Ok(())
        })?;
        store.read(|db| journal::store_body(db, "s", 2, "text", "abandoned"))?;
        let body = "строка\n\"hello\"";
        let last = append(&root, "s", 2, "b", body, "t2")?;
        let end = file.metadata()?.len();
        fs::OpenOptions::new()
            .append(true)
            .open(&file)?
            .write_all(b"{\"session\":")?;
        assert!(append(&root, "s", 3, "c", "later", "t3").is_err());
        drop(store);
        for _ in 0..2 {
            drop(StoreExecutor::open(key.clone())?);
            assert_eq!(file.metadata()?.len(), end);
            Store::open(key.clone(), OpenMode::RuntimeValidate)?.read(|db| {
                let count: i64 =
                    db.query_row("SELECT count(*) FROM host_transcript", [], |r| r.get(0))?;
                assert_eq!(count, 2);
                let value: String = db.query_row(
                    "SELECT text FROM host_transcript WHERE seq=2 AND kind='agent_message'
                     AND session_id='s' AND message_id='b' AND created_at='t2'",
                    [],
                    |r| r.get(0),
                )?;
                assert_eq!(value, last);
                assert!(journal::is_reference("text", &value));
                assert_eq!(journal::resolve(db, "s", 2, "text", value.clone())?, body);
                assert!(journal::resolve(db, "s", 0, "text", value).is_err());
                Ok(())
            })?;
        }
        Ok(())
    }

    #[test]
    fn complete_corruption_or_replay_and_cross_table_conflict_are_refused() -> CoreResult<()> {
        let (_project, store, file) = setup()?;
        let root = store.key().directory();
        append(&root, "s", 0, "a", "begin", "t0")?;
        let good = fs::read_to_string(&file)?;
        fs::write(&file, good.replace("begin", "other"))?;
        assert!(recover(&store).is_err());
        fs::write(&file, good.repeat(2))?;
        assert_eq!(
            recover(&store).unwrap_err().code(),
            "history_stream_sequence_conflict"
        );
        fs::write(&file, &good)?;
        store.write(|db| {
            db.execute("INSERT INTO host_updates VALUES ('s',0,'{}','t0')", [])?;
            Ok(())
        })?;
        assert_eq!(
            recover(&store).unwrap_err().code(),
            "history_stream_sequence_conflict"
        );
        store.read(|db| {
            let count: i64 =
                db.query_row("SELECT count(*) FROM host_transcript", [], |r| r.get(0))?;
            assert_eq!(count, 0);
            Ok(())
        })?;
        Ok(())
    }
}

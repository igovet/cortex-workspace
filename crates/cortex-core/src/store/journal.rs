//! SQLite orders and publishes history. Only the dedicated agent message
//! stream owns its unindexed tail. A rolled-back savepoint or interrupted
//! import can leave unreferenced v1 lines, which must never be replayed.
use crate::{digest, CoreError, CoreResult};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    fs::File,
    path::{Path, PathBuf},
};

pub(crate) mod backfill;
mod batch;
pub(super) use batch::Batch;
mod cache;
pub(super) use cache::ReadScope;
mod files;
mod prepared;
pub(super) use files::valid_name as valid_stream_name;
pub(super) use files::worker_stream_session_hash;
pub use prepared::resolve_update_in;
#[cfg(test)]
mod load_tests;
pub(crate) mod peer;
pub mod stream;

/// Relation for queries constrained by tool identity. Keep the legacy expression
/// visible to SQLite's partial index. In the file projection the virtual table
/// receives the identity and sequence bounds directly from the query planner.
pub fn tool_updates(db: &Connection) -> rusqlite::Result<&'static str> {
    Ok(if db.table_exists(Some("temp"), "activity_rows")? {
        // A split completion may follow its own announcement in the
        // current bounded batch, before the durable index is advanced.
        "(SELECT session_id, seq, update_json, created_at, tool_call_id
          FROM cortex_host_updates((SELECT root FROM history_roots WHERE name='host_updates'))
          UNION ALL
          SELECT session_id, seq, update_json, created_at, CAST(json_extract(update_json,'$.toolCallId') AS TEXT)
          FROM temp.activity_rows)"
    } else if db.table_exists(Some("main"), "history_roots")? {
        "cortex_host_updates((SELECT root FROM history_roots WHERE name='host_updates'))"
    } else {
        "(SELECT *,json_extract(update_json,'$.toolCallId') AS tool_call_id
          FROM host_updates WHERE json_valid(update_json))"
    })
}

/// One call's newest updates or, when the display window is truncated, its
/// original announcement. Coordinator and worker pages share the same bounds.
pub fn call_updates_sql(db: &Connection, first: bool) -> rusqlite::Result<String> {
    let updates = tool_updates(db)?;
    let window = if first { "LIMIT 1" } else { "DESC LIMIT 100" };
    Ok(format!(
        "SELECT seq,update_json FROM {updates}
         WHERE session_id=? AND seq<=? AND tool_call_id=? ORDER BY seq {window}"
    ))
}

const MAX_RECORD: usize = 16 * 1024 * 1024;
const PREFIX: &str = "\u{1e}cortex-history-v1:";
const FIELD: &str = "_cortexHistoryV1";
const INVALID: CoreError = CoreError::Refused("invalid_history_reference");

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Record<'a> {
    session: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    attempt: Option<&'a str>,
    seq: i64,
    kind: &'a str,
    body: &'a str,
}
#[derive(Serialize, Deserialize)]
struct Pointer(u64, usize, String);

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct WorkerPointer {
    range: Pointer,
    attempt: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    position: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    stream: Option<WorkerStream>,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum WorkerStream {
    Transaction,
}

/// A worker may sync its immutable line before the transcript has assigned
/// a sequence. Its committed pointer binds the exact session, rank and bytes.
fn position_hash(session: &str, seq: i64, range: &Pointer) -> CoreResult<String> {
    Ok(digest(&serde_json::to_vec(&(session, seq, range))?))
}

pub struct PreparedUpdate {
    root: PathBuf,
    session: String,
    attempt: String,
    body_hash: String,
    range: Pointer,
}

pub struct PendingWorkerUpdate {
    handles: (File, File, File),
    root: PathBuf,
    session: String,
    attempt: String,
    body_hash: String,
    bytes: Vec<u8>,
}

impl PendingWorkerUpdate {
    /// Open the exact stream in the same store read that established its binding.
    /// The caller must release the read snapshot before draining the files.
    pub fn open(
        db: &Connection,
        session: &str,
        attempt: &str,
        value: &Value,
    ) -> CoreResult<Option<Self>> {
        if !bound_tool_call(value, attempt) {
            return Err(INVALID);
        }
        let Some(root) = directory(db) else {
            return Ok(None);
        };
        Self::open_in(&root, session, attempt, value)
    }

    /// Open a stream already authorized by the caller's store snapshot.
    pub fn open_in(
        root: &Path,
        session: &str,
        attempt: &str,
        value: &Value,
    ) -> CoreResult<Option<Self>> {
        if !bound_tool_call(value, attempt) {
            return Err(INVALID);
        }
        let body = value.to_string();
        let mut bytes = serde_json::to_vec(&Record {
            session,
            attempt: Some(attempt),
            seq: -1,
            kind: "update",
            body: &body,
        })?;
        bytes.push(b'\n');
        if bytes.len() > MAX_RECORD {
            return Ok(None);
        }
        let handles = files::open_writer(root, &stream_name(session, Some(attempt)))?;
        Ok(Some(Self {
            handles,
            root: root.to_owned(),
            session: session.to_owned(),
            attempt: attempt.to_owned(),
            body_hash: digest(body.as_bytes()),
            bytes,
        }))
    }

    /// Drain off the project writer and outside the read fence.
    pub fn append(self) -> CoreResult<PreparedUpdate> {
        let Self {
            handles,
            root,
            session,
            attempt,
            body_hash,
            bytes,
        } = self;
        let offset = files::append_worker(handles, &bytes)?;
        Ok(PreparedUpdate {
            root,
            session,
            attempt,
            body_hash,
            range: Pointer(offset, bytes.len(), digest(&bytes)),
        })
    }
}

impl PreparedUpdate {
    pub fn publish(
        &self,
        db: &Connection,
        session: &str,
        seq: i64,
        attempt: &str,
        update: &DisplayUpdate<'_>,
    ) -> CoreResult<Option<String>> {
        self.publish_at(directory(db).as_deref(), session, seq, attempt, update)
    }

    fn publish_at(
        &self,
        root: Option<&Path>,
        session: &str,
        seq: i64,
        attempt: &str,
        update: &DisplayUpdate<'_>,
    ) -> CoreResult<Option<String>> {
        if self.session != session
            || self.attempt != attempt
            || self.body_hash != digest(update.raw.as_bytes())
        {
            return Ok(None);
        }
        if root != Some(self.root.as_path()) || seq < 0 {
            return Err(INVALID);
        }
        let mut meta = update_projection(update.value).ok_or(INVALID)?;
        meta[FIELD] = serde_json::json!({"range":self.range,"attempt":attempt,"position":position_hash(session,seq,&self.range)?});
        Ok(Some(meta.to_string()))
    }
}

fn stream_name(session: &str, attempt: Option<&str>) -> String {
    let session = digest(session.as_bytes());
    match attempt {
        Some(attempt) => format!("{session}-{}", digest(attempt.as_bytes())),
        None => session,
    }
}

fn transaction_stream(session: &str, attempt: &str) -> String {
    // Producer names hash UTF-8 attempt IDs. This domain cannot be an ID.
    // Keep the session prefix so purge also finds unpublished appends.
    let key = [b"\xfftransaction\0".as_slice(), attempt.as_bytes()].concat();
    format!("{}-{}", digest(session.as_bytes()), digest(&key))
}

fn bound_tool_call(value: &Value, attempt: &str) -> bool {
    matches!(
        value["sessionUpdate"].as_str(),
        Some("tool_call" | "tool_call_update")
    ) && !attempt.is_empty()
        && value["toolCallId"]
            .as_str()
            .and_then(|id| id.strip_prefix(attempt))
            .and_then(|id| id.strip_prefix(':'))
            .is_some_and(|id| !id.is_empty())
}

pub fn is_reference(kind: &str, raw: &str) -> bool {
    match kind {
        "text" => raw.starts_with(PREFIX) || raw.starts_with(stream::PREFIX),
        "update" => {
            raw.contains(FIELD)
                && serde_json::from_str::<Value>(raw).is_ok_and(|v| v.get(FIELD).is_some())
        }
        _ => false,
    }
}

// Keep only the keys used by SQL lookups. The binding, full arguments,
// rendered messages and tool output are read from the exact selected line.
fn projection(kind: &str, raw: &str) -> Option<Value> {
    if raw.len() > MAX_RECORD {
        return None;
    }
    match kind {
        "text" => Some(Value::Null),
        "update" => update_projection(&serde_json::from_str(raw).ok()?),
        _ => None,
    }
}

fn update_projection(value: &Value) -> Option<Value> {
    let mut meta = serde_json::json!({});
    value.as_object()?;
    for key in [
        "sessionUpdate",
        "toolCallId",
        "title",
        "status",
        "replyTurn",
    ] {
        if let Some(v) = value.get(key) {
            meta[key] = v.clone();
        }
    }
    for (parent, key) in [
        ("rawInput", "tool"),
        ("rawInput", "request_key"),
        ("resultSnapshot", "sourceEventId"),
    ] {
        if let Some(v) = value[parent].get(key) {
            meta[parent][key] = v.clone();
        }
    }
    for (parent, child, key) in [
        ("rawInput", "arguments", "path"),
        ("rawInput", "arguments", "request_key"),
        ("_meta", "cortexToolFailure", "code"),
    ] {
        if let Some(v) = value[parent][child].get(key) {
            meta[parent][child][key] = v.clone();
        }
    }
    Some(meta)
}

/// Pack multiple rows of one session with one durable append, including legacy
/// rows. A row unsuitable for offload remains byte-for-byte inline.
fn pack_batch(root: &Path, session: &str, rows: &[(i64, &str, &str)]) -> CoreResult<Vec<String>> {
    pack_rows(
        root,
        session,
        None,
        false,
        rows.iter()
            .map(|&(seq, kind, body)| (seq, kind, body, projection(kind, body))),
    )
}

fn pack_rows<'a>(
    root: &Path,
    session: &str,
    attempt: Option<&str>,
    transaction_only: bool,
    rows: impl ExactSizeIterator<Item = (i64, &'a str, &'a str, Option<Value>)>,
) -> CoreResult<Vec<String>> {
    let mut buffer = Vec::new();
    let mut pending = Vec::new();
    let mut result = Vec::with_capacity(rows.len());
    for (seq, kind, body, meta) in rows {
        if let Some(meta) = meta {
            let start = buffer.len();
            serde_json::to_writer(
                &mut buffer,
                &Record {
                    session,
                    attempt,
                    seq,
                    kind,
                    body,
                },
            )?;
            buffer.push(b'\n');
            let line = &buffer[start..];
            if line.len() <= MAX_RECORD {
                pending.push((result.len(), meta, start, line.len(), digest(line)));
                result.push(String::new());
                continue;
            }
            buffer.truncate(start);
        }
        result.push(body.to_owned());
    }
    if !buffer.is_empty() {
        let name = if transaction_only {
            transaction_stream(session, attempt.ok_or(INVALID)?)
        } else {
            stream_name(session, attempt)
        };
        let base = batch::append(root, &name, buffer, transaction_only)?;
        for (index, mut meta, start, len, hash) in pending {
            let pointer = Pointer(base.checked_add(start as u64).ok_or(INVALID)?, len, hash);
            result[index] = if meta.is_null() {
                format!("{PREFIX}{}", serde_json::to_string(&pointer)?)
            } else {
                meta[FIELD] = if let Some(attempt) = attempt {
                    serde_json::to_value(WorkerPointer {
                        range: pointer,
                        position: None,
                        stream: transaction_only.then_some(WorkerStream::Transaction),
                        attempt: attempt.to_owned(),
                    })?
                } else {
                    serde_json::to_value(pointer)?
                };
                meta.to_string()
            };
        }
    }
    Ok(result)
}

/// A selected, redacted display update. Derive the index from the same
/// value as the body without parsing the entire tool result on the writer.
/// One update may be bound to both display sessions of a task.
pub struct DisplayUpdate<'a> {
    raw: String,
    value: &'a Value,
}

impl<'a> DisplayUpdate<'a> {
    pub fn new(value: &'a Value) -> Self {
        Self {
            raw: value.to_string(),
            value,
        }
    }

    pub fn store(&self, db: &Connection, session: &str, seq: i64) -> CoreResult<String> {
        self.store_scoped(db, session, seq, None)
    }

    /// Store a tool update bound by the caller to a trusted worker attempt.
    pub fn store_worker(
        &self,
        db: &Connection,
        session: &str,
        seq: i64,
        attempt: &str,
    ) -> CoreResult<String> {
        if !bound_tool_call(self.value, attempt) {
            return Err(INVALID);
        }
        self.store_scoped(db, session, seq, Some(attempt))
    }

    fn store_scoped(
        &self,
        db: &Connection,
        session: &str,
        seq: i64,
        attempt: Option<&str>,
    ) -> CoreResult<String> {
        self.store_at(directory(db).as_deref(), session, seq, attempt)
    }

    fn store_at(
        &self,
        root: Option<&Path>,
        session: &str,
        seq: i64,
        attempt: Option<&str>,
    ) -> CoreResult<String> {
        let Some(root) = root else {
            return Ok(self.raw.clone());
        };
        if self.raw.len() > MAX_RECORD {
            return Ok(self.raw.clone());
        }
        let row = (
            seq,
            "update",
            self.raw.as_str(),
            update_projection(self.value),
        );
        let pack = |transaction_only| {
            pack_rows(
                root,
                session,
                attempt,
                transaction_only,
                std::iter::once(row.clone()),
            )
        };
        let mut rows = match pack(false) {
            Err(CoreError::Refused("history_worker_file_busy")) if attempt.is_some() => pack(true)?,
            result => result?,
        };
        rows.pop().ok_or(INVALID)
    }
}

pub(super) fn directory(db: &Connection) -> Option<PathBuf> {
    super::database_path(db).and_then(|p| p.parent().map(Path::to_owned))
}

/// Used only for already-selected, redacted native display rows. Connections
/// without a store path retain complete values.
pub fn store_body(
    db: &Connection,
    session: &str,
    seq: i64,
    kind: &str,
    raw: &str,
) -> CoreResult<String> {
    let Some(root) = directory(db) else {
        return Ok(raw.to_owned());
    };
    let mut packed = pack_batch(&root, session, &[(seq, kind, raw)])?;
    packed.pop().ok_or(INVALID)
}

/// Read just the selected range. A reference never supplies a filename.
pub fn resolve(
    db: &Connection,
    session: &str,
    seq: i64,
    kind: &str,
    raw: String,
) -> CoreResult<String> {
    resolve_with_root(|| directory(db).ok_or(INVALID), session, seq, kind, raw)
}

pub(crate) fn resolve_in(
    root: &Path,
    session: &str,
    seq: i64,
    kind: &str,
    raw: String,
) -> CoreResult<String> {
    resolve_with_root(|| Ok(root.to_owned()), session, seq, kind, raw)
}

fn resolve_with_root(
    root: impl FnOnce() -> CoreResult<PathBuf>,
    session: &str,
    seq: i64,
    kind: &str,
    raw: String,
) -> CoreResult<String> {
    let mut record_seq = seq;
    let mut transaction_only = false;
    let (pointer, attempt): (Pointer, Option<String>) = match kind {
        "text" if raw.starts_with(stream::PREFIX) => {
            return stream::resolve(&root()?, session, seq, &raw);
        }
        "text" if raw.starts_with(PREFIX) => (serde_json::from_str(&raw[PREFIX.len()..])?, None),
        "update" if raw.contains(FIELD) => {
            let Ok(mut meta) = serde_json::from_str::<Value>(&raw) else {
                return Ok(raw);
            };
            let Some(p) = meta.get_mut(FIELD) else {
                return Ok(raw);
            };
            let p = p.take();
            if p.is_object() {
                let WorkerPointer {
                    range,
                    attempt,
                    position,
                    stream,
                } = serde_json::from_value(p)?;
                transaction_only = stream.is_some();
                if let Some(position) = position {
                    if transaction_only
                        || seq < 0
                        || position != position_hash(session, seq, &range)?
                    {
                        return Err(INVALID);
                    }
                    record_seq = -1;
                }
                if !bound_tool_call(&meta, &attempt) {
                    return Err(INVALID);
                }
                (range, Some(attempt))
            } else {
                (serde_json::from_value(p)?, None)
            }
        }
        _ => return Ok(raw),
    };
    let Pointer(offset, len, hash) = pointer;
    if !(1..=MAX_RECORD).contains(&len)
        || hash.len() != 64
        || offset.checked_add(len as u64).is_none()
    {
        return Err(INVALID);
    }
    let name = if transaction_only {
        transaction_stream(session, attempt.as_deref().ok_or(INVALID)?)
    } else {
        stream_name(session, attempt.as_deref())
    };
    cache::get(
        &root()?,
        &name,
        offset,
        len,
        &hash,
        (record_seq, kind),
        |data| {
            #[derive(Deserialize)]
            #[serde(deny_unknown_fields)]
            struct OwnedRecord {
                session: String,
                attempt: Option<String>,
                seq: i64,
                kind: String,
                body: String,
            }
            let record: OwnedRecord = serde_json::from_slice(data)?;
            if record.session != session
                || record.attempt != attempt
                || record.seq != record_seq
                || record.kind != kind
            {
                return Err(INVALID);
            }
            Ok(record.body)
        },
    )
}

#[cfg(test)]
pub(in crate::store) mod tests {
    use super::*;
    use std::fs;
    pub(in crate::store) struct Scratch(pub(in crate::store) PathBuf);
    impl Scratch {
        pub(in crate::store) fn new() -> Self {
            let path = std::env::temp_dir().join(format!("journal-{}", uuid::Uuid::new_v4()));
            crate::store::locks::private_directory(&path, true).unwrap();
            Self(path)
        }
    }
    impl Drop for Scratch {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).unwrap();
        }
    }

    #[test]
    fn prepared_updates_preserve_projection_and_session_ranges() -> CoreResult<()> {
        let root = Scratch::new();
        let db = Connection::open(root.0.join("cortex.sqlite3"))?;
        let cases = [
            serde_json::json!({"sessionUpdate":"tool_call","title":"Read","toolCallId":"a:1",
                "status":"pending","rawInput":{"tool":"read","request_key":"r",
                "arguments":{"path":"файл","request_key":"nested","note":"not indexed"}}}),
            serde_json::json!({"sessionUpdate":"tool_call_update","toolCallId":"a:1",
                "status":"failed","rawOutput":"line\n\"text\"".repeat(4096),
                "_meta":{"cortexToolFailure":{"code":"tool_rpc_failed","reason":"not indexed"}}}),
        ];
        let batch = Batch::start(directory(&db).unwrap());
        let mut rows = Vec::new();
        for (index, value) in cases.iter().enumerate() {
            let update = DisplayUpdate::new(value);
            let raw = value.to_string();
            for (base, session) in ["a", "b", "c", "d"].into_iter().enumerate() {
                let seq = (base + index) as i64;
                let pointer = update.store(&db, session, seq)?;
                let mut meta: Value = serde_json::from_str(&pointer)?;
                assert!(meta.as_object_mut().unwrap().remove(FIELD).is_some());
                assert_eq!(Some(meta), projection("update", &raw));
                assert_eq!(resolve(&db, session, seq, "update", pointer.clone())?, raw);
                rows.push((session, seq, pointer, raw.clone()));
            }
        }
        batch.flush()?;
        drop(batch);
        for (session, seq, pointer, raw) in rows {
            assert!(resolve(&db, session, seq + 1, "update", pointer.clone()).is_err());
            assert_eq!(resolve(&db, session, seq, "update", pointer)?, raw);
        }
        Ok(())
    }

    #[test]
    fn worker_tool_updates_use_distinct_session_attempt_streams() -> CoreResult<()> {
        let root = Scratch::new();
        let db_path = root.0.join("cortex.sqlite3");
        let db = Connection::open(&db_path)?;
        let first = serde_json::json!({"sessionUpdate":"tool_call","toolCallId":"a:call"});
        let second = serde_json::json!({"sessionUpdate":"tool_call","toolCallId":"b:call"});
        let batch = Batch::start(directory(&db).unwrap());
        let old = DisplayUpdate::new(&first).store(&db, "display", 0)?;
        let a = DisplayUpdate::new(&first).store_worker(&db, "display", 1, "a")?;
        let b = DisplayUpdate::new(&second).store_worker(&db, "display", 2, "b")?;
        let other = DisplayUpdate::new(&first).store_worker(&db, "mirror", 0, "a")?;
        assert!(DisplayUpdate::new(&first)
            .store_worker(&db, "display", 3, "b")
            .is_err());
        assert_eq!(
            resolve(&db, "display", 1, "update", a.clone())?,
            first.to_string()
        );
        batch.flush()?;
        drop(batch);
        drop(db);

        let db = Connection::open(&db_path)?;
        for (session, seq, pointer, attempt, expected) in [
            ("display", 0, &old, None, &first),
            ("display", 1, &a, Some("a"), &first),
            ("display", 2, &b, Some("b"), &second),
            ("mirror", 0, &other, Some("a"), &first),
        ] {
            let file = root
                .0
                .join("history-jsonl")
                .join(format!("{}.jsonl", stream_name(session, attempt)));
            let mut line = fs::read(&file)?;
            assert_eq!(line.pop(), Some(b'\n'));
            let record: Value = serde_json::from_slice(&line)?;
            assert_eq!(record["body"], expected.to_string());
            assert!(is_reference("update", pointer));
            assert_eq!(
                resolve(&db, session, seq, "update", pointer.clone())?,
                expected.to_string()
            );
        }
        assert!(resolve(&db, "mirror", 1, "update", a.clone()).is_err());
        assert!(resolve(&db, "display", 2, "update", a.clone()).is_err());
        let mut tampered: Value = serde_json::from_str(&a)?;
        tampered["toolCallId"] = serde_json::json!("b:call");
        assert!(resolve(&db, "display", 1, "update", tampered.to_string()).is_err());
        tampered[FIELD]["attempt"] = serde_json::json!("b");
        assert!(resolve(&db, "display", 1, "update", tampered.to_string()).is_err());
        Ok(())
    }

    #[test]
    fn prepared_worker_update_publishes_only_at_its_bound_position() -> CoreResult<()> {
        let root = Scratch::new();
        let db_path = root.0.join("cortex.sqlite3");
        let db = Connection::open(&db_path)?;
        let tool = serde_json::json!({"sessionUpdate":"tool_call","toolCallId":"a:call"});
        let staged = PendingWorkerUpdate::open(&db, "display", "a", &tool)?
            .expect("file-backed worker update")
            .append()?;
        let update = DisplayUpdate::new(&tool);
        assert!(staged.publish(&db, "mirror", 7, "a", &update)?.is_none());
        assert!(staged.publish(&db, "display", 7, "b", &update)?.is_none());
        let changed = serde_json::json!({"sessionUpdate":"tool_call","toolCallId":"a:other"});
        assert!(staged
            .publish(&db, "display", 7, "a", &DisplayUpdate::new(&changed))?
            .is_none());
        let pointer = staged.publish(&db, "display", 7, "a", &update)?.unwrap();
        drop(staged);
        drop(db);

        let db = Connection::open(db_path)?;
        assert_eq!(
            resolve(&db, "display", 7, "update", pointer.clone())?,
            tool.to_string()
        );
        assert!(resolve(&db, "display", 8, "update", pointer.clone()).is_err());
        assert!(resolve(&db, "mirror", 7, "update", pointer).is_err());
        Ok(())
    }

    #[test]
    fn mixed_history_reopens_and_rejects_rebinding_and_corruption() {
        let root = Scratch::new();
        let db_path = root.0.join("cortex.sqlite3");
        let text = "строка\n\"hello\"".repeat(1024);
        let update=serde_json::json!({"sessionUpdate":"tool_call_update","toolCallId":"a","rawOutput":text,"status":"completed"}).to_string();
        let rows = pack_batch(
            &root.0,
            "s",
            &[
                (1, "text", &text),
                (2, "update", &update),
                (3, "text", "old"),
            ],
        )
        .unwrap();
        assert!(rows[0].len() < 257 && rows[1].len() < 1024);
        let db = Connection::open(&db_path).unwrap();
        assert_eq!(
            resolve(&db, "s", 3, "text", rows[2].clone()).unwrap(),
            "old"
        );
        assert_eq!(resolve(&db, "s", 1, "text", rows[0].clone()).unwrap(), text);
        drop(db);
        let db = Connection::open(&db_path).unwrap();
        assert_eq!(
            resolve(&db, "s", 2, "update", rows[1].clone()).unwrap(),
            update
        );
        assert!(resolve(&db, "s", 2, "text", rows[0].clone()).is_err());
        assert!(resolve(&db, "other", 1, "text", rows[0].clone()).is_err());
        let file = root
            .0
            .join("history-jsonl")
            .join(format!("{}.jsonl", digest(b"s")));
        fs::write(file, b"bad\n").unwrap();
        assert!(resolve(&db, "s", 1, "text", rows[0].clone()).is_err());
    }
}

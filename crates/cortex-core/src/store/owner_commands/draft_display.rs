use super::{locks, Command, CoreResult, INVALID, MAX};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    fs::File,
    io::{BufRead, BufReader, Read, Seek, Write},
    path::{Path, PathBuf},
};

const MAGIC: &[u8] = b"!owner-draft-v1\n";
const HEADER_LIMIT: u64 = 512 * 1024;
pub(crate) const CARD_BYTES: usize = 58_000;
pub(crate) const PREVIEW_BYTES: usize = 160;

#[derive(Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct DraftDisplay {
    pub id: String,
    pub created_at: String,
    pub description: String,
    pub description_truncated: bool,
    pub payload: Value,
    pub(super) checkout: PathBuf,
    pub(super) project: String,
    pub(super) actor: String,
    pub(crate) request_id: String,
    pub(super) order: u64,
    #[serde(skip)]
    pub(super) source: PathBuf,
}

impl DraftDisplay {
    pub(super) fn from_command(command: &Command) -> CoreResult<Self> {
        let request = &command.request;
        let receipt = &command.receipt;
        let request_id = request["requestId"].as_str().ok_or(INVALID)?;
        let payload = &request["payload"];
        let description = payload["description"].as_str().ok_or(INVALID)?;
        if command.owner.is_some()
            || request["operation"] != "tasks.create"
            || request["projectId"] != command.project
            || request["target"] != command.project
            || request["actorId"] != command.actor
            || receipt["outcome"] != "recorded"
            || receipt["target"] != command.task
            || receipt["entityVersion"] != "1"
            || receipt["requestId"] != request_id
        {
            return Err(INVALID);
        }
        let description_truncated = description.len() > CARD_BYTES;
        let description = if description_truncated {
            let mut end = PREVIEW_BYTES;
            while !description.is_char_boundary(end) {
                end -= 1;
            }
            &description[..end]
        } else {
            description
        };
        Ok(Self {
            id: command.task.clone(),
            created_at: command.created_at()?.to_owned(),
            description: description.to_owned(),
            description_truncated,
            payload: json!({
                "draftTitle": payload["draftTitle"],
                "settings": payload["settings"],
                "checkout": payload["checkout"],
            }),
            checkout: command.checkout.clone(),
            project: command.project.clone(),
            actor: command.actor.clone(),
            request_id: request_id.to_owned(),
            order: command.order,
            source: PathBuf::new(),
        })
    }

    #[cfg(test)]
    pub(crate) fn for_test(id: String, description: String) -> Self {
        Self {
            id,
            description,
            created_at: "2026-12-15T10:00:00Z".into(),
            description_truncated: false,
            payload: Value::Null,
            checkout: PathBuf::new(),
            project: "project".into(),
            actor: "actor".into(),
            request_id: String::new(),
            order: 0,
            source: PathBuf::new(),
        }
    }

    /// Read the complete description while the caller still holds the owner
    /// command pin used to obtain this display record.
    pub fn full_description(&self) -> CoreResult<String> {
        if !self.description_truncated {
            return Ok(self.description.clone());
        }
        let command = super::load(&self.source)?;
        let mut actual = Self::from_command(&command)?;
        actual.source = self.source.clone();
        if &actual != self {
            return Err(INVALID);
        }
        Ok(command.request["payload"]["description"]
            .as_str()
            .ok_or(INVALID)?
            .to_owned())
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Header {
    draft: DraftDisplay,
    body_bytes: u64,
    body_digest: String,
}

pub(super) fn write(
    file: &mut File,
    command: &Command,
    body_bytes: u64,
    body_digest: &str,
) -> CoreResult<()> {
    let header = serde_json::to_vec(&Header {
        draft: DraftDisplay::from_command(command)?,
        body_bytes,
        body_digest: body_digest.to_owned(),
    })?;
    if header.len() as u64 > HEADER_LIMIT {
        return Err(INVALID);
    }
    file.write_all(MAGIC)?;
    writeln!(file, "{}", crate::digest(&header))?;
    file.write_all(&header)?;
    file.write_all(b"\n")?;
    Ok(())
}

/// The synchronized, atomically installed header is a bounded display
/// record. The original command follows with its own checksum, which is
/// verified on replay. Legacy records start directly at the body checksum.
pub(super) fn read(
    reader: &mut BufReader<File>,
    source: &Path,
) -> CoreResult<Option<DraftDisplay>> {
    let mut magic = [0; MAGIC.len()];
    reader.read_exact(&mut magic)?;
    if magic.as_slice() != MAGIC {
        reader.seek(std::io::SeekFrom::Start(0))?;
        return Ok(None);
    }
    let mut digest = [0; 65];
    reader.read_exact(&mut digest)?;
    let mut encoded = Vec::new();
    if (&mut *reader)
        .take(HEADER_LIMIT + 1)
        .read_until(b'\n', &mut encoded)?
        == 0
        || encoded.pop() != Some(b'\n')
        || digest[64] != b'\n'
        || digest[..64] != *crate::digest(&encoded).as_bytes()
    {
        return Err(INVALID);
    }
    let Header {
        draft,
        body_bytes,
        body_digest,
    } = serde_json::from_slice(&encoded)?;
    let offset = reader.stream_position()?;
    let mut body_checksum = [0; 65];
    reader.read_exact(&mut body_checksum)?;
    reader.seek(std::io::SeekFrom::Start(offset))?;
    if body_bytes > MAX
        || body_digest.len() != 64
        || body_checksum[..64] != *body_digest.as_bytes()
        || body_checksum[64] != b'\n'
        || reader.get_ref().metadata()?.len() != offset + 65 + body_bytes
        || super::request_path(
            source.parent().ok_or(INVALID)?,
            &draft.project,
            &draft.actor,
            &draft.request_id,
            None,
        )? != source
    {
        return Err(INVALID);
    }
    Ok(Some(draft))
}

pub(super) fn open(source: &Path) -> CoreResult<DraftDisplay> {
    let mut reader = BufReader::new(locks::open_private(source, false, true)?);
    let mut draft = match read(&mut reader, source)? {
        Some(draft) => draft,
        None => DraftDisplay::from_command(&super::load(source)?)?,
    };
    draft.source = source.to_owned();
    Ok(draft)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::journal::tests::Scratch;
    use std::{fs, io::SeekFrom};

    #[test]
    fn draft_display_is_bounded_and_full_description_checks_body() -> CoreResult<()> {
        let scratch = Scratch::new();
        let description = "📄".repeat(CARD_BYTES / 4 + 1);
        let command = Command {
            checkout: scratch.0.clone(),
            project: "project".into(),
            actor: "actor".into(),
            request: json!({
                "projectId": "project", "actorId": "actor", "target": "project",
                "requestId": "request", "operation": "tasks.create",
                "payload": {
                    "description": description,
                    "draftTitle": "Draft title",
                    "attachments": [{"body": "a".repeat(1024 * 1024)}]
                },
            }),
            receipt: json!({
                "requestId":"request", "outcome":"recorded", "target":"task",
                "entityVersion":"1", "recordedAt":"2026-12-15T10:00:00Z",
            }),
            order: 1,
            task: "task".into(),
            owner: None,
        };
        let source = command.path(&scratch.0)?;
        let body = serde_json::to_vec(&command)?;
        let digest = crate::digest(&body);
        let mut file = locks::open_private(&source, true, false)?;
        write(&mut file, &command, body.len() as u64, &digest)?;
        let body_offset = file.stream_position()?;
        writeln!(file, "{digest}")?;
        file.write_all(&body)?;
        drop(file);

        let display = open(&source)?;
        assert!(body_offset < 4096);
        assert!(display.description_truncated);
        assert_eq!(display.description, "📄".repeat(PREVIEW_BYTES / 4));
        assert_eq!(display.payload["draftTitle"], "Draft title");
        assert!(display.payload.get("attachments").is_none());
        assert_eq!(display.full_description()?, description);

        let mut file = locks::open_private(&source, false, false)?;
        file.seek(SeekFrom::Start(MAGIC.len() as u64 + 65))?;
        file.write_all(b" ")?;
        drop(file);
        assert!(open(&source).is_err());
        assert!(super::super::load(&source).is_err());

        let mut legacy = format!("{digest}\n").into_bytes();
        legacy.extend_from_slice(&body);
        fs::write(&source, legacy)?;
        assert_eq!(open(&source)?, display);
        assert_eq!(open(&source)?.full_description()?, description);

        // A retained receipt still suppresses the header if its task row
        // is gone while the command file is waiting to be retired.
        let db = rusqlite::Connection::open(scratch.0.join("cortex.sqlite3"))?;
        db.execute_batch(
            "CREATE TABLE workspace_tasks (task_id TEXT, project_id TEXT);
             CREATE TABLE workspace_requests (project_id TEXT, actor_id TEXT,
               request_id TEXT, operation TEXT, receipt_json TEXT);",
        )?;
        let dir = scratch.0.join(super::super::DIR);
        locks::private_directory(&dir, true)?;
        fs::rename(&source, command.path(&dir)?)?;
        let pending = || super::super::pending_drafts(&db, "project", "actor", &scratch.0);
        assert_eq!(pending()?.len(), 1);
        db.execute(
            "INSERT INTO workspace_requests VALUES ('project','actor','request','tasks.create',?)",
            [serde_json::to_string(&command.receipt)?],
        )?;
        assert!(pending()?.is_empty());
        Ok(())
    }
}

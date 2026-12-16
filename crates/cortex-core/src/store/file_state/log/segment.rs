//! Task files contain raw JSONL deltas. Only the references in the published
//! transaction prefix commit bytes. Replay reconstructs the committed end of
//! each file, so a failed append needs neither a second head nor a repair scan.

use super::*;

const START: &[u8] = br#"{"task_segment":"#;

// Old readers deserialize every delta as a strict Batch and reject this shape.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Reference {
    task_segment: String,
    offset: u64,
    length: u64,
    sha256: String,
}

fn valid_key(key: &str) -> bool {
    key.len() == 64 && key.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn filename(key: &str) -> String {
    format!("task-{key}.jsonl")
}

pub(super) fn clear(directory: &File) -> CoreResult<()> {
    for entry in fs::read_dir(descriptor_path(directory))? {
        let name = entry?.file_name();
        let Some(name) = name.to_str() else { continue };
        if name
            .strip_prefix("task-")
            .and_then(|s| s.strip_suffix(".jsonl"))
            .or_else(|| {
                name.strip_prefix("activity-")
                    .and_then(|s| s.strip_suffix(".lock"))
            })
            .is_some_and(valid_key)
        {
            unlink_file(directory, name)?;
        }
    }
    Ok(())
}

impl Reference {
    pub(super) fn key(&self) -> &str {
        &self.task_segment
    }

    fn end(&self) -> CoreResult<u64> {
        self.offset
            .checked_add(self.length)
            .and_then(|n| n.checked_add(1))
            .ok_or(CoreError::Refused(CORRUPT))
    }

    pub(super) fn advance(self, cursor: &mut Cursor) {
        // Both prepare and resolve checked the complete extent.
        cursor
            .ends
            .insert(self.task_segment, self.offset + self.length + 1);
    }
}

// A single maintenance transaction may touch thousands of tasks. Flush
// handles in bounded groups, keeping unpublished offsets local until commit.
#[derive(Default)]
pub(super) struct Pending {
    files: std::collections::HashMap<String, (File, u64)>,
    flushed: std::collections::HashMap<String, u64>,
    first_append: bool,
}

impl Pending {
    // Segment payloads are independent files. Keep fsync parallelism bounded so
    // a large maintenance batch cannot create an unbounded thread fan-out.
    const SYNC_WORKERS: usize = 8;
    /// Only typed writers have shared project access. Lock the actual
    /// payload descriptor before inspecting or removing an uncommitted tail.
    pub(super) fn stage_task(
        &mut self,
        directory: &File,
        key: String,
        offset: u64,
        task: &str,
        delta: &[u8],
    ) -> CoreResult<Reference> {
        let name = filename(&key);
        let mut file = match open_file(directory, &name, true) {
            Ok(file) => file,
            Err(error) if missing(&error) && offset == 0 => new_file(directory, &name)?,
            Err(error) if missing(&error) => return refuse(CORRUPT),
            Err(error) => return Err(error),
        };
        let started = std::time::Instant::now();
        loop {
            match file.try_lock() {
                Ok(()) => break,
                Err(fs::TryLockError::WouldBlock)
                    if started.elapsed() < std::time::Duration::from_secs(30) =>
                {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                Err(fs::TryLockError::WouldBlock) => return refuse("history_stream_busy"),
                Err(fs::TryLockError::Error(error)) => return Err(error.into()),
            }
        }
        seek_committed(&mut file, offset)?;
        self.first_append = offset == 0;
        self.files.insert(key, (file, offset));
        self.prepare(directory, &Cursor::default(), task, delta)
    }

    pub(super) fn prepare(
        &mut self,
        directory: &File,
        cursor: &Cursor,
        task: &str,
        delta: &[u8],
    ) -> CoreResult<Reference> {
        use std::collections::hash_map::Entry;
        let key = hex_digest(&Sha256::digest(task.as_bytes()).into());
        if self.files.len() >= 64 && !self.files.contains_key(&key) {
            for (key, (file, end)) in self.files.drain() {
                file.sync_data()?;
                self.flushed.insert(key, end);
            }
        }
        let (file, offset) = match self.files.entry(key.clone()) {
            Entry::Occupied(entry) => entry.into_mut(),
            Entry::Vacant(entry) => {
                let name = filename(&key);
                let offset = self
                    .flushed
                    .get(&key)
                    .or_else(|| cursor.ends.get(&key))
                    .copied()
                    .unwrap_or_default();
                let mut file = match open_file(directory, &name, true) {
                    Ok(file) => file,
                    Err(e) if missing(&e) && offset == 0 => new_file(directory, &name)?,
                    Err(e) if missing(&e) => return refuse(CORRUPT),
                    Err(e) => return Err(e),
                };
                seek_committed(&mut file, offset)?;
                self.first_append |= offset == 0;
                entry.insert((file, offset))
            }
        };
        let reference = Reference {
            task_segment: key,
            offset: *offset,
            length: delta.len() as u64,
            sha256: hex_digest(&Sha256::digest(delta).into()),
        };
        *offset = reference.end()?;
        file.write_all(delta)?;
        file.write_all(b"\n")?;
        Ok(reference)
    }

    pub(super) fn sync(&self, directory: &File) -> CoreResult<()> {
        let files = self
            .files
            .values()
            .map(|(file, _)| file)
            .collect::<Vec<_>>();
        if files.len() <= 1 {
            if let Some(file) = files.first() {
                file.sync_data()?;
            }
        } else {
            let workers = files.len().min(Self::SYNC_WORKERS);
            std::thread::scope(|scope| -> CoreResult<()> {
                let mut handles = Vec::with_capacity(workers);
                for chunk in files.chunks(files.len().div_ceil(workers)) {
                    handles.push(std::thread::Builder::new().spawn_scoped(scope, move || {
                        chunk.iter().try_for_each(|file| file.sync_data())
                    })?);
                }
                for handle in handles {
                    handle
                        .join()
                        .map_err(|_| crate::CoreError::Refused("storage_unavailable"))??;
                }
                Ok(())
            })?;
        }
        // A directory entry can also be left by an interrupted first append.
        if self.first_append {
            directory.sync_all()?;
        }
        Ok(())
    }

    pub(super) fn advance(self, cursor: &mut Cursor) {
        cursor.ends.extend(self.flushed);
        cursor
            .ends
            .extend(self.files.into_iter().map(|(key, (_, end))| (key, end)));
    }
}

pub(super) fn resolve(
    directory: &File,
    cursor: &Cursor,
    next: &Cursor,
    payload: &mut Vec<u8>,
) -> CoreResult<Option<Reference>> {
    if !payload.starts_with(START) {
        return Ok(None);
    }
    if payload.len() > 256 {
        return refuse(CORRUPT);
    }
    let reference: Reference =
        serde_json::from_slice(payload).map_err(|_| CoreError::Refused(CORRUPT))?;
    let key = &reference.task_segment;
    if !valid_key(key)
        || reference.offset
            != next
                .ends
                .get(key)
                .or_else(|| cursor.ends.get(key))
                .copied()
                .unwrap_or_default()
        || !(1..=MAX_DELTA as u64).contains(&reference.length)
    {
        return refuse(CORRUPT);
    }
    let mut file = open_file(directory, &filename(key), false).map_err(|e| {
        if missing(&e) {
            CoreError::Refused(CORRUPT)
        } else {
            e
        }
    })?;
    if file.metadata()?.len() < reference.end()? {
        return refuse(CORRUPT);
    }
    file.seek(SeekFrom::Start(reference.offset))?;
    payload.clear();
    payload.reserve_exact(reference.length as usize + 1);
    if file.take(reference.length + 1).read_to_end(payload)? as u64 != reference.length + 1
        || payload.pop() != Some(b'\n')
        || payload.contains(&b'\n')
        || hex_digest(&Sha256::digest(&payload[..]).into()) != reference.sha256
    {
        return refuse(CORRUPT);
    }
    Ok(Some(reference))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::file_state::log::tests::{replay, Scratch, DELTA, ID, SNAPSHOT};
    use std::os::unix::fs::{symlink, FileExt};

    fn path(scratch: &Scratch, task: &str) -> PathBuf {
        scratch.generation().join(filename(&hex_digest(
            &Sha256::digest(task.as_bytes()).into(),
        )))
    }

    #[test]
    fn many_task_publication_reopens_flushed_segments_at_pending_offsets() {
        let scratch = Scratch::new();
        let root = &scratch.0;
        let mut writer = create(root, ID, SNAPSHOT).unwrap();
        let mut reader = writer.clone();
        let tasks = (0..70)
            .chain([0])
            .map(|id| id.to_string())
            .collect::<Vec<_>>();
        publish_routed(
            root,
            ID,
            &mut writer,
            tasks.iter().map(|task| (Some(task.as_str()), DELTA)),
            || Ok(()),
        )
        .unwrap();
        assert_eq!(replay(root, &mut reader).unwrap(), vec![DELTA; tasks.len()]);
        assert_eq!(writer, reader);
    }

    #[test]
    fn interleaved_tasks_replay_in_order_and_retire_with_generation() {
        let scratch = Scratch::new();
        let root = &scratch.0;
        let mut writer = create(root, ID, SNAPSHOT).unwrap();
        let mut reader = writer.clone();
        let task = "../../a";
        append_routed(root, ID, &mut writer, Some(task), DELTA).unwrap();
        append(root, ID, &mut writer, b"true").unwrap();
        assert_eq!(replay(root, &mut reader).unwrap(), [DELTA, b"true"]);
        append_routed(root, ID, &mut writer, Some("b"), b"1").unwrap();
        append_routed(root, ID, &mut writer, Some(task), b"2").unwrap();
        assert_eq!(replay(root, &mut reader).unwrap(), [b"1".as_slice(), b"2"]);
        assert_eq!(writer, reader);
        assert_eq!(
            fs::read(path(&scratch, task)).unwrap(),
            [DELTA, b"\n2\n"].concat()
        );
        assert_eq!(fs::read(path(&scratch, "b")).unwrap(), b"1\n");
        let log = fs::read(scratch.generation().join(LOG)).unwrap();
        assert!(!log.windows(DELTA.len()).any(|window| window == DELTA));
        assert_eq!(
            replay(root, &mut Cursor::default()).unwrap(),
            [SNAPSHOT, DELTA, b"true", b"1", b"2"]
        );
        remove(root, ID).unwrap();
        assert!(!scratch.generation().exists());
    }

    #[test]
    fn unpublished_task_tail_is_replaced_after_cold_replay() {
        let scratch = Scratch::new();
        let root = &scratch.0;
        let mut writer = create(root, ID, SNAPSHOT).unwrap();
        append_routed(root, ID, &mut writer, Some("a"), b"1").unwrap();
        let directory = open_generation(root, ID).unwrap();
        Pending::default()
            .prepare(&directory, &writer, "a", DELTA)
            .unwrap();
        let mut fresh = Cursor::default();
        assert_eq!(replay(root, &mut fresh).unwrap(), [SNAPSHOT, b"1"]);
        append_routed(root, ID, &mut fresh, Some("a"), b"2").unwrap();
        assert_eq!(fs::read(path(&scratch, "a")).unwrap(), b"1\n2\n");
    }

    #[test]
    fn corrupted_truncated_missing_and_linked_segments_fail_before_apply() {
        let scratch = Scratch::new();
        let root = &scratch.0;
        let mut writer = create(root, ID, SNAPSHOT).unwrap();
        let mut reader = writer.clone();
        append_routed(root, ID, &mut writer, Some("a"), DELTA).unwrap();
        let path = path(&scratch, "a");
        let file = OpenOptions::new().write(true).open(&path).unwrap();
        file.write_all_at(b"!", 0).unwrap();
        assert_eq!(replay(root, &mut reader).unwrap_err().code(), CORRUPT);
        file.set_len(1).unwrap();
        assert_eq!(replay(root, &mut reader).unwrap_err().code(), CORRUPT);
        assert_eq!(
            append_routed(root, ID, &mut writer, Some("a"), DELTA)
                .unwrap_err()
                .code(),
            CORRUPT
        );
        fs::remove_file(&path).unwrap();
        assert_eq!(replay(root, &mut reader).unwrap_err().code(), CORRUPT);
        symlink(scratch.generation().join(LOG), &path).unwrap();
        assert_eq!(replay(root, &mut reader).unwrap_err().code(), UNSAFE);
        assert_eq!(reader.head.sequence, 1);
    }
}

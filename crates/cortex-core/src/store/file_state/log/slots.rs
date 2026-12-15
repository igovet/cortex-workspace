//! Single-record extensions of the generation log. A name is never reserved:
//! the first visible file at a sequence is already complete and immutable.
//! Exclusive ordinary writes copy these exact bytes into the main log, so
//! cursors remain valid across the change in physical representation.
use super::*;

const LIMIT: u64 = MAX_PREFIX + 256 + 2;

fn name(seq: u64) -> String {
    format!("slot-{seq:020}")
}

pub(super) fn sequence(entry: &str) -> Option<u64> {
    let digits = entry.strip_prefix("slot-")?;
    if digits.len() != 20 || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok().filter(|n| *n > 0)
}

fn scratch(entry: &str) -> bool {
    entry
        .strip_prefix("slot-")
        .and_then(|s| s.strip_suffix(".next"))
        .is_some_and(|s| s.len() == 64 && s.bytes().all(|b| matches!(b,b'0'..=b'9'|b'a'..=b'f')))
}

fn scan(dir: &File, mut visit: impl FnMut(&str, Option<u64>) -> CoreResult<()>) -> CoreResult<()> {
    for entry in fs::read_dir(descriptor_path(dir))? {
        let os = entry?.file_name();
        if !os.as_encoded_bytes().starts_with(b"slot-") {
            continue;
        }
        let entry = os.to_str().ok_or(CoreError::Refused(CORRUPT))?;
        let seq = sequence(entry);
        if seq.is_none() && !scratch(entry) {
            return refuse(CORRUPT);
        }
        visit(entry, seq)?;
    }
    Ok(())
}

pub(super) fn cleanup(dir: &File, through: u64) -> CoreResult<()> {
    scan(dir, |entry, seq| {
        if seq.is_none_or(|s| s <= through) {
            unlink_file(dir, entry)?;
        }
        Ok(())
    })
}

/// Initialize holds exclusive project access. Older readers deny unknown
/// fields, so no slot can be published while they would ignore its existence.
pub(in crate::store::file_state) fn enable_slots(root: &Path, id: &str) -> CoreResult<()> {
    let dir = open_generation(root, id)?;
    let (head, enabled) = read_head(&dir)?;
    if !enabled {
        scan(&dir, |_, seq| {
            if seq.is_some() {
                refuse(CORRUPT)
            } else {
                Ok(())
            }
        })?;
        let file = open_file(&dir, LOG, true)?;
        publish_head(&dir, &file, &head, true)?;
    }
    // A previous process may have failed between the head swap and fsync.
    dir.sync_all()?;
    cleanup(&dir, head.sequence)?;
    dir.sync_all()?;
    Ok(())
}

fn exists(dir: &File, n: u64) -> CoreResult<bool> {
    match file_entry(&descriptor_path(dir).join(name(n)), true) {
        Ok(_) => Ok(true),
        Err(e) if missing(&e) => Ok(false),
        Err(e) => Err(e),
    }
}

fn successor(n: u64) -> CoreResult<u64> {
    n.checked_add(1).ok_or(CoreError::Refused(CORRUPT))
}

// Cold readers scan names to detect a missing committed predecessor. A warm
// reader already knows a prefix. Exponential probes pin a finite boundary
// even when a producer keeps appending during replay.
pub(super) fn snapshot(dir: &File, cursor: &Head) -> CoreResult<(Head, u64)> {
    snapshot_from(dir, cursor, read_head(dir)?)
}

fn snapshot_from(dir: &File, cursor: &Head, mut observed: (Head, bool)) -> CoreResult<(Head, u64)> {
    loop {
        let (base, enabled) = observed;
        let mut tip = base.sequence;
        if cursor.sequence == 0 {
            scan(dir, |_, seq| {
                if let Some(n) = seq {
                    if !enabled {
                        return refuse(CORRUPT);
                    }
                    tip = tip.max(n);
                }
                Ok(())
            })?;
        } else if enabled {
            tip = tip.max(cursor.sequence);
            if tip > base.sequence && !exists(dir, tip)? {
                observed = read_head(dir)?;
                if observed.0 != base {
                    continue;
                }
                return refuse(CORRUPT);
            }
            let mut step = 1u64;
            while exists(
                dir,
                tip.checked_add(step).ok_or(CoreError::Refused(CORRUPT))?,
            )? {
                tip += step;
                step = step.checked_mul(2).ok_or(CoreError::Refused(CORRUPT))?;
            }
            while step > 1 {
                step /= 2;
                if exists(dir, tip + step)? {
                    tip += step;
                }
            }
        }
        // Compaction can remove slots or expose slots from a later epoch
        // during the scan. Restart before exposing any payload to the caller.
        // An empty tail can mean a fold retired every visible slot.
        observed = read_head(dir)?;
        if observed.0 == base {
            return Ok((base, tip));
        }
    }
}

fn decode(bytes: &[u8], id: &str, previous: &Head, payload: &mut Vec<u8>) -> CoreResult<Head> {
    let mut reader = bytes;
    let next = read_record(&mut reader, id, previous, None, payload, &mut |_| {
        refuse(CORRUPT)
    })?;
    if !reader.is_empty() || !payload.starts_with(br#"{"task_segment":"#) {
        return refuse(CORRUPT);
    }
    Ok(next)
}

fn bytes(dir: &File, n: u64) -> CoreResult<Vec<u8>> {
    let mut data = Vec::new();
    open_file(dir, &name(n), false)?
        .take(LIMIT + 1)
        .read_to_end(&mut data)?;
    if data.is_empty() || data.len() as u64 > LIMIT {
        return refuse(CORRUPT);
    }
    Ok(data)
}

pub(super) fn read(
    dir: &File,
    id: &str,
    previous: &Head,
    payload: &mut Vec<u8>,
) -> CoreResult<Head> {
    let n = successor(previous.sequence)?;
    match bytes(dir, n) {
        Ok(data) => decode(&data, id, previous, payload),
        Err(e) if missing(&e) => {
            // A reader can survive retirement of its pinned slot because
            // the promoted record has exactly the same logical offset.
            let (base, _) = read_head(dir)?;
            if base.sequence < n {
                return refuse(CORRUPT);
            }
            let mut file = open_file(dir, LOG, false)?;
            file.seek(SeekFrom::Start(previous.offset))?;
            let mut reader = BufReader::new(file.take(LIMIT));
            read_record(&mut reader, id, previous, Some(&base), payload, &mut |_| {
                refuse(CORRUPT)
            })
        }
        Err(e) => Err(e),
    }
}

impl Activity {
    // Shared project access prevents fold. The task lock protects the
    // scratch name and the segment offset across competing publications.
    pub(in crate::store::file_state) fn publish_independent(
        &self,
        id: &str,
        previous: &Head,
    ) -> CoreResult<()> {
        let dir = &self.directory;
        let (base, enabled) = read_head(dir)?;
        if !enabled {
            return refuse("slot_upgrade_required");
        }
        if previous.sequence < base.sequence
            || (previous.sequence == base.sequence && previous != &base)
        {
            return refuse("file_state_log_head_changed");
        }
        let tmp = format!("slot-{}.next", self.reference.key());
        let data = serde_json::to_vec(&self.reference)?;
        let mut last = previous.clone();
        let mut other = Vec::new();
        loop {
            unlink_file(dir, &tmp)?;
            let mut file = new_file(dir, &tmp)?;
            let next = write_record(&mut file, id, &last, &data)?;
            file.sync_all()?;
            drop(file);
            match rename_new(dir, &tmp, &name(next.sequence)) {
                Ok(()) => return dir.sync_all().map_err(Into::into),
                Err(CoreError::Io(e)) if e.kind() == io::ErrorKind::AlreadyExists => {
                    // Catch up to one finite snapshot. Do not write and
                    // fsync a losing candidate for each skipped sequence.
                    let (_, tip) = snapshot(dir, &last)?;
                    if tip < next.sequence {
                        return refuse(CORRUPT);
                    }
                    while last.sequence < tip {
                        last = read(dir, id, &last, &mut other)?;
                    }
                }
                Err(e) => return Err(e),
            }
        }
    }
}

// Exclusive project access. Never discard an unpublished log tail until
// the caller's cursor agrees with the current publication boundary.
pub(super) fn fold(
    dir: &File,
    file: &mut File,
    id: &str,
    base: &Head,
    enabled: bool,
    expected: &Head,
) -> CoreResult<Head> {
    if expected.sequence < base.sequence
        || (!enabled && expected != base)
        || (expected.sequence == base.sequence && expected != base)
        || exists(dir, successor(expected.sequence)?)?
    {
        return refuse("file_state_log_head_changed");
    }
    seek_committed(file, base.offset)?;
    let mut head = base.clone();
    let mut payload = Vec::new();
    while head.sequence < expected.sequence {
        let data = bytes(dir, successor(head.sequence)?)?;
        head = decode(&data, id, &head, &mut payload)?;
        file.write_all(&data)?;
    }
    if head != *expected {
        return refuse(CORRUPT);
    }
    Ok(head)
}

pub(super) fn retire(dir: &File, base: u64, through: u64) -> CoreResult<()> {
    if through > base {
        for seq in base + 1..=through {
            unlink_file(dir, &name(seq))?;
        }
        dir.sync_all()?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::file_state::log::tests::{replay, Scratch, DELTA, ID, SNAPSHOT};

    const A: &[u8] = br#"{"task_activity":"a"}"#;
    const B: &[u8] = br#"{"task_activity":"b"}"#;

    #[test]
    fn snapshot_rechecks_an_empty_tail_after_fold() -> CoreResult<()> {
        let scratch = Scratch::new();
        let root = &scratch.0;
        let mut writer = create(root, ID, SNAPSHOT)?;
        let dir = open_generation(root, ID)?;
        Activity::stage(root, ID, "a", 0, A)?.publish_independent(ID, &writer.head)?;
        let observed = read_head(&dir)?;
        assert_eq!(replay(root, &mut writer)?, [A]);
        append(root, ID, &mut writer, DELTA)?;
        for cursor in [Head::default(), observed.0.clone()] {
            let (base, tip) = snapshot_from(&dir, &cursor, observed.clone())?;
            assert_eq!(base, writer.head);
            assert_eq!(tip, writer.head.sequence);
        }
        Ok(())
    }

    #[test]
    fn independent_slots_survive_collision_fold_and_pinned_reader() -> CoreResult<()> {
        let scratch = Scratch::new();
        let root = &scratch.0;
        let mut writer = create(root, ID, SNAPSHOT)?;
        let mut reader = writer.clone();
        let dir = open_generation(root, ID)?;
        let locked = open_file(&dir, LOG, true)?;
        locked.try_lock().unwrap();
        let original = fs::read(scratch.generation().join(HEAD))?;
        let a = Activity::stage(root, ID, "a", 0, A)?;
        let b = Activity::stage(root, ID, "b", 0, B)?;
        b.publish_independent(ID, &writer.head)?;
        a.publish_independent(ID, &writer.head)?;
        drop((a, b, locked));
        assert_eq!(fs::read(scratch.generation().join(HEAD))?, original);
        let tail = [bytes(&dir, 2)?, bytes(&dir, 3)?].concat();
        let pinned = changes(root, ID, &reader)?.unwrap();
        assert_eq!(replay(root, &mut writer)?, [B, A]);
        let before = writer.clone();
        append_routed(root, ID, &mut writer, Some("a"), DELTA)?;
        let log = fs::read(scratch.generation().join(LOG))?;
        assert_eq!(
            &log[reader.head.offset as usize..before.head.offset as usize],
            tail
        );
        assert!(!exists(&dir, 2)? && !exists(&dir, 3)?);
        let mut observed = vec![];
        let next = pinned.read(|payload| {
            if let Payload::Delta(data) = payload {
                observed.push(data.to_vec());
            }
            Ok(())
        })?;
        reader.advance(next);
        assert_eq!(observed, [B, A]);
        assert_eq!(reader, before);
        assert_eq!(replay(root, &mut reader)?, [DELTA]);
        assert_eq!(reader, writer);
        assert_eq!(
            replay(root, &mut Cursor::default())?,
            [SNAPSHOT, B, A, DELTA]
        );
        Ok(())
    }

    #[test]
    fn cold_gap_corrupt_fold_and_failed_stage_leave_cursor_intact() -> CoreResult<()> {
        let scratch = Scratch::new();
        let root = &scratch.0;
        let mut writer = create(root, ID, SNAPSHOT)?;
        let dir = open_generation(root, ID)?;
        let stage = format!("slot-{}.next", crate::digest(b"a"));
        new_file(&dir, &stage)?.write_all(b"torn")?;
        assert_eq!(replay(root, &mut Cursor::default())?, [SNAPSHOT]);
        Activity::stage(root, ID, "a", 0, A)?.publish_independent(ID, &writer.head)?;
        Activity::stage(root, ID, "b", 0, B)?.publish_independent(ID, &writer.head)?;
        assert_eq!(replay(root, &mut writer)?, [A, B]);
        let before = writer.clone();
        open_file(&dir, &name(3), true)?.set_len(LIMIT + 1)?;
        assert_eq!(
            append(root, ID, &mut writer, DELTA).unwrap_err().code(),
            CORRUPT
        );
        assert_eq!(writer, before);
        assert_eq!(read_head(&dir)?.0.sequence, 1);
        unlink_file(&dir, &name(2))?;
        let mut fresh = Cursor::default();
        assert_eq!(replay(root, &mut fresh).unwrap_err().code(), CORRUPT);
        assert_eq!(fresh, Cursor::default());
        remove(root, ID)?;
        assert!(!scratch.generation().exists());
        Ok(())
    }
}

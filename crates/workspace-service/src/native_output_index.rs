//! SQLite-authenticated block hashes for sealed native command output.
use cortex_core::{CoreError, CoreResult};
use rusqlite::{Connection, OptionalExtension};
use sha2::{Digest, Sha256};
use std::io::{ErrorKind, Read, Seek, SeekFrom};

const BLOCK_BYTES: u64 = 65536;
const MISMATCH: CoreError = CoreError::Refused("output_integrity_mismatch");

pub(super) struct Fingerprints {
    pub sha256: String,
    pub size: u64,
    blocks: Vec<[u8; 32]>,
}

pub(super) fn fingerprint(mut file: impl Read + Seek) -> CoreResult<Fingerprints> {
    let mut sha256 = Sha256::new();
    let mut size = 0;
    let mut blocks = Vec::new();
    let mut block = Vec::with_capacity(BLOCK_BYTES as usize);
    file.seek(SeekFrom::Start(0))?;
    loop {
        block.clear();
        file.by_ref().take(BLOCK_BYTES).read_to_end(&mut block)?;
        if block.is_empty() {
            break;
        }
        size += block.len() as u64;
        sha256.update(&block);
        blocks.push(Sha256::digest(&block).into());
    }
    Ok(Fingerprints {
        sha256: format!("{:x}", sha256.finalize()),
        size,
        blocks,
    })
}

impl Fingerprints {
    pub(super) fn blocks(&self) -> &[[u8; 32]] {
        &self.blocks
    }

    /// Write the index alongside the terminal row, in the same store transaction.
    pub(super) fn persist(&self, db: &Connection, id: &str) -> CoreResult<()> {
        let mut rows = db.prepare("INSERT INTO large_output_blocks VALUES (?,?,?)")?;
        // A separate manifest entry distinguishes a legacy artifact from a damaged index.
        rows.execute((id, -1_i64, self.sha256.as_bytes()))?;
        for (index, sha256) in self.blocks.iter().enumerate() {
            rows.execute((id, index as i64, sha256.as_slice()))?;
        }
        Ok(())
    }
}

pub(super) struct PageIndex {
    size: u64,
    start: u64,
    end: u64,
    blocks: Vec<Vec<u8>>,
}

impl PageIndex {
    /// Look up only the blocks intersecting the requested page.
    pub(super) fn load(
        db: &Connection,
        id: &str,
        expected: Option<&str>,
        size: u64,
        offset: u64,
        limit: u64,
    ) -> CoreResult<Option<Self>> {
        // A pre-index format-12 store is still a valid read-only store.
        let installed: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name='large_output_blocks' AND type='table')",
            [],
            |r| r.get(0),
        )?;
        if !installed {
            return Ok(None);
        }
        let manifest: Option<Vec<u8>> = db
            .query_row(
                "SELECT digest FROM large_output_blocks WHERE output_id=? AND block_index=-1",
                [id],
                |r| r.get(0),
            )
            .optional()?;
        let Some(manifest) = manifest else {
            return Ok(None);
        };
        if Some(manifest.as_slice()) != expected.map(str::as_bytes) {
            return Err(MISMATCH);
        }
        let start = offset.min(size);
        let end = offset.saturating_add(limit).min(size);
        let first = start / BLOCK_BYTES;
        let last = if start < end {
            end.div_ceil(BLOCK_BYTES)
        } else {
            first
        };
        let mut query = db.prepare(
            "SELECT digest FROM large_output_blocks
             WHERE output_id=? AND block_index>=? AND block_index<? ORDER BY block_index",
        )?;
        let blocks = query
            .query_map((id, first as i64, last as i64), |r| r.get(0))?
            .collect::<Result<Vec<_>, _>>()?;
        if blocks.len() as u64 != last - first {
            return Err(MISMATCH);
        }
        Ok(Some(Self {
            size,
            start,
            end,
            blocks,
        }))
    }

    /// Return bytes from the same buffers whose hashes were verified.
    pub(super) fn read(self, mut file: impl Read + Seek, actual_size: u64) -> CoreResult<Vec<u8>> {
        if actual_size != self.size {
            return Err(MISMATCH);
        }
        if self.blocks.is_empty() {
            return Ok(Vec::new());
        }
        let mut position = (self.start / BLOCK_BYTES) * BLOCK_BYTES;
        file.seek(SeekFrom::Start(position))?;
        let mut page = Vec::with_capacity((self.end - self.start) as usize);
        let mut block = vec![0; BLOCK_BYTES as usize];
        for digest in self.blocks {
            let count = (self.size - position).min(BLOCK_BYTES) as usize;
            let block = &mut block[..count];
            if let Err(error) = file.read_exact(block) {
                return Err(if error.kind() == ErrorKind::UnexpectedEof {
                    MISMATCH
                } else {
                    error.into()
                });
            }
            if Sha256::digest(&*block)[..] != digest {
                return Err(MISMATCH);
            }
            let start = self.start.saturating_sub(position) as usize;
            let end = (self.end - position).min(count as u64) as usize;
            page.extend_from_slice(&block[start..end]);
            position += count as u64;
        }
        Ok(page)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs::File, io::Write, os::unix::fs::OpenOptionsExt};

    struct CountedFile<'a> {
        file: &'a mut File,
        bytes: u64,
    }

    impl Read for CountedFile<'_> {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            let count = self.file.read(buf)?;
            self.bytes += count as u64;
            Ok(count)
        }
    }

    impl Seek for CountedFile<'_> {
        fn seek(&mut self, pos: SeekFrom) -> std::io::Result<u64> {
            self.file.seek(pos)
        }
    }

    #[test]
    fn indexed_pages_read_only_touched_blocks_and_detect_corruption() {
        let path = std::env::temp_dir().join(format!(
            "cortex-output-index-{}",
            crate::native_effects::identity().unwrap()
        ));
        let mut file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
            .unwrap();
        std::fs::remove_file(path).unwrap();
        let size = 68 * BLOCK_BYTES + 13;
        let sample = b"abc123";
        let offset = 50 * BLOCK_BYTES - 2;
        file.set_len(size).unwrap();
        file.seek(SeekFrom::Start(offset)).unwrap();
        file.write_all(sample).unwrap();
        let fingerprints = fingerprint(&mut file).unwrap();
        assert_eq!(fingerprints.size, size);
        let db = Connection::open_in_memory().unwrap();
        db.pragma_update(None, "foreign_keys", "ON").unwrap();
        db.execute_batch(cortex_core::store::schema::SQL).unwrap();
        db.execute_batch(cortex_core::store::schema::LARGE_OUTPUT_BLOCKS)
            .unwrap();
        db.execute("INSERT INTO tasks VALUES ('t','/fixture','fixture')", [])
            .unwrap();
        db.execute(
            "INSERT INTO large_outputs VALUES ('lo_fixture','t','worker','terminal',?,
                'output.bin',?,0,0,NULL,NULL,'fixture')",
            (&fingerprints.sha256, size as i64),
        )
        .unwrap();
        let lookup = |offset, limit| {
            PageIndex::load(
                &db,
                "lo_fixture",
                Some(&fingerprints.sha256),
                size,
                offset,
                limit,
            )
        };
        assert!(lookup(offset, 6).unwrap().is_none());
        fingerprints.persist(&db, "lo_fixture").unwrap();
        let mut counted = CountedFile {
            file: &mut file,
            bytes: 0,
        };
        let page = lookup(offset, 6)
            .unwrap()
            .unwrap()
            .read(&mut counted, size)
            .unwrap();
        assert_eq!(page, sample);
        assert_eq!(counted.bytes, 2 * BLOCK_BYTES);

        counted.bytes = 0;
        let page = lookup(size - 4, 25)
            .unwrap()
            .unwrap()
            .read(&mut counted, size)
            .unwrap();
        assert_eq!(page, [0; 4]);
        assert_eq!(counted.bytes, 13);

        counted.file.seek(SeekFrom::Start(offset + 2)).unwrap();
        counted.file.write_all(b"X").unwrap();
        assert_eq!(
            lookup(offset, 6)
                .unwrap()
                .unwrap()
                .read(&mut counted, size)
                .unwrap_err()
                .code(),
            "output_integrity_mismatch"
        );
        db.execute(
            "DELETE FROM large_output_blocks WHERE output_id='lo_fixture' AND block_index=49",
            [],
        )
        .unwrap();
        assert!(matches!(
            lookup(offset, 6),
            Err(CoreError::Refused("output_integrity_mismatch"))
        ));
        db.execute("DELETE FROM large_outputs WHERE id='lo_fixture'", [])
            .unwrap();
        let remaining: i64 = db
            .query_row("SELECT COUNT(*) FROM large_output_blocks", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(remaining, 0);
    }
}

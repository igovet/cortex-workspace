//! Bind a read-only assignment to immutable in-memory pixels from its checkout.
use crate::{native_attachments, native_project};
use cortex_core::{CoreError, CoreResult};
use serde_json::{Value, json};
use std::{
    io::{Cursor, Read},
    os::unix::fs::MetadataExt,
    path::Path,
};

const MAX_BYTES: usize = 4 * 1024 * 1024;
const MAX_PIXELS: u32 = 8_000_000;
pub(super) const UNAVAILABLE: &str = "visual_evidence_unavailable";
pub(super) const ENGINE_UNAVAILABLE: &str = "visual_evidence_engine_unavailable";

pub(super) struct Evidence {
    revision: i64,
    pub(super) images: Vec<native_attachments::Stored>,
}

impl Evidence {
    pub(super) fn binding(&self) -> Value {
        json!({
            "revision": self.revision,
            "images": self.images.iter().map(|entry| json!({
                "path": entry.name, "sha256": entry.sha256, "size_bytes": entry.bytes.len()
            })).collect::<Vec<_>>(),
        })
    }
}

/// May read only the named, scoped files of the exact claimed checkout. No search,
/// URL resolution, inferred directory contents, or path grants.
pub(super) fn collect(
    root: &Path,
    revision: i64,
    scope: &[String],
    paths: &[String],
) -> CoreResult<Evidence> {
    let unavailable = |_| CoreError::Refused(UNAVAILABLE);
    let folder = native_project::open_project_root(root).map_err(unavailable)?;
    let mut remaining = MAX_BYTES;
    let mut images = Vec::new();
    for path in paths {
        if !cortex_core::visual_evidence::path_is_png(path)
            || native_project::safe(path).is_err()
            || native_project::protected(root, path).is_some()
            || !scope
                .iter()
                .any(|entry| native_project::scope_covers(entry, path))
        {
            return Err(CoreError::Refused("visual_evidence_scope_refused"));
        }
        let observed = native_project::openat(&folder, path, libc::O_PATH).map_err(unavailable)?;
        let metadata = observed
            .metadata()
            .map_err(|_| CoreError::Refused(UNAVAILABLE))?;
        if !metadata.is_file() || metadata.nlink() != 1 || metadata.len() > remaining as u64 {
            return Err(CoreError::Refused(UNAVAILABLE));
        }
        let file = native_project::openat(&folder, path, libc::O_RDONLY).map_err(unavailable)?;
        let current = file
            .metadata()
            .map_err(|_| CoreError::Refused(UNAVAILABLE))?;
        let identity = |m: &std::fs::Metadata| {
            (
                m.dev(),
                m.ino(),
                m.len(),
                m.mtime(),
                m.mtime_nsec(),
                m.ctime(),
                m.ctime_nsec(),
            )
        };
        if identity(&metadata) != identity(&current) {
            return Err(CoreError::Refused(UNAVAILABLE));
        }
        let mut bytes = Vec::new();
        (&file)
            .take(remaining as u64 + 1)
            .read_to_end(&mut bytes)
            .map_err(|_| CoreError::Refused(UNAVAILABLE))?;
        let after = file
            .metadata()
            .map_err(|_| CoreError::Refused(UNAVAILABLE))?;
        if identity(&current) != identity(&after)
            || bytes.len() > remaining
            || bytes.len() as u64 != metadata.len()
            || !png_pixels(&bytes)
        {
            return Err(CoreError::Refused(UNAVAILABLE));
        }
        remaining -= bytes.len();
        let sha256 = native_project::digest(&bytes);
        images.push(native_attachments::Stored {
            kind: "image".into(),
            mime: Some("image/png".into()),
            name: Some(path.clone()),
            uri: None,
            key: format!("visual:{sha256}:{path}"),
            sha256,
            bytes,
        });
    }
    Ok(Evidence { revision, images })
}

fn png_pixels(bytes: &[u8]) -> bool {
    let mut decoder = png::Decoder::new(Cursor::new(bytes));
    decoder.set_limits(png::Limits {
        bytes: 48 * 1024 * 1024,
    });
    let Ok(mut reader) = decoder.read_info() else {
        return false;
    };
    let info = reader.info();
    if info.animation_control.is_some()
        || info
            .width
            .checked_mul(info.height)
            .is_none_or(|n| n == 0 || n > MAX_PIXELS)
    {
        return false;
    }
    let size = reader.output_buffer_size();
    if size > 32 * 1024 * 1024 {
        return false;
    }
    let mut pixels = vec![0; size];
    reader.next_frame(&mut pixels).is_ok() && reader.finish().is_ok()
}

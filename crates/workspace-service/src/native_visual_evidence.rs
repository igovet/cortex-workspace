//! Bind a read-only assignment to immutable in-memory pixels from its checkout.
use crate::{native_attachments, native_project};
use cortex_core::{CoreError, CoreResult};
use serde_json::{json, Value};
use std::{
    io::{Cursor, Read},
    os::unix::fs::MetadataExt,
    path::Path,
};

const MAX_BYTES: usize = 4 * 1024 * 1024;
const MAX_PIXELS: u32 = 8_000_000;
pub(super) const UNAVAILABLE: &str = "visual_evidence_unavailable";
/// The named images are individually valid but together exceed the aggregate byte
/// budget: a distinct refusal, never reported as unavailable evidence.
pub(super) const BUDGET: &str = "visual_evidence_budget_exceeded";

/// Budget diagnostic for a budget refusal: required and allowed bytes and the first
/// image (by index in the named list) that crosses the budget. Reads file sizes only
/// and returns `None` when any named file cannot be inspected, so a missing or
/// invalid image is never misdescribed as a budget problem.
pub(super) fn budget_detail(root: &Path, paths: &[String]) -> Option<Value> {
    let mut sizes = Vec::with_capacity(paths.len());
    for path in paths {
        sizes.push(file_size(root, path)?);
    }
    over_budget(paths, &sizes)
}

/// Preflight at plan acceptance: the named images that already exist are measured with
/// the same budget and size computation as dispatch; an image that does not exist yet
/// (a predecessor captures it) cannot be judged and is skipped, because files only add
/// to the total. `Some` means the node can never fit, whatever else is captured.
pub(super) fn budget_preflight(root: &Path, paths: &[String]) -> Option<Value> {
    let (named, sizes): (Vec<String>, Vec<u64>) = paths
        .iter()
        .filter_map(|path| Some((path.clone(), file_size(root, path)?)))
        .unzip();
    let mut detail = over_budget(&named, &sizes)?;
    detail["images"] = json!(paths.len());
    detail["images_measured"] = json!(named.len());
    Some(detail)
}

/// The correctable reply of `plan_submit` / `steer_plan` for a proposed node whose
/// existing images can never fit the budget: the distinct budget code, the node and the
/// exact diagnostic with the bounded split. `None` when every node can fit.
pub(super) fn plan_preflight_reply(root: &Path, tool: &str, arguments: &Value) -> Option<Value> {
    let nodes = match tool {
        "plan_submit" => arguments["plan"]["tasks"].as_array(),
        _ => arguments["changes"]["upsert_tasks"]
            .as_array()
            .or_else(|| arguments["plan"]["tasks"].as_array()),
    }?;
    for node in nodes {
        let Some(images) = node["visual_evidence"].as_array() else {
            continue;
        };
        let paths: Vec<String> = images
            .iter()
            .filter_map(|p| p.as_str().map(str::to_owned))
            .collect();
        let Some(budget) = budget_preflight(root, &paths) else {
            continue;
        };
        let value = json!({
            "code": BUDGET, "recorded": false, "field": "plan.tasks.visual_evidence",
            "node": node["id"], "budget": budget,
            "message": format!("Nothing was recorded. The images this node names already exceed the visual-input budget of {MAX_BYTES} bytes in total (budget.required_bytes required, budget.allowed_bytes allowed; budget.offending_path is the first image that crosses it). Split the node into several read-only inspection nodes, one per entry of budget.batches, and list in each only that batch's images in visual_evidence; an image listed in budget.oversized is over the limit by itself and must be captured smaller. Submit the corrected plan again now."),
            "next": crate::native_tool_errors::SILENT_RETRY,
        });
        return Some(json!({
            "content": [{"type": "text", "text": value.to_string()}],
            "structuredContent": value, "isError": true,
        }));
    }
    None
}

/// Size of a named, safe, regular file of the checkout; `None` for anything else.
fn file_size(root: &Path, path: &str) -> Option<u64> {
    native_project::safe(path).ok()?;
    let metadata = std::fs::symlink_metadata(root.join(path)).ok()?;
    metadata.is_file().then(|| metadata.len())
}

/// The budget diagnostic of images with the given sizes, or `None` when they fit.
fn over_budget(paths: &[String], sizes: &[u64]) -> Option<Value> {
    let total: u64 = sizes.iter().sum();
    if total <= MAX_BYTES as u64 {
        return None;
    }
    let mut running = 0u64;
    let mut offending = 0;
    for (index, size) in sizes.iter().enumerate() {
        running += size;
        if running > MAX_BYTES as u64 {
            offending = index;
            break;
        }
    }
    // Exact, order-preserving split into batches that each fit the budget and the
    // per-node image limit; one image over the byte limit alone cannot be batched.
    let (mut batches, mut oversized): (Vec<Vec<Value>>, Vec<Value>) = (Vec::new(), Vec::new());
    let (mut current, mut bytes) = (Vec::new(), 0u64);
    for (path, size) in paths.iter().zip(sizes) {
        let entry = json!({"path": path, "size_bytes": size});
        if *size > MAX_BYTES as u64 {
            oversized.push(entry);
            continue;
        }
        if !current.is_empty()
            && (bytes + size > MAX_BYTES as u64
                || current.len() >= cortex_core::visual_evidence::MAX_ITEMS)
        {
            batches.push(std::mem::take(&mut current));
            bytes = 0;
        }
        bytes += size;
        current.push(entry);
    }
    if !current.is_empty() {
        batches.push(current);
    }
    Some(json!({
        "required_bytes": total, "allowed_bytes": MAX_BYTES,
        "offending_index": offending, "offending_path": paths[offending],
        "images": paths.len(), "max_pixels_per_image": MAX_PIXELS,
        "batches": batches, "oversized": oversized,
    }))
}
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
        if !metadata.is_file() || metadata.nlink() != 1 {
            return Err(CoreError::Refused(UNAVAILABLE));
        }
        if metadata.len() > remaining as u64 {
            return Err(CoreError::Refused(BUDGET));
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
        // A file that changed while it was read stays unavailable; only an image
        // that is stable and still over the remaining budget is a budget problem.
        if identity(&current) == identity(&after)
            && bytes.len() as u64 == metadata.len()
            && bytes.len() > remaining
        {
            return Err(CoreError::Refused(BUDGET));
        }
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

#[cfg(test)]
mod tests {
    use super::*;

    /// A valid noisy PNG of about 1.4 MB: each one fits the aggregate budget alone.
    fn noisy_png(seed: u32) -> Vec<u8> {
        let (width, height) = (800u32, 600u32);
        let mut state = seed;
        let pixels: Vec<u8> = (0..width * height * 3)
            .map(|_| {
                state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                (state >> 24) as u8
            })
            .collect();
        let mut bytes = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut bytes, width, height);
            encoder.set_color(png::ColorType::Rgb);
            encoder.set_depth(png::BitDepth::Eight);
            encoder
                .write_header()
                .unwrap()
                .write_image_data(&pixels)
                .unwrap();
        }
        bytes
    }

    fn project(name: &str) -> std::path::PathBuf {
        let root = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/test-scratch")
            .join(format!("visual-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("ev")).unwrap();
        root.canonicalize().unwrap()
    }

    #[test]
    fn aggregate_budget_overflow_is_a_budget_refusal_with_a_diagnostic() {
        let root = project("budget");
        let paths: Vec<String> = (0..4).map(|i| format!("ev/{i}.png")).collect();
        for (i, path) in paths.iter().enumerate() {
            std::fs::write(root.join(path), noisy_png(i as u32 + 1)).unwrap();
        }
        let scope = vec!["ev".to_owned()];
        // Each image alone, and two together, fit the budget.
        if let Err(error) = collect(&root, 1, &scope, &paths[..1]) {
            panic!("one image fits the budget: {}", error.code());
        }
        assert_eq!(
            collect(&root, 1, &scope, &paths[..2]).unwrap().images.len(),
            2
        );
        // Together they exceed it: a budget refusal, not "unavailable".
        let error = collect(&root, 1, &scope, &paths)
            .err()
            .expect("over budget");
        assert_eq!(error.code(), BUDGET);
        let detail = budget_detail(&root, &paths).expect("diagnostic");
        assert_eq!(detail["allowed_bytes"], MAX_BYTES);
        assert!(detail["required_bytes"].as_u64().unwrap() > MAX_BYTES as u64);
        assert_eq!(detail["images"], 4);
        let offending = detail["offending_index"].as_u64().unwrap() as usize;
        assert!(offending >= 2 && offending < 4, "{detail}");
        assert_eq!(detail["offending_path"], paths[offending]);
        // The bounded batch that fits keeps every image's path and digest.
        let batch = collect(&root, 1, &scope, &paths[..offending]).unwrap();
        assert_eq!(
            batch.binding()["images"].as_array().unwrap().len(),
            offending
        );
        // Other failures stay distinct: a missing image is unavailable and gets no
        // budget diagnostic; a path outside the scope is a scope refusal.
        let mut missing = paths.clone();
        missing.push("ev/absent.png".to_owned());
        assert_eq!(budget_detail(&root, &missing), None);
        assert_eq!(
            collect(&root, 1, &scope, &["ev/absent.png".to_owned()])
                .err()
                .unwrap()
                .code(),
            UNAVAILABLE
        );
        assert_eq!(
            collect(&root, 1, &["other".to_owned()], &paths[..1])
                .err()
                .unwrap()
                .code(),
            "visual_evidence_scope_refused"
        );
        // An invalid image within the budget is unavailable, not a budget problem.
        std::fs::write(root.join("ev/bad.png"), b"no pixels").unwrap();
        assert_eq!(
            collect(&root, 1, &scope, &["ev/bad.png".to_owned()])
                .err()
                .unwrap()
                .code(),
            UNAVAILABLE
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn plan_acceptance_refuses_an_over_budget_visual_node_with_the_distinct_code() {
        let root = project("plan");
        let paths: Vec<String> = (0..4).map(|i| format!("ev/{i}.png")).collect();
        for (i, path) in paths.iter().enumerate() {
            std::fs::write(root.join(path), noisy_png(i as u32 + 1)).unwrap();
        }
        let node = |id: &str, images: &[String]| json!({"id": id, "read_only": true, "visual_evidence": images});
        let fits = json!({"plan": {"tasks": [node("a", &paths[..2])]}});
        assert_eq!(plan_preflight_reply(&root, "plan_submit", &fits), None);
        let over = json!({"plan": {"tasks": [node("a", &paths[..2]), node("big", &paths)]}});
        let reply = plan_preflight_reply(&root, "plan_submit", &over).expect("refused");
        assert_eq!(reply["isError"], true);
        let value = &reply["structuredContent"];
        assert_eq!(value["code"], BUDGET);
        assert_eq!(value["recorded"], false);
        assert_eq!(value["node"], "big");
        assert!(value["budget"]["required_bytes"].as_u64().unwrap() > MAX_BYTES as u64);
        assert!(value["budget"]["batches"].as_array().unwrap().len() >= 2);
        // The same node proposed by a targeted steering amendment is refused alike.
        let steer = json!({"changes": {"upsert_tasks": [node("big", &paths)]}});
        assert_eq!(
            plan_preflight_reply(&root, "steer_plan", &steer).unwrap()["structuredContent"]["code"],
            BUDGET
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn preflight_uses_the_dispatch_budget_and_splits_into_exact_bounded_batches() {
        let root = project("preflight");
        let paths: Vec<String> = (0..4).map(|i| format!("ev/{i}.png")).collect();
        for (i, path) in paths.iter().enumerate() {
            std::fs::write(root.join(path), noisy_png(i as u32 + 1)).unwrap();
        }
        // Within the budget, with an image a predecessor still has to capture: no refusal.
        let mut later = paths[..2].to_vec();
        later.push("ev/later.png".to_owned());
        assert_eq!(budget_preflight(&root, &later), None);
        // Over the budget already, whatever the predecessor captures later.
        let mut named = paths.clone();
        named.push("ev/later.png".to_owned());
        let detail = budget_preflight(&root, &named).expect("over budget");
        assert_eq!(detail["allowed_bytes"], MAX_BYTES);
        assert_eq!(detail["images"], 5);
        assert_eq!(detail["images_measured"], 4);
        // Dispatch computes the identical requirement for the same existing images.
        let dispatch = budget_detail(&root, &paths).expect("over budget");
        assert_eq!(detail["required_bytes"], dispatch["required_bytes"]);
        assert_eq!(detail["offending_path"], dispatch["offending_path"]);
        // The suggested batches cover every measured image exactly once, in order, and
        // each of them is a set `collect` accepts.
        let batches = detail["batches"].as_array().unwrap();
        assert!(batches.len() >= 2, "{detail}");
        let flat: Vec<String> = batches
            .iter()
            .flat_map(|b| b.as_array().unwrap())
            .map(|e| e["path"].as_str().unwrap().to_owned())
            .collect();
        assert_eq!(flat, paths);
        let scope = vec!["ev".to_owned()];
        for batch in batches {
            let names: Vec<String> = batch
                .as_array()
                .unwrap()
                .iter()
                .map(|e| e["path"].as_str().unwrap().to_owned())
                .collect();
            assert_eq!(
                collect(&root, 1, &scope, &names).unwrap().images.len(),
                names.len()
            );
        }
        assert!(detail["oversized"].as_array().unwrap().is_empty());
        // Exactly the budget fits: the boundary is not a refusal.
        std::fs::write(root.join("ev/exact.png"), vec![0u8; MAX_BYTES]).unwrap();
        assert_eq!(budget_preflight(&root, &["ev/exact.png".to_owned()]), None);
        // One image over the byte limit by itself cannot be batched: it is named.
        std::fs::write(root.join("ev/big.png"), vec![0u8; MAX_BYTES + 1]).unwrap();
        let big = budget_preflight(&root, &["ev/big.png".to_owned()]).expect("over budget");
        assert_eq!(big["oversized"][0]["path"], "ev/big.png");
        assert!(big["batches"].as_array().unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }
}

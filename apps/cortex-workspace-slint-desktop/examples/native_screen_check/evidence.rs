//! PNG encoding and strict manifest round trip, plus the review artifacts beside it.
//!
//! The capture directory holds exactly the registered PNGs and `manifest.json`. Once the
//! manifest exists it may also hold the owner-facing review artifacts, and each one is
//! checked, not just its kind:
//!
//! - `summary.md`: a regular file.
//! - `recordings/`: exactly the clips of [`RECORDINGS`], each a complete MP4 whose video
//!   track has the expected window size, bound to the capture manifest by `SHA256SUMS`.
//! - `compare/`: exactly one side-by-side image for every capture that has a webview
//!   reference of the same name in the sibling `webview-ref/` directory, each made of
//!   that reference (left) and that capture (right) pixel for pixel, plus optionally the
//!   `inventory.sh` helper that produced them.

use crate::scenarios::{Case, Size, RECORDINGS};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io::{BufReader, BufWriter, Cursor};
use std::path::Path;

/// The comparison images' sibling directory of webview captures.
const WEBVIEW_REF: &str = "webview-ref";
/// The script that made the comparison images, kept beside them.
const COMPARE_HELPER: &str = "inventory.sh";

pub fn snapshot(window: &slint::Window, path: &Path, size: (u32, u32)) {
    let image = window.take_snapshot().expect("Slint window snapshot");
    assert_eq!((image.width(), image.height()), size);
    let mut encoder = png::Encoder::new(
        BufWriter::new(File::create_new(path).unwrap()),
        size.0,
        size.1,
    );
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder.write_header().unwrap();
    writer.write_image_data(image.as_bytes()).unwrap();
    writer.finish().unwrap();
}

pub fn write_manifest(out: &Path, task_key: &str, cases: &[Case]) {
    let manifest = read_images(out, cases, task_key, false);
    let path = out.join("manifest.json");
    let file = File::create_new(&path).unwrap();
    serde_json::to_writer_pretty(BufWriter::new(file), &manifest).unwrap();
    verify(out, task_key, cases);
}

/// Require the approval slice inventory on final verification, not during capture.
pub fn verify_s05_inventory(out: &Path) {
    let mut names = BTreeSet::new();
    for screen in [
        "board-columns",
        "conversation-question",
        "conversation-result",
        "settings-defaults",
    ] {
        for size in ["960x540", "1280x800", "1920x1080"] {
            for theme in ["light", "dark"] {
                names.insert(format!("{screen}-{size}-{theme}.png"));
            }
        }
    }
    for screen in ["conversation-phone", "home-first-view"] {
        for theme in ["light", "dark"] {
            names.insert(format!("{screen}-390x844-{theme}.png"));
        }
    }
    let web = out.parent().unwrap().join(WEBVIEW_REF);
    let references = regular_files(&web);
    let mut web_files = names.clone();
    web_files
        .extend(["index.md", "inputs.sha256", "screens.md", "specimen.json"].map(str::to_owned));
    verify_hashes(&web, &web_files);
    let service = out.join("service");
    let native = regular_files_for_names(&service, &names);
    assert_eq!(native, names, "missing required native capture");
    assert!(
        names.is_subset(&references),
        "missing required webview capture"
    );
    let mut comparisons = regular_files(&out.join("compare"));
    comparisons.remove(COMPARE_HELPER);
    comparisons.remove("SHA256SUMS");
    assert_eq!(
        comparisons, names,
        "required comparisons differ from inventory"
    );
    verify_service(&service, &names);
    verify_hashes(&out.join("compare"), &names);
    let captures: Vec<String> = names.iter().cloned().collect();
    verify_comparisons(&out.join("compare"), &web, &service, &captures);
    verify_recordings(&out.join("recordings"), RECORDINGS);
}

fn verify_hashes(dir: &Path, files: &BTreeSet<String>) {
    let lines: Vec<String> = fs::read_to_string(dir.join("SHA256SUMS"))
        .expect("hash inventory")
        .lines()
        .map(str::to_owned)
        .collect();
    let expected: BTreeSet<String> = files
        .iter()
        .map(|name| {
            format!(
                "{:x}  {name}",
                Sha256::digest(fs::read(dir.join(name)).unwrap())
            )
        })
        .collect();
    assert_eq!(lines.len(), expected.len(), "duplicate or missing hashes");
    assert_eq!(
        lines.into_iter().collect::<BTreeSet<_>>(),
        expected,
        "hash inventory differs"
    );
}

fn verify_service(dir: &Path, names: &BTreeSet<String>) {
    let mut expected = names.clone();
    expected.extend(["manifest.json", "specimen.json", "SHA256SUMS"].map(str::to_owned));
    assert_eq!(regular_files(dir), expected, "service inventory differs");
    let manifest: Value =
        serde_json::from_slice(&fs::read(dir.join("manifest.json")).unwrap()).unwrap();
    let images = manifest["images"]
        .as_array()
        .expect("service manifest images");
    let listed: BTreeSet<String> = images
        .iter()
        .map(|image| {
            image["file"]
                .as_str()
                .expect("service image file")
                .to_owned()
        })
        .collect();
    assert_eq!(
        images.len(),
        names.len(),
        "duplicate or missing service image"
    );
    assert_eq!(&listed, names, "service manifest image inventory differs");
    let mut files = names.clone();
    files.extend(["manifest.json", "specimen.json"].map(str::to_owned));
    verify_hashes(dir, &files);
}

fn regular_files_for_names(dir: &Path, names: &BTreeSet<String>) -> BTreeSet<String> {
    names
        .iter()
        .filter(|name| fs::symlink_metadata(dir.join(name)).is_ok_and(|m| m.file_type().is_file()))
        .cloned()
        .collect()
}

pub fn verify(out: &Path, task_key: &str, cases: &[Case]) {
    let expected = read_images(out, cases, task_key, true);
    let found: Value = serde_json::from_reader(BufReader::new(
        File::open(out.join("manifest.json")).unwrap(),
    ))
    .unwrap();
    assert_eq!(
        found, expected,
        "manifest does not match the capture registry or the PNG bytes"
    );
    println!(
        "Verified {task_key}: {} PNGs, dimensions and SHA-256",
        cases.len()
    );
    if out.join("recordings").is_dir() {
        verify_recordings(&out.join("recordings"), RECORDINGS);
        println!("Verified {task_key}: {} transition clips", RECORDINGS.len());
    }
    if task_key != "s05" && out.join("compare").is_dir() {
        let web = out
            .parent()
            .expect("the capture directory has a parent")
            .join(WEBVIEW_REF);
        let captures: Vec<String> = cases.iter().map(|case| case.file()).collect();
        let count = verify_comparisons(&out.join("compare"), &web, out, &captures);
        println!("Verified {task_key}: {count} webview/native comparisons");
    }
}

fn read_images(out: &Path, cases: &[Case], task_key: &str, manifest_present: bool) -> Value {
    let mut names = BTreeSet::new();
    let images: Vec<_> = cases
        .iter()
        .map(|case| {
            let file = case.file();
            assert!(names.insert(file.clone()), "duplicate capture {file}");
            let bytes = fs::read(out.join(&file)).unwrap_or_else(|e| panic!("read {file}: {e}"));
            let png = png::Decoder::new(Cursor::new(&bytes)).read_info().unwrap();
            assert_eq!((png.info().width, png.info().height), case.size, "{file}");
            json!({
                "screen": case.screen(),
                "state": case.state(),
                "size": case.dimensions(),
                "theme": case.theme(),
                "file": file,
                "sha256": format!("{:x}", Sha256::digest(&bytes)),
            })
        })
        .collect();
    if manifest_present {
        names.insert("manifest.json".into());
    }
    let actual: BTreeSet<_> = fs::read_dir(out)
        .unwrap()
        .filter_map(|entry| {
            let entry = entry.unwrap();
            let name = entry.file_name().into_string().unwrap();
            let kind = entry.file_type().unwrap();
            // Review notes, recordings and comparisons are not in the PNG manifest;
            // `verify` checks the contents of the two directories.
            match (manifest_present, name.as_str()) {
                (true, "summary.md") => {
                    assert!(kind.is_file(), "{:?} is not a regular file", entry.path());
                    None
                }
                (true, "recordings" | "compare" | "service") => {
                    assert!(kind.is_dir(), "{:?} is not a directory", entry.path());
                    None
                }
                _ => {
                    assert!(kind.is_file(), "{:?} is not a regular file", entry.path());
                    Some(name)
                }
            }
        })
        .collect();
    assert_eq!(actual, names, "capture directory differs from the registry");
    json!({ "task_key": task_key, "images": images })
}

/// The regular files of `dir` by name; anything else (a link, a directory) fails.
fn regular_files(dir: &Path) -> BTreeSet<String> {
    fs::read_dir(dir)
        .unwrap_or_else(|e| panic!("read {dir:?}: {e}"))
        .map(|entry| {
            let entry = entry.unwrap();
            assert!(
                entry.file_type().unwrap().is_file(),
                "{:?} is not a regular file",
                entry.path()
            );
            entry.file_name().into_string().unwrap()
        })
        .collect()
}

/// Require the capture manifest digest and one digest per registered recording.
/// The launcher writes this inventory after capturing and decoding every clip.
fn verify_recordings(dir: &Path, clips: &[(&str, Size)]) {
    let mut expected: BTreeSet<String> = clips
        .iter()
        .map(|(name, _)| format!("{name}.mp4"))
        .collect();
    expected.insert("SHA256SUMS".into());
    assert_eq!(
        regular_files(dir),
        expected,
        "recordings differ from the registered clips"
    );
    let capture = fs::read(dir.parent().unwrap().join("manifest.json")).unwrap();
    let mut hashes = format!("{:x}  ../manifest.json\n", Sha256::digest(&capture));
    for (name, size) in clips {
        let file = format!("{name}.mp4");
        let bytes = fs::read(dir.join(&file)).unwrap_or_else(|e| panic!("read {file}: {e}"));
        assert_eq!(
            mp4_video_size(&bytes, &file),
            *size,
            "{file}: recorded window size"
        );
        hashes.push_str(&format!("{:x}  {file}\n", Sha256::digest(&bytes)));
    }
    assert_eq!(
        fs::read_to_string(dir.join("SHA256SUMS")).unwrap(),
        hashes,
        "recordings do not match their capture manifest or recorded bytes"
    );
}

/// The ISO media boxes of `bytes`: each box's type and body. The boxes must tile the
/// bytes exactly (a truncated or padded file fails).
fn boxes<'a>(bytes: &'a [u8], file: &str) -> Vec<([u8; 4], &'a [u8])> {
    let mut out = Vec::new();
    let mut at = 0;
    while at < bytes.len() {
        let head = bytes
            .get(at..at + 8)
            .unwrap_or_else(|| panic!("{file}: truncated box"));
        let mut size = u32::from_be_bytes(head[..4].try_into().unwrap()) as usize;
        let kind: [u8; 4] = head[4..8].try_into().unwrap();
        let mut body = at + 8;
        if size == 1 {
            let large = bytes
                .get(at + 8..at + 16)
                .unwrap_or_else(|| panic!("{file}: truncated box"));
            size = usize::try_from(u64::from_be_bytes(large.try_into().unwrap())).unwrap();
            body = at + 16;
        } else if size == 0 {
            size = bytes.len() - at;
        }
        assert!(
            size >= body - at && at + size <= bytes.len(),
            "{file}: box past the end"
        );
        out.push((kind, &bytes[body..at + size]));
        at += size;
    }
    out
}

/// The width and height of the only video track of a complete MP4 (`ftyp` first, then
/// `moov` and `mdat`).
fn mp4_video_size(bytes: &[u8], file: &str) -> Size {
    let top = boxes(bytes, file);
    assert_eq!(
        top.first().map(|(kind, _)| kind),
        Some(b"ftyp"),
        "{file}: not an MP4"
    );
    assert!(
        top.iter()
            .any(|(kind, body)| kind == b"mdat" && !body.is_empty()),
        "{file}: no media data"
    );
    let moov = top
        .iter()
        .find(|(kind, _)| kind == b"moov")
        .unwrap_or_else(|| panic!("{file}: no movie header"))
        .1;
    let sizes: Vec<Size> = boxes(moov, file)
        .into_iter()
        .filter(|(kind, _)| kind == b"trak")
        .filter_map(|(_, trak)| {
            let tkhd = boxes(trak, file)
                .into_iter()
                .find(|(kind, _)| kind == b"tkhd")?
                .1;
            // Width and height close every track header version, as 16.16 fixed point.
            let tail = tkhd.len().checked_sub(8)?;
            let fixed = |at: usize| u32::from_be_bytes(tkhd[at..at + 4].try_into().unwrap()) >> 16;
            Some((fixed(tail), fixed(tail + 4)))
        })
        .filter(|&(width, height)| width > 0 && height > 0)
        .collect();
    assert_eq!(sizes.len(), 1, "{file}: one video track");
    sizes[0]
}

/// An 8-bit RGBA image decoded from a PNG of any colour type.
struct Rgba {
    width: u32,
    height: u32,
    pixels: Vec<u8>,
}

fn rgba(path: &Path) -> Rgba {
    let bytes = fs::read(path).unwrap_or_else(|e| panic!("read {path:?}: {e}"));
    let mut decoder = png::Decoder::new(Cursor::new(&bytes));
    decoder.set_transformations(png::Transformations::normalize_to_color8());
    let mut reader = decoder
        .read_info()
        .unwrap_or_else(|e| panic!("{path:?}: {e}"));
    let mut buffer = vec![0; reader.output_buffer_size().expect("PNG fits in memory")];
    let info = reader
        .next_frame(&mut buffer)
        .unwrap_or_else(|e| panic!("{path:?}: {e}"));
    let channels = match info.color_type {
        png::ColorType::Grayscale => 1,
        png::ColorType::GrayscaleAlpha => 2,
        png::ColorType::Rgb => 3,
        png::ColorType::Rgba => 4,
        png::ColorType::Indexed => unreachable!("expanded by the transformation"),
    };
    let mut pixels = Vec::with_capacity(info.width as usize * info.height as usize * 4);
    for row in buffer.chunks(info.line_size).take(info.height as usize) {
        for px in row[..info.width as usize * channels].chunks(channels) {
            pixels.extend_from_slice(&match channels {
                1 => [px[0], px[0], px[0], 255],
                2 => [px[0], px[0], px[0], px[1]],
                3 => [px[0], px[1], px[2], 255],
                _ => [px[0], px[1], px[2], px[3]],
            });
        }
    }
    Rgba {
        width: info.width,
        height: info.height,
        pixels,
    }
}

/// `dir` holds exactly one comparison per capture with a webview reference of the same
/// name in `web` (and optionally its helper script); each is that reference beside that
/// capture of `native`, pixel for pixel. Returns how many comparisons were checked.
fn verify_comparisons(dir: &Path, web: &Path, native: &Path, captures: &[String]) -> usize {
    assert!(
        web.is_dir() && !web.is_symlink(),
        "comparisons without the webview captures at {web:?}"
    );
    let references = regular_files(web);
    let pairs: BTreeSet<String> = captures
        .iter()
        .filter(|file| references.contains(*file))
        .cloned()
        .collect();
    assert!(
        !pairs.is_empty(),
        "no capture has a webview reference in {web:?}"
    );
    let mut found = regular_files(dir);
    found.remove(COMPARE_HELPER);
    found.remove("SHA256SUMS");
    assert_eq!(
        found, pairs,
        "comparisons differ from the webview/native pairs"
    );
    for file in &pairs {
        let (left, right) = (rgba(&web.join(file)), rgba(&native.join(file)));
        let pair = rgba(&dir.join(file));
        assert_eq!(
            (left.width, left.height),
            (right.width, right.height),
            "{file}: the webview and native captures differ in size"
        );
        assert_eq!(
            (pair.width, pair.height),
            (left.width + right.width, left.height),
            "{file}: comparison size"
        );
        let (l, r) = (left.width as usize * 4, right.width as usize * 4);
        for (y, row) in pair.pixels.chunks(l + r).enumerate() {
            assert!(
                row[..l] == left.pixels[y * l..(y + 1) * l],
                "{file}: the left half is not the webview capture (row {y})"
            );
            assert!(
                row[l..] == right.pixels[y * r..(y + 1) * r],
                "{file}: the right half is not the native capture (row {y})"
            );
        }
    }
    pairs.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Writes an RGBA (or, with `rgb`, an RGB) PNG whose pixels follow `paint`.
    fn png_file(path: &Path, size: Size, rgb: bool, paint: impl Fn(u32, u32) -> [u8; 3]) {
        let channels = if rgb { 3 } else { 4 };
        let mut data = Vec::new();
        for y in 0..size.1 {
            for x in 0..size.0 {
                data.extend_from_slice(&paint(x, y));
                if !rgb {
                    data.push(255);
                }
            }
        }
        assert_eq!(data.len(), (size.0 * size.1) as usize * channels);
        let mut encoder =
            png::Encoder::new(BufWriter::new(File::create(path).unwrap()), size.0, size.1);
        encoder.set_color(if rgb {
            png::ColorType::Rgb
        } else {
            png::ColorType::Rgba
        });
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header().unwrap();
        writer.write_image_data(&data).unwrap();
        writer.finish().unwrap();
    }

    fn mp4_box(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut out = ((body.len() + 8) as u32).to_be_bytes().to_vec();
        out.extend_from_slice(kind);
        out.extend_from_slice(body);
        out
    }

    /// A minimal MP4 with one video track of `size`.
    fn mp4(size: Size) -> Vec<u8> {
        let mut tkhd = vec![0; 76];
        tkhd.extend_from_slice(&(size.0 << 16).to_be_bytes());
        tkhd.extend_from_slice(&(size.1 << 16).to_be_bytes());
        let trak = mp4_box(b"trak", &mp4_box(b"tkhd", &tkhd));
        let mut out = mp4_box(b"ftyp", b"isom\0\0\x02\0");
        out.extend(mp4_box(b"moov", &trak));
        out.extend(mp4_box(b"mdat", &[1, 2, 3]));
        out
    }

    const CLIPS: &[(&str, Size)] = &[("one", (40, 20)), ("two", (6, 8))];

    fn recordings(dir: &Path) -> std::path::PathBuf {
        let clips = dir.join("recordings");
        fs::create_dir(&clips).unwrap();
        let capture = b"fixture capture manifest";
        fs::write(dir.join("manifest.json"), capture).unwrap();
        let mut hashes = format!("{:x}  ../manifest.json\n", Sha256::digest(capture));
        for (name, size) in CLIPS {
            let bytes = mp4(*size);
            let file = format!("{name}.mp4");
            hashes.push_str(&format!("{:x}  {file}\n", Sha256::digest(&bytes)));
            fs::write(clips.join(file), bytes).unwrap();
        }
        fs::write(clips.join("SHA256SUMS"), hashes).unwrap();
        clips
    }

    #[test]
    #[should_panic(expected = "recordings do not match their capture manifest or recorded bytes")]
    fn recordings_from_another_capture_fail() {
        let dir = tempfile::tempdir().unwrap();
        let clips = recordings(dir.path());
        fs::write(dir.path().join("manifest.json"), "another capture").unwrap();
        verify_recordings(&clips, CLIPS);
    }

    #[test]
    #[should_panic(expected = "recordings do not match their capture manifest or recorded bytes")]
    fn a_replaced_clip_of_the_same_size_fails() {
        let dir = tempfile::tempdir().unwrap();
        let clips = recordings(dir.path());
        let mut bytes = mp4((40, 20));
        *bytes.last_mut().unwrap() = 0;
        fs::write(clips.join("one.mp4"), bytes).unwrap();
        verify_recordings(&clips, CLIPS);
    }

    #[test]
    fn verify_accepts_a_summary_note() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path();
        write_manifest(out, "review", &[]);
        fs::write(out.join("summary.md"), "Review notes").unwrap();
        verify(out, "review", &[]);
    }

    #[test]
    fn recordings_hold_exactly_the_registered_clips_at_their_sizes() {
        let dir = tempfile::tempdir().unwrap();
        let clips = recordings(dir.path());
        verify_recordings(&clips, CLIPS);
        // The registry is the recording script's clip list.
        let names: BTreeSet<_> = RECORDINGS.iter().map(|(name, _)| *name).collect();
        assert_eq!(names.len(), RECORDINGS.len());
        assert!(names.contains("board-crossing") && names.contains("phone-stack"));
    }

    #[test]
    #[should_panic(expected = "recordings differ from the registered clips")]
    fn an_empty_recordings_directory_fails() {
        let dir = tempfile::tempdir().unwrap();
        let clips = dir.path().join("recordings");
        fs::create_dir(&clips).unwrap();
        verify_recordings(&clips, CLIPS);
    }

    #[test]
    #[should_panic(expected = "recordings differ from the registered clips")]
    fn a_missing_clip_fails() {
        let dir = tempfile::tempdir().unwrap();
        let clips = recordings(dir.path());
        fs::remove_file(clips.join("two.mp4")).unwrap();
        verify_recordings(&clips, CLIPS);
    }

    #[test]
    #[should_panic(expected = "recordings differ from the registered clips")]
    fn an_extra_clip_fails() {
        let dir = tempfile::tempdir().unwrap();
        let clips = recordings(dir.path());
        fs::write(clips.join("three.mp4"), mp4((6, 8))).unwrap();
        verify_recordings(&clips, CLIPS);
    }

    #[test]
    #[should_panic(expected = "two.mp4: recorded window size")]
    fn a_clip_of_another_fixture_size_fails() {
        let dir = tempfile::tempdir().unwrap();
        let clips = recordings(dir.path());
        fs::write(clips.join("two.mp4"), mp4((40, 20))).unwrap();
        verify_recordings(&clips, CLIPS);
    }

    #[test]
    #[should_panic(expected = "one.mp4: box past the end")]
    fn a_truncated_clip_fails() {
        let dir = tempfile::tempdir().unwrap();
        let clips = recordings(dir.path());
        let bytes = mp4((40, 20));
        fs::write(clips.join("one.mp4"), &bytes[..bytes.len() - 1]).unwrap();
        verify_recordings(&clips, CLIPS);
    }

    #[test]
    #[should_panic(expected = "one.mp4: not an MP4")]
    fn a_clip_that_is_not_an_mp4_fails() {
        let dir = tempfile::tempdir().unwrap();
        let clips = recordings(dir.path());
        fs::write(clips.join("one.mp4"), mp4_box(b"free", b"")).unwrap();
        verify_recordings(&clips, CLIPS);
    }

    #[test]
    #[should_panic(expected = "hash inventory differs")]
    fn changed_service_image_fails() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path();
        let names = BTreeSet::from(["image.png".to_string()]);
        fs::write(dir.join("image.png"), b"original").unwrap();
        fs::write(
            dir.join("manifest.json"),
            br#"{"images":[{"file":"image.png"}]}"#,
        )
        .unwrap();
        fs::write(dir.join("specimen.json"), b"{}").unwrap();
        let files = ["image.png", "manifest.json", "specimen.json"];
        let hashes: String = files
            .iter()
            .map(|name| {
                format!(
                    "{:x}  {name}\n",
                    Sha256::digest(fs::read(dir.join(name)).unwrap())
                )
            })
            .collect();
        fs::write(dir.join("SHA256SUMS"), hashes).unwrap();
        verify_service(dir, &names);
        fs::write(dir.join("image.png"), b"changed").unwrap();
        verify_service(dir, &names);
    }

    #[test]
    #[should_panic(expected = "comparisons differ from the webview/native pairs")]
    fn missing_comparison_fails() {
        let root = tempfile::tempdir().unwrap();
        let (pairs, web, native, captures) = comparison(root.path());
        fs::remove_file(pairs.join(PAIRED)).unwrap();
        verify_comparisons(&pairs, &web, &native, &captures);
    }

    const PAIRED: &str = "screen-state-4x3-light.png";
    const UNPAIRED: &str = "screen-state-4x3-dark.png";

    /// A webview reference and a native capture of `PAIRED`, a native capture without a
    /// reference, and their comparison as `hstack` makes it.
    fn comparison(
        root: &Path,
    ) -> (
        std::path::PathBuf,
        std::path::PathBuf,
        std::path::PathBuf,
        Vec<String>,
    ) {
        let (web, native) = (root.join(WEBVIEW_REF), root.join("key"));
        let compare = native.join("compare");
        fs::create_dir_all(&web).unwrap();
        fs::create_dir_all(&compare).unwrap();
        let webview = |x: u32, y: u32| [x as u8, y as u8, 7];
        let slint = |x: u32, y: u32| [200, x as u8, y as u8];
        png_file(&web.join(PAIRED), (4, 3), true, webview);
        png_file(&native.join(PAIRED), (4, 3), false, slint);
        png_file(&native.join(UNPAIRED), (4, 3), false, slint);
        png_file(&compare.join(PAIRED), (8, 3), false, |x, y| {
            if x < 4 {
                webview(x, y)
            } else {
                slint(x - 4, y)
            }
        });
        (compare, web, native, vec![PAIRED.into(), UNPAIRED.into()])
    }

    #[test]
    fn comparisons_are_each_reference_beside_its_capture() {
        let dir = tempfile::tempdir().unwrap();
        let (compare, web, native, captures) = comparison(dir.path());
        assert_eq!(verify_comparisons(&compare, &web, &native, &captures), 1);
        fs::write(compare.join(COMPARE_HELPER), "#!/usr/bin/env bash\n").unwrap();
        assert_eq!(verify_comparisons(&compare, &web, &native, &captures), 1);
    }

    #[test]
    #[should_panic(expected = "comparisons differ from the webview/native pairs")]
    fn an_empty_comparison_directory_fails() {
        let dir = tempfile::tempdir().unwrap();
        let (compare, web, native, captures) = comparison(dir.path());
        fs::remove_file(compare.join(PAIRED)).unwrap();
        verify_comparisons(&compare, &web, &native, &captures);
    }

    #[test]
    #[should_panic(expected = "comparisons differ from the webview/native pairs")]
    fn a_comparison_without_a_pair_fails() {
        let dir = tempfile::tempdir().unwrap();
        let (compare, web, native, captures) = comparison(dir.path());
        png_file(&compare.join(UNPAIRED), (8, 3), false, |_, _| [0, 0, 0]);
        verify_comparisons(&compare, &web, &native, &captures);
    }

    #[test]
    #[should_panic(expected = "the right half is not the native capture")]
    fn a_comparison_of_another_capture_fails() {
        let dir = tempfile::tempdir().unwrap();
        let (compare, web, native, captures) = comparison(dir.path());
        png_file(&native.join(PAIRED), (4, 3), false, |_, _| [1, 2, 3]);
        verify_comparisons(&compare, &web, &native, &captures);
    }

    #[test]
    #[should_panic(expected = "the left half is not the webview capture")]
    fn a_comparison_of_another_reference_fails() {
        let dir = tempfile::tempdir().unwrap();
        let (compare, web, native, captures) = comparison(dir.path());
        png_file(&web.join(PAIRED), (4, 3), true, |_, _| [9, 9, 9]);
        verify_comparisons(&compare, &web, &native, &captures);
    }

    #[test]
    #[should_panic(expected = "comparisons without the webview captures")]
    fn comparisons_without_the_webview_captures_fail() {
        let dir = tempfile::tempdir().unwrap();
        let (compare, web, native, captures) = comparison(dir.path());
        fs::remove_dir_all(&web).unwrap();
        verify_comparisons(&compare, &web, &native, &captures);
    }

    #[test]
    #[should_panic(expected = "no capture has a webview reference")]
    fn comparisons_with_no_pair_at_all_fail() {
        let dir = tempfile::tempdir().unwrap();
        let (compare, web, native, _) = comparison(dir.path());
        verify_comparisons(&compare, &web, &native, &[UNPAIRED.into()]);
    }

    #[test]
    #[should_panic(expected = "recordings differ from the registered clips")]
    fn verify_checks_the_recordings_it_finds() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path();
        write_manifest(out, "review", &[]);
        fs::create_dir(out.join("recordings")).unwrap();
        verify(out, "review", &[]);
    }

    #[test]
    #[should_panic(expected = "no capture has a webview reference")]
    fn verify_checks_the_comparisons_it_finds() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("key");
        fs::create_dir_all(dir.path().join(WEBVIEW_REF)).unwrap();
        fs::create_dir(&out).unwrap();
        write_manifest(&out, "review", &[]);
        fs::create_dir(out.join("compare")).unwrap();
        verify(&out, "review", &[]);
    }

    #[cfg(unix)]
    #[test]
    #[should_panic(expected = "is not a regular file")]
    fn verify_rejects_linked_summary() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path();
        write_manifest(out, "review", &[]);
        std::os::unix::fs::symlink("manifest.json", out.join("summary.md")).unwrap();
        verify(out, "review", &[]);
    }

    #[test]
    #[should_panic(expected = "is not a directory")]
    fn verify_rejects_recordings_file() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path();
        write_manifest(out, "review", &[]);
        fs::write(out.join("recordings"), "").unwrap();
        verify(out, "review", &[]);
    }

    #[test]
    #[should_panic(expected = "capture directory differs from the registry")]
    fn verify_rejects_unregistered_files() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path();
        write_manifest(out, "review", &[]);
        fs::write(out.join("extra.png"), "").unwrap();
        verify(out, "review", &[]);
    }
}

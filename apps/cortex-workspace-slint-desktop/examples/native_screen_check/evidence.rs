//! PNG encoding and strict manifest round trip.

use crate::scenarios::Case;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io::{BufReader, BufWriter, Cursor};
use std::path::Path;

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
        .map(|entry| {
            let entry = entry.unwrap();
            assert!(
                entry.file_type().unwrap().is_file(),
                "{:?} is not a regular file",
                entry.path()
            );
            entry.file_name().into_string().unwrap()
        })
        .collect();
    assert_eq!(actual, names, "capture directory differs from the registry");
    json!({ "task_key": task_key, "images": images })
}

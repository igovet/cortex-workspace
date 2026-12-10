//! Licence bookkeeping for the bundled fonts: every font directory carries a licence file next
//! to its TrueType files and is listed in `assets/fonts/README.md`.

use std::fs;
use std::path::Path;

#[test]
fn every_bundled_font_directory_has_a_licence_and_a_readme_entry() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("assets/fonts");
    let readme = fs::read_to_string(root.join("README.md")).expect("assets/fonts/README.md exists");
    let mut families = 0;
    for entry in fs::read_dir(&root).unwrap() {
        let dir = entry.unwrap().path();
        if !dir.is_dir() {
            continue;
        }
        families += 1;
        let name = dir.file_name().unwrap().to_string_lossy().into_owned();
        let files: Vec<String> = fs::read_dir(&dir)
            .unwrap()
            .map(|f| f.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        let fonts: Vec<&String> = files.iter().filter(|f| f.ends_with(".ttf")).collect();
        assert!(!fonts.is_empty(), "{name}: no .ttf file");
        assert!(
            files
                .iter()
                .any(|f| f.starts_with("LICENSE") || f.starts_with("OFL")),
            "{name}: no licence file next to the fonts"
        );
        assert!(
            readme.contains(&format!("`{name}/`")),
            "{name}: not listed in the README table"
        );
        for font in fonts {
            assert!(
                readme.contains(font.as_str()),
                "{name}/{font}: not listed in the README"
            );
        }
    }
    assert_eq!(
        families, 5,
        "Inter, JetBrains Mono, Noto Sans, Noto Serif and Charter"
    );
}

//! A host command in a session with a shared-file proposal scope runs normally. What
//! is proposal-only is the shared file itself: the files of the scope are captured
//! before launch and compared after the process ended. A command that did not touch
//! them is untouched by this guard; one that wrote them is reverted and the change is
//! reported so the worker sends it through `shared_file_coordination` instead.
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

/// Files above this size are not captured; they are not compared.
const CAPTURE_BYTES: u64 = 4 * 1024 * 1024;

#[derive(Debug)]
pub(crate) struct Capture {
    root: PathBuf,
    files: Vec<(String, Option<Vec<u8>>, bool)>,
}

fn resolve(root: &Path, path: &str) -> Option<PathBuf> {
    let relative = Path::new(path);
    if relative.is_absolute()
        || relative
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return None;
    }
    Some(root.join(relative))
}

impl Capture {
    pub(crate) fn take(root: &Path, paths: &[String]) -> Option<Self> {
        if paths.is_empty() {
            return None;
        }
        let files = paths
            .iter()
            .filter_map(|path| {
                let full = resolve(root, path)?;
                match std::fs::metadata(&full) {
                    Ok(m) if m.is_file() && m.len() <= CAPTURE_BYTES => {
                        Some((path.clone(), std::fs::read(&full).ok(), true))
                    }
                    Ok(_) => Some((path.clone(), None, false)),
                    Err(_) => Some((path.clone(), None, true)),
                }
            })
            .collect();
        Some(Self {
            root: root.to_path_buf(),
            files,
        })
    }

    /// Compare after the run. Returns the record to merge into the receipt when a
    /// shared file was written; the original content is restored.
    pub(crate) fn settle(&self) -> Option<Value> {
        let mut reverted = Vec::new();
        let mut unrestorable = Vec::new();
        for (path, before, capturable) in &self.files {
            let Some(full) = resolve(&self.root, path) else {
                continue;
            };
            let now = std::fs::read(&full).ok();
            if !capturable || now == *before {
                continue;
            }
            let restored = match before {
                Some(bytes) => std::fs::write(&full, bytes).is_ok(),
                None => std::fs::remove_file(&full).is_ok(),
            };
            if restored {
                reverted.push(path.clone());
            } else {
                unrestorable.push(path.clone());
            }
        }
        (!reverted.is_empty() || !unrestorable.is_empty()).then(|| {
            json!({"shared_file_write_reverted":reverted,
                "shared_file_write_unrestored":unrestorable,
                "shared_file_write_next":"The command wrote a shared file that is proposal-only. The write was reverted. Send the intended edit with shared_file_coordination (propose_edit); the rest of the command's output stays valid."})
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn untouched_shared_file_passes_and_written_one_is_reverted() {
        let dir = std::env::temp_dir().join(format!("shared-guard-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let ledger = dir.join("run-ledger.json");
        std::fs::write(&ledger, b"original").unwrap();
        let paths = vec!["run-ledger.json".to_owned()];
        let capture = Capture::take(&dir, &paths).unwrap();
        // A build writing elsewhere leaves the shared file alone.
        std::fs::write(dir.join("build.out"), b"x").unwrap();
        assert!(capture.settle().is_none());
        // A command that rewrites the ledger is reverted and reported.
        std::fs::write(&ledger, b"changed").unwrap();
        let record = capture.settle().unwrap();
        assert_eq!(record["shared_file_write_reverted"][0], "run-ledger.json");
        assert_eq!(std::fs::read(&ledger).unwrap(), b"original");
        // A created shared file is removed again.
        std::fs::remove_file(&ledger).unwrap();
        let capture = Capture::take(&dir, &paths).unwrap();
        std::fs::write(&ledger, b"new").unwrap();
        assert!(capture.settle().is_some() && !ledger.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn no_scope_means_no_capture_and_escaping_paths_are_ignored() {
        let dir = std::env::temp_dir();
        assert!(Capture::take(&dir, &[]).is_none());
        let capture = Capture::take(&dir, &["../x".to_owned()]);
        assert!(capture.map_or(true, |c| c.settle().is_none()));
    }
}

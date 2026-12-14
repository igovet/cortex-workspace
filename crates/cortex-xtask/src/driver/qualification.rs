//! Bind each qualification to the exact staged inputs used by the builder.
use super::{sha256_file, verify_build_inputs};
use crate::contract::hex;
use crate::json::{Res, Value};
use crate::proc::chmod;
use sha2::{Digest, Sha256};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;
use std::time::Duration;

pub(super) struct Binding<'a> {
    root: &'a Path,
    digest: String,
    pub(super) evidence: Value,
}

impl Binding<'_> {
    pub(super) fn verify(&self) -> Res<()> {
        if digest(self.root, false)? != self.digest {
            return Err("qualified release inputs changed".into());
        }
        Ok(())
    }
}

// Hash both trees in a stable order. Length-prefixed names distinguish even
// unusual Unix paths. Include empty directories and executable bits.
fn digest(root: &Path, seal: bool) -> Res<String> {
    let mut hash = Sha256::new();
    let mut paths = vec![root.join("source"), root.join("context")];
    while let Some(path) = paths.pop() {
        let meta = fs::symlink_metadata(&path).map_err(|e| e.to_string())?;
        let name = path
            .strip_prefix(root)
            .unwrap()
            .as_os_str()
            .as_encoded_bytes();
        hash.update((name.len() as u64).to_be_bytes());
        hash.update(name);
        let mode = meta.permissions().mode() & 0o7777;
        hash.update(mode.to_be_bytes());
        if meta.is_dir() {
            hash.update(b"d");
            let mut children = fs::read_dir(&path)
                .and_then(|entries| {
                    entries
                        .map(|e| e.map(|entry| entry.path()))
                        .collect::<std::io::Result<Vec<_>>>()
                })
                .map_err(|e| e.to_string())?;
            children.sort();
            paths.extend(children);
        } else if meta.is_file() {
            hash.update(b"f");
            hash.update(sha256_file(&path)?);
        } else {
            return Err("unexpected release input type".into());
        }
        if seal {
            chmod(&path, mode & !0o222)?;
        }
    }
    Ok(hex(&hash.finalize()))
}

// Restore the normalized copy modes even on failure. The container's read-only
// mount is copied with cp -R into a writable work tree for npm and packaging.
struct Seal<'a>(&'a Path);
impl Drop for Seal<'_> {
    fn drop(&mut self) {
        for dir in ["source", "context"] {
            let path = self.0.join(dir);
            if fs::symlink_metadata(&path).is_ok_and(|m| m.is_dir()) {
                let _ = super::readable(&path);
            }
        }
    }
}

fn checked_record(results: &str, stamp: &str, digest: &str) -> Res<String> {
    let mut selectors = std::collections::BTreeSet::new();
    let (checked, trailer) = results
        .rsplit_once("lifecycle complete ")
        .ok_or("incomplete lifecycle receipt")?;
    for line in checked.lines() {
        let (hash, names) = line.split_once("  ").ok_or("invalid lifecycle receipt")?;
        if hash.len() != 64
            || !hash.bytes().all(|b| b.is_ascii_hexdigit())
            || names.is_empty()
            || !selectors.insert(names)
        {
            return Err("invalid or duplicate lifecycle receipt".into());
        }
    }
    if selectors.is_empty()
        || !checked.ends_with('\n')
        || trailer != format!("{}\n", selectors.len())
    {
        return Err("incomplete lifecycle receipt".into());
    }
    Ok(format!("build {stamp}\ninputs {digest}\n{checked}"))
}

// The real service accepts a source runtime only from a Git checkout. Give the
// private snapshot its own empty repository for the gate, never the owner's Git
// metadata. Seal and verify it too, then remove it before the builder can run.
fn with_checkout(root: &Path, gate: impl FnOnce(&Path) -> Res<()>) -> Res<()> {
    let source = root.join("source");
    let git = source.join(".git");
    if git.try_exists().map_err(|e| e.to_string())? || git.is_symlink() {
        return Err("unexpected Git metadata in release snapshot".into());
    }
    crate::proc::run(
        Command::new("/usr/bin/git")
            .env_clear()
            .env("HOME", root)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .current_dir(&source)
            .args(["init", "--quiet", "--template=", "--initial-branch=main"]),
        Duration::from_secs(10),
    )?;
    super::readable(&git)?;
    let seal = Seal(root);
    let checkout_digest = digest(root, true)?;
    gate(&source)?;
    drop(seal);
    if digest(root, false)? != checkout_digest {
        return Err("lifecycle checkout changed during qualification".into());
    }
    fs::remove_dir_all(&git).map_err(|e| e.to_string())
}

pub(super) fn check<'a>(
    root: &'a Path,
    stamp: &str,
    verified: Option<&(Value, String)>,
) -> Res<Binding<'a>> {
    let verified_seal = verified.map(|_| Seal(root));
    let digest = digest(root, verified_seal.is_some())?;
    let source = root.join("source");
    let mut evidence = Value::obj();
    evidence.set("inputs_sha256", Value::str(&digest));
    if let Some((hashes, manifest_hash)) = verified {
        // Never run checkout code here for the sandboxed in-app route.
        verify_build_inputs(&source, &root.join("context"), hashes)?;
        evidence.set("route", Value::str("verified_source"));
        evidence.set("verified_manifest_sha256", Value::str(manifest_hash));
    } else {
        let receipt = root.join("lifecycle.txt");
        with_checkout(root, |checkout| {
            crate::testrun::qualify_snapshot(checkout, &receipt)
        })?;
        let results = fs::read_to_string(receipt).map_err(|e| e.to_string())?;
        let record = checked_record(&results, stamp, &digest)?;
        evidence.set("route", Value::str("frozen_lifecycle"));
        evidence.set(
            "receipt_sha256",
            Value::str(hex(&Sha256::digest(record.as_bytes()))),
        );
        evidence.set("receipt", Value::str(record));
    }
    drop(verified_seal);
    let binding = Binding {
        root,
        digest,
        evidence,
    };
    binding.verify()?;
    Ok(binding)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lifecycle_gate_provides_a_real_checkout_only_while_testing() {
        let temp = crate::proc::TempDir::new("qualified-git-").unwrap();
        let root = temp.0.as_path();
        fs::create_dir(root.join("source")).unwrap();
        fs::create_dir(root.join("context")).unwrap();
        super::super::readable(&root.join("source")).unwrap();
        super::super::readable(&root.join("context")).unwrap();
        let before = digest(root, false).unwrap();
        with_checkout(root, |source| {
            assert!(source.join(".git/HEAD").is_file());
            assert_eq!(
                crate::proc::output(
                    Command::new("/usr/bin/git")
                        .env_clear()
                        .current_dir(source)
                        .args(["rev-parse", "--show-toplevel"])
                )?
                .trim(),
                source.display().to_string()
            );
            assert_eq!(
                fs::metadata(source).unwrap().permissions().mode() & 0o222,
                0
            );
            Ok(())
        })
        .unwrap();
        assert!(!root.join("source/.git").exists());
        assert_eq!(digest(root, false).unwrap(), before);
    }

    #[test]
    fn lifecycle_gate_binds_the_frozen_copy_and_recipe() {
        let temp = crate::proc::TempDir::new("qualified-input-").unwrap();
        let root = temp.0.as_path();
        let source = root.join("source");
        let context = root.join("context");
        fs::create_dir(&source).unwrap();
        fs::create_dir(&context).unwrap();
        let file = source.join("file.rs");
        let recipe = context.join("build.sh");
        fs::write(&file, "first").unwrap();
        fs::write(&recipe, "build").unwrap();
        super::super::readable(&source).unwrap();
        super::super::readable(&context).unwrap();
        let seal = Seal(root);
        let original = digest(root, true).unwrap();
        assert_eq!(fs::metadata(&file).unwrap().permissions().mode() & 0o222, 0);
        drop(seal);
        assert_eq!(digest(root, false).unwrap(), original);
        fs::write(&file, "other").unwrap();
        assert_ne!(digest(root, false).unwrap(), original);
        fs::write(&file, "first").unwrap();
        chmod(&recipe, 0o755).unwrap();
        assert_ne!(digest(root, false).unwrap(), original);
        chmod(&recipe, 0o644).unwrap();
        fs::rename(&recipe, context.join("other")).unwrap();
        assert_ne!(digest(root, false).unwrap(), original);
        std::os::unix::fs::symlink(&file, &recipe).unwrap();
        assert!(digest(root, false).is_err());
    }

    #[test]
    fn lifecycle_gate_rejects_missing_truncated_or_duplicated_receipts() {
        let line = format!("{}  package harness selector\n", "a".repeat(64));
        for invalid in [
            "lifecycle complete 0\n".to_owned(),
            line.clone(),
            format!("{line}lifecycle complete 2\n"),
            format!("{line}{line}lifecycle complete 2\n"),
        ] {
            assert!(checked_record(&invalid, "stamp", "input").is_err());
        }
        let receipt = format!("{line}lifecycle complete 1\n");
        let record = checked_record(&receipt, "stamp", "input").unwrap();
        assert_ne!(record, checked_record(&receipt, "stamp", "other").unwrap());
        assert_ne!(record, checked_record(&receipt, "rerun", "input").unwrap());
    }
}

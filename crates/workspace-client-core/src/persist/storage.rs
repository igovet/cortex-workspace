//! Device-local key/value storage. The app supplies a private directory.
use std::{
    collections::HashMap,
    fs::{self, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};
pub trait Storage {
    fn get(&self, key: &str) -> io::Result<Option<String>>;
    fn set(&mut self, key: &str, value: &str) -> io::Result<()>;
    fn remove(&mut self, key: &str) -> io::Result<()>;
    fn keys(&self) -> io::Result<Vec<String>>;
    /// Replace only when the current value equals the expected value.
    fn compare_set(&mut self, key: &str, expected: Option<&str>, value: &str) -> io::Result<bool>;
}
#[derive(Default)]
pub struct MemoryStorage(pub HashMap<String, String>);
impl Storage for MemoryStorage {
    fn get(&self, k: &str) -> io::Result<Option<String>> {
        Ok(self.0.get(k).cloned())
    }
    fn set(&mut self, k: &str, v: &str) -> io::Result<()> {
        self.0.insert(k.into(), v.into());
        Ok(())
    }
    fn remove(&mut self, k: &str) -> io::Result<()> {
        self.0.remove(k);
        Ok(())
    }
    fn keys(&self) -> io::Result<Vec<String>> {
        Ok(self.0.keys().cloned().collect())
    }
    fn compare_set(&mut self, key: &str, expected: Option<&str>, value: &str) -> io::Result<bool> {
        if self.0.get(key).map(String::as_str) != expected {
            return Ok(false);
        }
        self.0.insert(key.into(), value.into());
        Ok(true)
    }
}
/// Encoded keys are filenames, not paths. Individual writes replace atomically.
pub struct FileStorage {
    root: PathBuf,
}
impl FileStorage {
    pub fn new(root: impl Into<PathBuf>) -> io::Result<Self> {
        let root = root.into();
        private_dir(&root)?;
        Ok(Self { root })
    }
    fn path(&self, key: &str) -> io::Result<PathBuf> {
        if key.is_empty() || key.len() > 4096 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid storage key",
            ));
        }
        let hex = key
            .as_bytes()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>();
        let mut path = self.root.clone();
        for chunk in hex.as_bytes().chunks(200) {
            path.push(std::str::from_utf8(chunk).expect("hex"));
        }
        Ok(path.join("value"))
    }
    pub fn root(&self) -> &Path {
        &self.root
    }
    #[cfg(unix)]
    fn lock(&self) -> io::Result<std::fs::File> {
        use std::os::{fd::AsRawFd, unix::fs::OpenOptionsExt};
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(self.root.join(".lock"))?;
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(file)
    }
    #[cfg(not(unix))]
    fn lock(&self) -> io::Result<std::fs::File> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "file storage lock unavailable",
        ))
    }
    fn write_unlocked(&self, key: &str, value: &str) -> io::Result<()> {
        let dest = self.path(key)?;
        let parent = dest.parent().expect("key parent");
        let mut current = self.root.clone();
        for part in parent
            .strip_prefix(&self.root)
            .expect("owned path")
            .components()
        {
            current.push(part);
            private_dir(&current)?;
        }
        let tmp = self.root.join(format!(
            ".write-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let result = (|| {
            let mut f = opts.open(&tmp)?;
            f.write_all(value.as_bytes())?;
            f.sync_all()?;
            fs::rename(&tmp, &dest)
        })();
        if result.is_err() {
            let _ = fs::remove_file(&tmp);
        }
        result
    }
}
fn private_dir(path: &Path) -> io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(path)?;
    let meta = fs::symlink_metadata(path)?;
    if !meta.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "storage directory is not a directory",
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if meta.permissions().mode() & 0o077 != 0 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "storage directory is not private",
            ));
        }
    }
    Ok(())
}
static NEXT: AtomicU64 = AtomicU64::new(0);
impl Storage for FileStorage {
    fn get(&self, key: &str) -> io::Result<Option<String>> {
        match fs::read_to_string(self.path(key)?) {
            Ok(s) => Ok(Some(s)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }
    fn set(&mut self, key: &str, value: &str) -> io::Result<()> {
        let _lock = self.lock()?;
        self.write_unlocked(key, value)
    }
    fn compare_set(&mut self, key: &str, expected: Option<&str>, value: &str) -> io::Result<bool> {
        let _lock = self.lock()?;
        if self.get(key)?.as_deref() != expected {
            return Ok(false);
        }
        self.write_unlocked(key, value)?;
        Ok(true)
    }
    fn remove(&mut self, key: &str) -> io::Result<()> {
        let _lock = self.lock()?;
        match fs::remove_file(self.path(key)?) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            r => r,
        }
    }
    fn keys(&self) -> io::Result<Vec<String>> {
        fn walk(dir: &Path, hex: &str, out: &mut Vec<String>) -> io::Result<()> {
            for entry in fs::read_dir(dir)? {
                let entry = entry?;
                let kind = entry.file_type()?;
                let name = entry.file_name();
                let Some(name) = name.to_str() else { continue };
                if kind.is_file() && name == "value" {
                    let bytes = (0..hex.len())
                        .step_by(2)
                        .map(|i| u8::from_str_radix(&hex[i..i + 2], 16))
                        .collect::<Result<Vec<_>, _>>();
                    if let Ok(bytes) = bytes {
                        if let Ok(key) = String::from_utf8(bytes) {
                            out.push(key);
                        }
                    }
                } else if kind.is_dir()
                    && !name.is_empty()
                    && name.len() % 2 == 0
                    && name.bytes().all(|b| b.is_ascii_hexdigit())
                    && hex.len() + name.len() <= 8192
                {
                    walk(&entry.path(), &format!("{hex}{name}"), out)?;
                }
            }
            Ok(())
        }
        let mut out = Vec::new();
        walk(&self.root, "", &mut out)?;
        Ok(out)
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    #[test]
    fn concurrent_compare_set_has_one_winner() {
        use std::sync::{Arc, Barrier};
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("private");
        let mut initial = FileStorage::new(&root).unwrap();
        initial.set("version", "base").unwrap();
        let barrier = Arc::new(Barrier::new(3));
        let workers: Vec<_> = ["one", "two"]
            .into_iter()
            .map(|value| {
                let path = root.clone();
                let barrier = barrier.clone();
                std::thread::spawn(move || {
                    let mut storage = FileStorage::new(path).unwrap();
                    barrier.wait();
                    storage.compare_set("version", Some("base"), value).unwrap()
                })
            })
            .collect();
        barrier.wait();
        let wins = workers
            .into_iter()
            .map(|worker| worker.join().unwrap())
            .filter(|won| *won)
            .count();
        assert_eq!(wins, 1);
    }
    #[test]
    fn memory_and_file_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let mut f = FileStorage::new(dir.path().join("private")).unwrap();
        f.set("../draft", "one").unwrap();
        let long = "x".repeat(250);
        f.set(&long, "long").unwrap();
        let keys = f.keys().unwrap();
        assert!(keys.contains(&"../draft".to_string()));
        assert!(keys.contains(&long));
        assert_eq!(f.get("../draft").unwrap().as_deref(), Some("one"));
        let mut other = FileStorage::new(dir.path().join("private")).unwrap();
        assert!(!other
            .compare_set("../draft", Some("stale"), "lost")
            .unwrap());
        assert!(other
            .compare_set("../draft", Some("one"), "changed")
            .unwrap());
        assert_eq!(f.get("../draft").unwrap().as_deref(), Some("changed"));
        f.set("../draft", "two").unwrap();
        assert_eq!(f.get("../draft").unwrap().as_deref(), Some("two"));
        f.remove("../draft").unwrap();
        assert_eq!(f.get("../draft").unwrap(), None);
        assert!(f.set("", "x").is_err());
        let mut m = MemoryStorage::default();
        m.set("k", "v").unwrap();
        assert_eq!(m.get("k").unwrap().as_deref(), Some("v"));
    }
}

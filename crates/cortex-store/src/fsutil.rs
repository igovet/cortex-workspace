//! Low-level file helpers: atomic writes, JSONL append, flock locks, safe file names.
use sha2::{Digest, Sha256};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static COUNTER: AtomicU64 = AtomicU64::new(0);

pub fn sha256_hex(s: &str) -> String {
    hex::encode(Sha256::digest(s.as_bytes()))
}

/// write-temp + fsync + rename (+ fsync of the parent directory).
pub fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let dir = path.parent().ok_or_else(|| io::Error::other("path has no parent"))?;
    fs::create_dir_all(dir)?;
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("file");
    let tmp = dir.join(format!(".{name}.tmp-{}-{}", std::process::id(), COUNTER.fetch_add(1, Ordering::Relaxed)));
    let res = (|| {
        let mut f = File::create(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        fs::rename(&tmp, path)
    })();
    if res.is_err() {
        let _ = fs::remove_file(&tmp);
        return res;
    }
    if let Ok(d) = File::open(dir) {
        let _ = d.sync_all();
    }
    Ok(())
}

pub fn write_json<T: serde::Serialize>(path: &Path, v: &T) -> io::Result<()> {
    let mut b = serde_json::to_vec_pretty(v).map_err(io::Error::other)?;
    b.push(b'\n');
    write_atomic(path, &b)
}

/// Append one line (adds the trailing newline) with a single write.
pub fn append_line(path: &Path, line: &str) -> io::Result<()> {
    if let Some(d) = path.parent() {
        fs::create_dir_all(d)?;
    }
    let mut f = OpenOptions::new().create(true).append(true).open(path)?;
    let mut buf = Vec::with_capacity(line.len() + 1);
    buf.extend_from_slice(line.as_bytes());
    buf.push(b'\n');
    f.write_all(&buf)
}

/// Exclusive flock on `<dir>/.lock` for the duration of `f`. Do not nest on the same dir.
pub fn with_lock<T>(dir: &Path, f: impl FnOnce() -> T) -> io::Result<T> {
    fs::create_dir_all(dir)?;
    let file = OpenOptions::new().create(true).truncate(false).write(true).open(dir.join(".lock"))?;
    // SAFETY: valid fd owned by `file`, which outlives the call.
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let out = f();
    // SAFETY: as above; the lock is also released when `file` is dropped.
    unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_UN) };
    Ok(out)
}

/// File-name-safe form of arbitrary text; a hash suffix keeps different inputs distinct.
pub fn safe_name(s: &str) -> String {
    let clean: String = s.chars().map(|c| if c.is_ascii_alphanumeric() || c == '_' || c == '-' { c } else { '_' }).collect();
    let clean: String = clean.chars().take(80).collect();
    if clean == s && !s.is_empty() {
        clean
    } else {
        format!("{clean}-{}", &sha256_hex(s)[..8])
    }
}

pub fn slug(name: &str) -> String {
    let mut out = String::new();
    for c in name.to_lowercase().chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c);
        } else if !out.ends_with('-') {
            out.push('-');
        }
    }
    let t: String = out.trim_matches('-').chars().take(40).collect();
    let t = t.trim_matches('-').to_string();
    if t.is_empty() {
        "project".into()
    } else {
        t
    }
}

pub fn list_files(dir: &Path, ext: &str) -> io::Result<Vec<PathBuf>> {
    let mut v = vec![];
    match fs::read_dir(dir) {
        Ok(rd) => {
            for e in rd {
                let p = e?.path();
                if p.is_file() && p.extension().is_some_and(|x| x == ext) && !p.file_name().is_some_and(|n| n.to_string_lossy().starts_with('.')) {
                    v.push(p);
                }
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    v.sort();
    Ok(v)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn atomic_write_replaces_and_leaves_no_temp() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("a/b.json");
        write_atomic(&p, b"one").unwrap();
        write_atomic(&p, b"two").unwrap();
        assert_eq!(fs::read(&p).unwrap(), b"two");
        let names: Vec<_> = fs::read_dir(p.parent().unwrap()).unwrap().map(|e| e.unwrap().file_name()).collect();
        assert_eq!(names.len(), 1);
    }
    #[test]
    fn append_lines() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("x.jsonl");
        append_line(&p, "a").unwrap();
        append_line(&p, "b").unwrap();
        assert_eq!(fs::read_to_string(&p).unwrap(), "a\nb\n");
    }
    #[test]
    fn lock_serialises_threads() {
        let d = tempfile::tempdir().unwrap();
        let counter = d.path().join("n");
        fs::write(&counter, "0").unwrap();
        let handles: Vec<_> = (0..8)
            .map(|_| {
                let (dir, c) = (d.path().to_path_buf(), counter.clone());
                std::thread::spawn(move || {
                    for _ in 0..25 {
                        with_lock(&dir, || {
                            let n: u32 = fs::read_to_string(&c).unwrap().parse().unwrap();
                            fs::write(&c, (n + 1).to_string()).unwrap();
                        })
                        .unwrap();
                    }
                })
            })
            .collect();
        handles.into_iter().for_each(|h| h.join().unwrap());
        assert_eq!(fs::read_to_string(&counter).unwrap(), "200");
    }
    #[test]
    fn names() {
        assert_eq!(safe_name("abc_1-x"), "abc_1-x");
        let w = safe_name("../weird key/..");
        assert!(!w.contains('/') && !w.contains('.') && w != safe_name("../weird key/.."[1..].as_ref()));
        assert_eq!(slug("My Cool App!"), "my-cool-app");
        assert_eq!(slug("!!!"), "project");
        assert_eq!(sha256_hex("abc").len(), 64);
    }
}

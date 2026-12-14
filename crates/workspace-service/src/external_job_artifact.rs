//! Bounded observations of status artifacts produced outside Cortex.
use crate::{native_engine_policy, native_project};
use cortex_core::lifecycle::waits::external_job_watch;
use cortex_core::CoreError;
use cortex_engine::permission::PathClass;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{
    fs::{File, Metadata},
    io::{self, Read, Seek, SeekFrom},
    os::{fd::AsRawFd, unix::fs::MetadataExt},
    path::Path,
    time::Instant,
};

const BYTES: u64 = 64 * 1024;

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Observation {
    Pending(&'static str),
    Running,
    Success,
    Failure,
    Error(&'static str),
}
use Observation::{Error, Failure, Pending, Running, Success};

pub(super) fn valid_path(path: &str) -> bool {
    (path.ends_with(".json") || path.ends_with(".jsonl"))
        && !path.chars().any(char::is_control)
        && native_project::safe(path).is_ok()
        && !path.split('/').any(|part| part == ".git")
        && !native_engine_policy::project_private(Path::new(path))
        && !native_engine_policy::credential_file(path)
        && !path.split('/').any(native_engine_policy::credential_file)
}

fn entry_error(error: CoreError) -> Observation {
    match error {
        CoreError::Io(e) if e.kind() == io::ErrorKind::NotFound => {
            Pending("external_job_artifact_missing")
        }
        CoreError::Refused("symlink_refused" | "project_mount_alias_refused") => {
            Error("external_job_artifact_unsafe")
        }
        _ => Error("external_job_artifact_unavailable"),
    }
}

fn same_file(a: &Metadata, b: &Metadata) -> bool {
    b.is_file()
        && b.nlink() == 1
        && (
            a.dev(),
            a.ino(),
            a.len(),
            a.mtime(),
            a.mtime_nsec(),
            a.ctime(),
            a.ctime_nsec(),
        ) == (
            b.dev(),
            b.ino(),
            b.len(),
            b.mtime(),
            b.mtime_nsec(),
            b.ctime(),
            b.ctime_nsec(),
        )
}

fn modified_ms(metadata: &Metadata) -> i64 {
    metadata
        .mtime()
        .saturating_mul(1_000)
        .saturating_add(metadata.mtime_nsec() / 1_000_000)
}

/// Hash the exact prefix preceding the already-read tail. Neither an append
/// nor a replacement can extend this read beyond the pinned snapshot.
fn fingerprint(
    file: &mut File,
    mut prefix: u64,
    tail: &[u8],
    until: Instant,
) -> Result<String, Observation> {
    let mut hash = Sha256::new();
    if prefix > 0 {
        file.rewind().map_err(|e| entry_error(e.into()))?;
        let mut buffer = [0; 32 * 1024];
        while prefix > 0 {
            if Instant::now() >= until {
                return Err(Error("external_job_probe_unavailable"));
            }
            let size = prefix.min(buffer.len() as u64) as usize;
            let n = file
                .read(&mut buffer[..size])
                .map_err(|e| entry_error(e.into()))?;
            if n == 0 {
                return Err(Pending("external_job_artifact_changed"));
            }
            hash.update(&buffer[..n]);
            prefix -= n as u64;
        }
    }
    hash.update(tail);
    Ok(format!("{:x}", hash.finalize()))
}

/// Interpret only the bounded tail. A private checkout also needs the
/// fingerprint of the entire file from the same pinned descriptor.
fn snapshot(
    root: &Path,
    path: &str,
    run_id: &str,
    bind_until: Option<Instant>,
) -> Result<(Observation, i64, Option<(u32, String)>), Observation> {
    let jsonl = path.ends_with(".jsonl");
    let folder = native_project::open_project_root(root).map_err(entry_error)?;
    let folder_stat = folder.metadata().map_err(|e| entry_error(e.into()))?;
    // Inspect the inode before acquiring a readable descriptor. Never open an
    // entry by name for I/O after testing its type or link count.
    let pinned = native_project::openat(&folder, path, libc::O_PATH).map_err(entry_error)?;
    let before = pinned.metadata().map_err(|e| entry_error(e.into()))?;
    if !before.is_file() || before.nlink() != 1 {
        return Err(Error("external_job_artifact_unsafe"));
    }
    let length = before.len();
    let clipped = length > BYTES;
    if clipped && !jsonl {
        return Err(Error("external_job_artifact_too_large"));
    }
    let start = length.saturating_sub(BYTES + 1);
    let mut file = File::open(format!("/proc/self/fd/{}", pinned.as_raw_fd()))
        .map_err(|e| entry_error(e.into()))?;
    let unchanged = || -> bool {
        let Ok(live) = native_project::open_project_root(root) else {
            return false;
        };
        let Ok(live_stat) = live.metadata() else {
            return false;
        };
        if (live_stat.dev(), live_stat.ino()) != (folder_stat.dev(), folder_stat.ino()) {
            return false;
        }
        native_project::openat(&live, path, libc::O_PATH)
            .and_then(|entry| Ok(entry.metadata()?))
            .is_ok_and(|now| same_file(&before, &now))
    };
    if !file.metadata().is_ok_and(|now| same_file(&before, &now)) || !unchanged() {
        return Err(Pending("external_job_artifact_changed"));
    }
    file.seek(SeekFrom::Start(start))
        .map_err(|e| entry_error(e.into()))?;
    let mut bytes = Vec::new();
    (&file)
        .take(length - start)
        .read_to_end(&mut bytes)
        .map_err(|e| entry_error(e.into()))?;
    if bytes.len() as u64 != length - start {
        return Err(Pending("external_job_artifact_changed"));
    }
    let (outcome, recorded) = interpret_timed(&bytes, jsonl, clipped, run_id);
    let version = match bind_until {
        Some(until) if matches!(outcome, Running | Success | Failure) => Some((
            before.mode() & 0o7777,
            fingerprint(&mut file, start, &bytes, until)?,
        )),
        _ => None,
    };
    if !file.metadata().is_ok_and(|now| same_file(&before, &now)) || !unchanged() {
        return Err(Pending("external_job_artifact_changed"));
    }
    Ok((
        outcome,
        recorded.unwrap_or_else(|| modified_ms(&before)),
        version,
    ))
}

#[derive(Deserialize)]
struct Event {
    run_id: String,
    status: Option<serde_json::Value>,
    #[serde(flatten)]
    rest: serde_json::Map<String, serde_json::Value>,
}

/// The record's own time in epoch milliseconds, if it carries one: an RFC 3339 string
/// or epoch seconds/milliseconds under a common timestamp field.
fn record_ms(event: &Event) -> Option<i64> {
    [
        "ts",
        "timestamp",
        "time",
        "updated_at",
        "observed_at",
        "observed_utc",
        "at",
    ]
    .iter()
    .filter_map(|name| event.rest.get(*name))
    .find_map(external_job_watch::record_time_ms)
}

fn matched(event: &Event, run_id: &str) -> Option<Observation> {
    if event.run_id != run_id {
        return None;
    }
    Some(
        match event.status.as_ref().and_then(serde_json::Value::as_str) {
            Some("running") => Running,
            Some("success") => Success,
            Some("failure") => Failure,
            _ => Error("external_job_artifact_status_invalid"),
        },
    )
}

fn first_token(bytes: &[u8]) -> Option<u8> {
    bytes
        .iter()
        .copied()
        .find(|byte| !matches!(byte, b' ' | b'\t' | b'\r' | b'\n'))
}

/// The observation and the matched record's own time, if any.
fn interpret_timed(
    bytes: &[u8],
    jsonl: bool,
    clipped: bool,
    run_id: &str,
) -> (Observation, Option<i64>) {
    let untimed = |o: Observation| (o, None);
    if !jsonl {
        if first_token(bytes).is_some_and(|byte| byte != b'{') {
            return untimed(Error("external_job_artifact_invalid"));
        }
        return match serde_json::from_slice::<Event>(bytes) {
            Ok(event) => match matched(&event, run_id) {
                Some(outcome) => (outcome, record_ms(&event)),
                None => untimed(Pending("external_job_artifact_run_not_observed")),
            },
            Err(error) if error.is_eof() => untimed(Pending("external_job_artifact_partial")),
            Err(_) => untimed(Error("external_job_artifact_invalid")),
        };
    }
    // An unfinished newest record could belong to this run. Do not reuse an
    // earlier terminal record while that outcome is ambiguous.
    if !bytes.ends_with(b"\n") {
        return untimed(Pending("external_job_artifact_partial"));
    }
    let bytes = if clipped {
        // The additional byte lets us establish whether the retained tail
        // begins on a record boundary. Otherwise discard the cut record.
        let Some(index) = bytes.iter().position(|byte| *byte == b'\n') else {
            return untimed(Pending("external_job_artifact_tail_incomplete"));
        };
        &bytes[index + 1..]
    } else {
        bytes
    };
    for line in bytes.rsplit(|byte| *byte == b'\n') {
        match first_token(line) {
            None => continue,
            Some(b'{') => {}
            Some(_) => return untimed(Error("external_job_artifact_invalid")),
        }
        match serde_json::from_slice::<Event>(line) {
            Ok(event) => {
                if let Some(outcome) = matched(&event, run_id) {
                    return (outcome, record_ms(&event));
                }
            }
            Err(_) => return untimed(Error("external_job_artifact_invalid")),
        }
    }
    untimed(Pending(if clipped {
        "external_job_artifact_tail_incomplete"
    } else {
        "external_job_artifact_run_not_observed"
    }))
}

pub(super) fn observe(root: &Path, path: &str, run_id: &str) -> Observation {
    observe_timed(root, path, run_id, None).0
}

/// [`observe`] with the time of the status source's newest record in epoch
/// milliseconds: the matched record's own timestamp when it carries one, otherwise
/// the file's modification time. `None` when no file was read.
/// Only a complete, matching status snapshot can advance checkout custody.
pub(super) fn observe_timed(
    root: &Path,
    path: &str,
    run_id: &str,
    bind_until: Option<Instant>,
) -> (Observation, Option<i64>, Option<(u32, String)>) {
    if !valid_path(path)
        || native_engine_policy::path_class(root, &root.join(path)) != PathClass::Ordinary
    {
        return (Error("external_job_artifact_unsafe"), None, None);
    }
    match snapshot(root, path, run_id, bind_until) {
        Ok((outcome, source, file)) => (outcome, Some(source), file),
        Err(outcome) => (outcome, None, None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, os::unix::fs::symlink, path::PathBuf};

    struct Fixture(PathBuf);
    impl Fixture {
        fn new() -> Self {
            let root = std::env::temp_dir().join(format!(
                "external-job-observation-{}",
                crate::native_effects::identity().unwrap()
            ));
            fs::create_dir(&root).unwrap();
            Self(root.canonicalize().unwrap())
        }
        fn write(&self, name: &str, data: impl AsRef<[u8]>) {
            fs::write(self.0.join(name), data).unwrap();
        }
        fn observe(&self, path: &str) -> Observation {
            observe(&self.0, path, "run-1")
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn isolated_watch_fingerprint_requires_a_complete_matching_snapshot() {
        let fixture = Fixture::new();
        let path = "status.jsonl";
        let body = concat!(r#"{"run_id":"run-1","status":"success"}"#, "\n");
        fixture.write(path, body);
        let until = Some(Instant::now() + std::time::Duration::from_secs(3));
        let (state, _, file) = observe_timed(&fixture.0, path, "run-1", until);
        assert_eq!(state, Success);
        let mode = fs::metadata(fixture.0.join(path)).unwrap().mode() & 0o7777;
        assert_eq!(
            file,
            Some((mode, format!("{:x}", Sha256::digest(body.as_bytes()))))
        );
        assert!(observe_timed(&fixture.0, path, "run-2", until).2.is_none());
    }

    #[test]
    fn isolated_watch_hashes_the_entire_growing_jsonl_for_a_matching_tail() {
        use std::io::Write;
        let fixture = Fixture::new();
        let path = "status.jsonl";
        let running = concat!(r#"{"run_id":"run-1","status":"running"}"#, "\n");
        let done = concat!(r#"{"run_id":"run-1","status":"success"}"#, "\n");
        let prefix = running.repeat(3 * BYTES as usize / running.len() + 1);
        fixture.write(path, &prefix);
        let until = Some(Instant::now() + std::time::Duration::from_secs(3));
        let mode = fs::metadata(fixture.0.join(path)).unwrap().mode() & 0o7777;
        let (state, _, file) = observe_timed(&fixture.0, path, "run-1", until);
        assert_eq!(state, Running);
        assert_eq!(
            file,
            Some((mode, format!("{:x}", Sha256::digest(prefix.as_bytes()))))
        );
        fs::OpenOptions::new()
            .append(true)
            .open(fixture.0.join(path))
            .unwrap()
            .write_all(done.as_bytes())
            .unwrap();
        let (state, _, file) = observe_timed(&fixture.0, path, "run-1", until);
        assert_eq!(state, Success);
        let expected = Sha256::digest(format!("{prefix}{done}").as_bytes());
        assert_eq!(file, Some((mode, format!("{expected:x}"))));
        assert!(observe_timed(&fixture.0, path, "run-2", until).2.is_none());
        assert_eq!(
            observe_timed(&fixture.0, path, "run-1", Some(Instant::now())),
            (Error("external_job_probe_unavailable"), None, None)
        );
    }

    #[test]
    fn an_aggregate_progress_snapshot_does_not_bind_an_external_run() {
        let fixture = Fixture::new();
        let path = "observations.jsonl";
        fixture.write(path, concat!(
            r#"{"observed_utc":"2026-01-01T00:00:00Z","runs":[{"id":"run-1","status":"running"}],"terminal":false}"#,
            "\n",
        ));
        assert_eq!(
            fixture.observe(path),
            Error("external_job_artifact_invalid")
        );
        fixture.write(
            path,
            concat!(r#"{"run_id":"run-1","status":"running"}"#, "\n"),
        );
        assert_eq!(fixture.observe(path), Running);
        fixture.write(
            path,
            concat!(
                r#"{"run_id":"run-1","status":"running"}"#,
                "\n",
                r#"{"run_id":"run-10","status":"success"}"#,
                "\n",
                r#"{"run_id":"run-1","status":"success"}"#,
                "\n",
            ),
        );
        assert_eq!(fixture.observe(path), Success);
    }

    #[test]
    fn object_requires_exact_identity_status_and_complete_bounded_json() {
        let fixture = Fixture::new();
        let path = "status.json";
        assert_eq!(
            fixture.observe(path),
            Pending("external_job_artifact_missing")
        );
        for (body, expected) in [
            (r#"{"run_id":"run-1","status":"running"}"#, Running),
            (
                r#"{"run_id":"run-1","status":"success","message":"ignored"}"#,
                Success,
            ),
            (r#"{"run_id":"run-1","status":"failure"}"#, Failure),
            (
                r#"{"run_id":"run-10","status":"success"}"#,
                Pending("external_job_artifact_run_not_observed"),
            ),
            (
                r#"{"run_id":"run-1","status":"Success"}"#,
                Error("external_job_artifact_status_invalid"),
            ),
            (
                r#"{"run_id":"run-1","status":"success"#,
                Pending("external_job_artifact_partial"),
            ),
            (
                r#"{"run_id":"run-1","status":"failure","status":"success"}"#,
                Error("external_job_artifact_invalid"),
            ),
            (
                r#"["run-1","success"]"#,
                Error("external_job_artifact_invalid"),
            ),
        ] {
            fixture.write(path, body);
            assert_eq!(fixture.observe(path), expected);
        }
        fixture.write(path, vec![b' '; BYTES as usize + 1]);
        assert_eq!(
            fixture.observe(path),
            Error("external_job_artifact_too_large")
        );
    }

    #[test]
    fn jsonl_observes_latest_matching_complete_event_inside_tail() {
        let fixture = Fixture::new();
        let path = "events.jsonl";
        let known = "{\"run_id\":\"run-1\",\"status\":\"success\"}\n";
        let unrelated = "{\"run_id\":\"run-2\",\"status\":\"failure\"}\r\n";
        let newest = "{\"run_id\":\"run-1\",\"status\":\"failure\"}\n";
        fixture.write(path, format!("{known}{newest}{unrelated}"));
        assert_eq!(fixture.observe(path), Failure);
        fixture.write(path, format!("{known}{}", newest.trim_end()));
        assert_eq!(
            fixture.observe(path),
            Pending("external_job_artifact_partial")
        );
        fixture.write(path, format!("{known}{{bad}}\n"));
        assert_eq!(
            fixture.observe(path),
            Error("external_job_artifact_invalid")
        );
        let old_tail = unrelated.repeat(BYTES as usize / unrelated.len() + 3);
        fixture.write(path, format!("{known}{old_tail}"));
        assert_eq!(
            fixture.observe(path),
            Pending("external_job_artifact_tail_incomplete")
        );
        fixture.write(path, format!("{old_tail}{known}{unrelated}"));
        assert_eq!(fixture.observe(path), Success);
    }

    #[test]
    fn observer_refuses_protected_link_and_nonregular_entries() {
        let fixture = Fixture::new();
        let outside = Fixture::new();
        let private = Error("external_job_artifact_unsafe");
        let good = r#"{"run_id":"run-1","status":"success"}"#;
        outside.write("status.json", good);
        symlink(
            outside.0.join("status.json"),
            fixture.0.join("symlink.json"),
        )
        .unwrap();
        symlink(&outside.0, fixture.0.join("parent")).unwrap();
        fs::hard_link(outside.0.join("status.json"), fixture.0.join("hard.json")).unwrap();
        fs::create_dir(fixture.0.join("directory.json")).unwrap();
        fixture.write(".env.json", good);
        fixture.write("credentials.json", good);
        for path in [
            "symlink.json",
            "parent/status.json",
            "hard.json",
            "directory.json",
            ".env.json",
            "credentials.json",
            ".cortex/status.json",
            "../status.json",
            "/tmp/status.json",
        ] {
            assert_eq!(fixture.observe(path), private, "{path}");
        }
    }
}

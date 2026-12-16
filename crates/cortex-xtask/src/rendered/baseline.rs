//! Opt-in measurement scope: the first X11 lifecycle window of a disposable run.

use super::journey::{outcome_pairs, J};
use super::session::{outcome, stop, Stack};
use crate::installed::util::*;
use crate::json::{canonical, parse, Res, Value};
use std::io::{Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

pub(super) const SCRIPT: &str = include_str!("baseline.mjs");
pub(super) const FRAME: &str = include_str!("baseline-frame.c");
const PEER_HOOK: &str = include_str!("peer-timing.c");

pub(super) fn compile_peer_hook(directory: &Path, uid: u32, gid: u32) -> Res<()> {
    write(&directory.join("peer-timing.c"), PEER_HOOK)?;
    write(&directory.join("baseline-frame.c"), FRAME)?;
    let done = capture(
        Command::new("docker")
            .args([
                "run",
                "--rm",
                "--pull=never",
                "--network=none",
                "--cap-drop=ALL",
                "--user",
            ])
            .arg(format!("{uid}:{gid}"))
            .arg("--mount")
            .arg(format!(
                "type=bind,source={},target=/out",
                directory.display()
            ))
            .args([
                "--entrypoint",
                "/bin/sh",
                super::BUILDER,
                "-ec",
                "cc -shared -fPIC -O2 -Wall -Wextra -Werror -o /out/peer-timing.so /out/peer-timing.c -ldl && cc -O2 -Wall -Wextra -Werror -o /out/baseline-frame /out/baseline-frame.c -lX11",
            ]),
        std::time::Duration::from_secs(60),
    )?;
    require(
        done.code == 0,
        &format!("compile peer timing hook: {}", tail(&done.stderr)),
    )
}

pub(super) fn timed_peer(scratch: &Path, checkout: &Path, peer: &Path) -> Res<PathBuf> {
    let hook = Path::new("/harness/peer-timing.so");
    require(
        hook.is_file() && peer == Path::new("/artifacts/native-fake-engine"),
        "peer timing needs the private container and mounted fixture artifacts",
    )?;
    for name in [".cortex", ".cortex-dev"] {
        match std::fs::read_dir(checkout.join(name)) {
            Ok(mut entries) => require(
                entries.next().is_none(),
                "peer timing checkout store mask is not empty",
            )?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
            Err(e) => return Err(format!("peer timing checkout store mask: {e}")),
        }
    }
    // Every non-loopback network interface is excluded in the private container.
    let interfaces = std::fs::read_dir("/sys/class/net").map_err(|e| e.to_string())?;
    let interfaces = interfaces
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| e.to_string())?;
    require(
        interfaces.len() == 1 && interfaces[0].file_name() == "lo",
        "peer timing requires a loopback-only network namespace",
    )?;
    let trace = scratch.join("peer.trace");
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(scratch.join("sqlite.trace"))
        .map_err(|e| e.to_string())?;
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&trace)
        .map_err(|e| e.to_string())?;
    let wrapper = scratch.join("timed-peer");
    write(
        &wrapper,
        "#!/bin/sh\nCORTEX_FIXTURE_PEER_TRACE=\"${0%/*}/peer.trace\" LD_PRELOAD=/harness/peer-timing.so exec /artifacts/native-fake-engine \"$@\"\n",
    )?;
    chmod(&wrapper, 0o700)?;
    Ok(wrapper)
}

pub(super) struct Authority {
    pub seed: PathBuf,
    path: PathBuf,
    cookie: String,
}

impl Authority {
    pub fn new(scratch: &Path) -> Res<Self> {
        let mut cookie = [0u8; 16];
        std::fs::File::open("/dev/urandom")
            .and_then(|mut random| random.read_exact(&mut cookie))
            .map_err(|e| format!("X11 cookie: {e}"))?;
        let authority = Self {
            seed: scratch.join("seed.auth"),
            path: scratch.join("client.auth"),
            cookie: cookie.iter().map(|byte| format!("{byte:02x}")).collect(),
        };
        authority.record(&authority.seed, ":0")?;
        Ok(authority)
    }

    fn record(&self, file: &Path, display: &str) -> Res<()> {
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(file)
            .map_err(|e| e.to_string())?;
        let mut child = Command::new("xauth")
            .arg("-q")
            .arg("-f")
            .arg(file)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("xauth: {e}"))?;
        let written = writeln!(
            child.stdin.take().unwrap(),
            "add {display} MIT-MAGIC-COOKIE-1 {}",
            self.cookie
        );
        let status = child.wait().map_err(|e| format!("xauth: {e}"))?;
        written.map_err(|e| format!("xauth input: {e}"))?;
        require(
            status.success(),
            "xauth could not write private authorization",
        )?;
        require(
            file.metadata().map_err(|e| e.to_string())?.len() > 0,
            "private Xauthority is empty",
        )
    }

    pub fn client(self, display: &str) -> Res<PathBuf> {
        require(
            display
                .strip_prefix(':')
                .is_some_and(|d| !d.is_empty() && d.bytes().all(|b| b.is_ascii_digit())),
            "private Xvfb returned an invalid display",
        )?;
        self.record(&self.path, display)?;
        Ok(self.path)
    }
}

pub(super) fn verify_authority(scratch: &Path) -> Res<()> {
    let empty = scratch.join("no-cookie");
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&empty)
        .map_err(|e| e.to_string())?;
    let rejected = capture(
        Command::new("xdpyinfo").env("XAUTHORITY", empty),
        std::time::Duration::from_secs(10),
    )?;
    run_ok(&["xdpyinfo"])?;
    require(
        rejected.code == 1 && rejected.stdout.is_empty(),
        &format!(
            "private Xvfb no-cookie probe expected exit 1; observed {}",
            rejected.code
        ),
    )
}

pub(super) struct Observer {
    pub runtime: PathBuf,
    directory: PathBuf,
    child: Option<Child>,
}

impl Observer {
    pub fn start(st: &Stack) -> Res<Self> {
        let short = st.scratch.join("observed");
        let runtime = short.join("run");
        let endpoint = runtime.join(st.ns("runtime_namespace"));
        std::fs::create_dir_all(&endpoint).map_err(|e| e.to_string())?;
        for path in [&short, &runtime, &endpoint] {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
                .map_err(|e| e.to_string())?;
        }
        let script = short.join("baseline.mjs");
        write(&script, SCRIPT)?;
        let mut command = Command::new("node");
        command
            .arg(script)
            .arg(&short)
            .arg(st.socket())
            .arg(endpoint.join("service.sock"));
        if st.peer_timing {
            command
                .arg(st.scratch.join("peer.trace"))
                .arg(st.scratch.join("sqlite.trace"));
            if let Some(arm) = &st.history_delivery {
                command.arg(arm);
            }
        }
        let child = command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0)
            .spawn()
            .map_err(|e| format!("start rendered observer: {e}"))?;
        let mut observer = Self {
            runtime,
            directory: short,
            child: Some(child),
        };
        observer.wait("ready", 15)?;
        Ok(observer)
    }

    pub fn diagnostic(&self) -> Option<String> {
        read_to_string(&self.directory.join("failure")).ok()
    }

    fn wait(&mut self, name: &str, seconds: u64) -> Res<()> {
        wait_secs(&format!("rendered observer {name}"), seconds, || {
            let failure = self.directory.join("failure");
            if failure.is_file() {
                return Err(format!("rendered observer: {}", read_to_string(&failure)?));
            }
            if self
                .child
                .as_mut()
                .unwrap()
                .try_wait()
                .map_err(|e| e.to_string())?
                .is_some()
            {
                return Err("rendered observer exited before delivery".into());
            }
            Ok(self.directory.join(name).is_file())
        })
    }

    fn signal(&self, name: &str, contents: &str) -> Res<()> {
        let pending = self.directory.join(format!("{name}.pending"));
        write(&pending, contents)?;
        std::fs::rename(pending, self.directory.join(name)).map_err(|e| e.to_string())
    }
}

impl Drop for Observer {
    fn drop(&mut self) {
        stop(&mut self.child);
    }
}

pub(super) fn begin(j: &mut J) -> Res<()> {
    if j.st.observer.is_none() {
        return Ok(());
    }
    let window = j.st.window_id()?;
    let route = j.path()?;
    let task = route
        .rsplit('/')
        .next()
        .filter(|id| id.starts_with("wt_"))
        .ok_or("missing baseline task identity")?;
    let observer = j.st.observer.as_mut().unwrap();
    observer.signal(
        "begin",
        &line(&obj(vec![("window", s(window)), ("taskId", s(task))])),
    )?;
    observer.wait("started", 15)
}

/// The comparison can use an older archive with a checkout-local format-12 store.
/// A relocation marker must still pass the installed harness's full binding checks.
pub(super) fn fixture_store(j: &J, project: &Path) -> Res<PathBuf> {
    let project = project
        .canonicalize()
        .map_err(|_| "fixture project unavailable")?;
    require(
        project.starts_with(&j.home) && project != j.home,
        "store project is outside the disposable home",
    )?;
    let anchor = j.channel.store_anchor(&project);
    let metadata = anchor
        .symlink_metadata()
        .map_err(|_| "fixture store file missing")?;
    require(
        metadata.is_file()
            && metadata.uid()
                == project
                    .metadata()
                    .map_err(|_| "fixture project unavailable")?
                    .uid()
            && metadata.nlink() == 1
            && metadata.mode() & 0o077 == 0
            && anchor.canonicalize().ok().as_deref() == Some(anchor.as_path()),
        "fixture store file is unsafe",
    )?;
    use crate::installed::native::query;
    match query(&anchor, "PRAGMA application_id; PRAGMA user_version;")?.as_str() {
        "1129467218\n12001" => j.channel.store_db(&j.home, &project),
        "1129467218\n12" | "1129467218\n13" | "1129467218\n14" => {
            require(
                matches!(j.channel.store_destination(&j.home, &project).join("cortex.sqlite3").symlink_metadata(),
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound),
                "checkout-local fixture has a competing relocated store",
            )?;
            require(
                query(&anchor, "SELECT project_root FROM workspace_projects;")?
                    == project.to_string_lossy(),
                "checkout-local store does not name the fixture project",
            )?;
            Ok(anchor)
        }
        _ => Err("wrong project-store format for the baseline fixture".into()),
    }
}

const PEER_TEXT: &str = "Post-question coordinator text";
const HISTORY_PREFIX: &str = "cortex-history-v1:";
const STREAM_PREFIX: &str = "cortex-stream-v1:";
const PEER_ROWS: usize = 4096;

fn peer_body_matches(db: &Path, binding: &Value, raw: &str) -> Res<bool> {
    let session = binding
        .req("displaySessionId")?
        .as_str()
        .ok_or("invalid fixture display session")?;
    let sequence = binding
        .req("sourceSequence")?
        .as_i64()
        .ok_or("invalid fixture source sequence")?;
    let body =
        crate::installed::native::read_history(db, session, sequence, "text", raw.to_owned())?;
    Ok(body.ends_with(PEER_TEXT))
}

fn peer_binding(j: &mut J, db: &Path) -> Res<String> {
    let route = j.path()?;
    let task = route.rsplit('/').next().unwrap_or_default();
    require(
        task.len() == 35
            && task.starts_with("wt_")
            && task[3..].bytes().all(|b| b.is_ascii_hexdigit()),
        "invalid fixture task binding",
    )?;
    // Keep this evidence independent of the desktop reply and measured service
    // traffic. Query only the disposable project after the question appeared.
    let candidates = crate::installed::native::query(
        db,
        &format!(
            "SELECT json_group_array(json(candidate)) FROM (SELECT json_object(
            'binding',json_object('taskId', w.task_id, 'projectId', w.project_id, 'executionId', e.execution_id,
            'runtimeTaskId', e.runtime_task_id, 'attemptId', d.attempt_id,
            'sessionId', d.engine_session_ref, 'displaySessionId', h.session_id,
            'sourceSequence', h.seq),
            'storedText',CASE WHEN h.text GLOB char(30)||'{HISTORY_PREFIX}*'
                    OR h.text GLOB char(30)||'{STREAM_PREFIX}*'
              THEN substr(h.text,1,257) ELSE substr(h.text,-length('{PEER_TEXT}')) END
            ) AS candidate
         FROM workspace_tasks w JOIN workspace_executions e ON e.execution_id=w.execution_id
         JOIN delegation_provisioning d ON d.task_id=e.runtime_task_id
         JOIN host_transcript h ON h.session_id=e.acp_session_id AND h.kind='agent_message'
           AND (h.text LIKE '%{PEER_TEXT}' OR h.text GLOB char(30)||'{HISTORY_PREFIX}*'
             OR h.text GLOB char(30)||'{STREAM_PREFIX}*')
           AND substr(h.message_id, 1, length(d.attempt_id)+1)=d.attempt_id||':'
         WHERE w.task_id='{task}' AND d.role_id='orchestrator'
           AND (SELECT count(*) FROM workspace_executions)=1
           AND (SELECT count(*) FROM runtime_tasks)=1 LIMIT {})",
            PEER_ROWS + 1,
        ),
    )?;
    let candidates = parse(&candidates)?;
    let candidates = candidates
        .as_arr()
        .ok_or("invalid fixture history candidates")?;
    require(
        candidates.len() <= PEER_ROWS,
        "too many fixture history candidates",
    )?;
    let mut bindings = Vec::new();
    for candidate in candidates {
        let binding = candidate.req("binding")?;
        let raw = candidate
            .req("storedText")?
            .as_str()
            .ok_or("invalid fixture history row")?;
        if peer_body_matches(db, binding, raw)? {
            bindings.push(binding.clone());
        }
    }
    canonical(&arr(bindings))
}

pub(super) fn finish(j: &mut J, baseline_db: Option<&Path>) -> Res<()> {
    if j.st.observer.is_none() {
        return Ok(());
    }
    // Record the settled task view as well as the active Start→question journey.
    sleep_ms(2000);
    let binding = if j.st.peer_timing {
        peer_binding(
            j,
            baseline_db.ok_or("missing fixture store for peer timing")?,
        )?
    } else {
        String::new()
    };
    let observer = j.st.observer.as_mut().unwrap();
    observer.signal("finish", &binding)?;
    observer.wait("result", 60)?;
    let mut evidence = parse(&read_to_string(&observer.directory.join("result"))?)?;
    evidence.set(
        "displayAuthorization",
        s("MIT-MAGIC-COOKIE-1; authenticated and no-cookie refusal observed"),
    );
    evidence.set(
        "desktopSha256",
        s(sha_file(&j.st.artifacts.join(j.st.ns("desktop_binary")))?),
    );
    evidence.set(
        "serviceSha256",
        s(sha_file(&j.st.artifacts.join(j.st.ns("service_binary")))?),
    );
    evidence.set(
        "peerSha256",
        s(sha_file(&j.st.artifacts.join("native-fake-engine"))?),
    );
    evidence.set(
        "harnessSha256",
        s(sha_file(
            &std::env::current_exe().map_err(|e| e.to_string())?,
        )?),
    );
    outcome(
        &mut j.run,
        "rendered_baseline",
        "passed",
        outcome_pairs(&evidence),
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs,
        os::unix::fs::{DirBuilderExt, PermissionsExt},
    };

    #[test]
    fn peer_marker_matches_the_verified_transcript_body() {
        let scratch = crate::proc::TempDir::new("peer-history").unwrap();
        fs::set_permissions(&scratch.0, fs::Permissions::from_mode(0o700)).unwrap();
        let database = scratch.0.join("cortex.sqlite3");
        drop(rusqlite::Connection::open(&database).unwrap());
        let journal = scratch.0.join("history-jsonl");
        fs::DirBuilder::new().mode(0o700).create(&journal).unwrap();
        let session = "display";
        let binding = obj(vec![
            ("displaySessionId", s(session)),
            ("sourceSequence", n(3)),
        ]);
        assert!(peer_body_matches(&database, &binding, PEER_TEXT).unwrap());
        assert!(!peer_body_matches(&database, &binding, "Different text.").unwrap());
        let stream = journal.join(format!("{}.jsonl", sha_bytes(session.as_bytes())));
        let record = format!(
            "{}\n",
            canonical(&obj(vec![
                ("session", s(session)),
                ("seq", n(3)),
                ("kind", s("text")),
                ("body", s(PEER_TEXT)),
            ]))
            .unwrap()
        );
        let older_line = "{}\n";
        let pointer = format!(
            "\u{1e}{HISTORY_PREFIX}[{},{},\"{}\"]",
            older_line.len(),
            record.len(),
            sha_bytes(record.as_bytes())
        );
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&stream)
            .unwrap();
        file.write_all(older_line.as_bytes()).unwrap();
        file.write_all(record.as_bytes()).unwrap();
        assert!(peer_body_matches(&database, &binding, &pointer).unwrap());

        let mut rebound = binding.clone();
        rebound.set("sourceSequence", n(4));
        assert!(peer_body_matches(&database, &rebound, &pointer).is_err());
        fs::write(
            &stream,
            format!(
                "{older_line}{}",
                record.replace("coordinator", "Coordinator")
            ),
        )
        .unwrap();
        assert!(peer_body_matches(&database, &binding, &pointer).is_err());

        let stream_session = "live-display";
        let stream_binding = obj(vec![
            ("displaySessionId", s(stream_session)),
            ("sourceSequence", n(8)),
        ]);
        let stream_path = journal.join(format!(
            "{}.jsonl",
            sha_bytes(&[b"agent_message\0".as_slice(), stream_session.as_bytes()].concat())
        ));
        let stream_id = "attempt:message-8";
        let stream_time = "2026-12-15T12:00:00Z";
        let stream_checksum = sha_bytes(
            canonical(&Value::Arr(vec![
                s(stream_session),
                n(8),
                s("agent_message"),
                s(stream_id),
                s(stream_time),
                s(PEER_TEXT),
            ]))
            .unwrap()
            .as_bytes(),
        );
        let stream_record = format!(
            "{}\n",
            canonical(&obj(vec![
                ("session", s(stream_session)),
                ("seq", n(8)),
                ("kind", s("agent_message")),
                ("message_id", s(stream_id)),
                ("created_at", s(stream_time)),
                ("body", s(PEER_TEXT)),
                ("checksum", s(&stream_checksum)),
            ]))
            .unwrap()
        );
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&stream_path)
            .unwrap()
            .write_all(stream_record.as_bytes())
            .unwrap();
        let stream_pointer = format!(
            "\u{1e}{STREAM_PREFIX}[0,{},\"{}\"]",
            stream_record.len(),
            sha_bytes(stream_record.as_bytes())
        );
        assert!(peer_body_matches(&database, &stream_binding, &stream_pointer).unwrap());

        let mut rebound_stream = stream_binding.clone();
        rebound_stream.set("sourceSequence", n(9));
        assert!(peer_body_matches(&database, &rebound_stream, &stream_pointer).is_err());

        let chunk_session = "chunked-display";
        let chunk_binding = obj(vec![
            ("displaySessionId", s(chunk_session)),
            ("sourceSequence", n(11)),
        ]);
        let chunk_path = journal.join(format!(
            "{}.jsonl",
            sha_bytes(&[b"agent_message\0".as_slice(), chunk_session.as_bytes()].concat())
        ));
        let chunk_id = "attempt:message-11";
        let chunk_time = "2026-12-15T12:01:00Z";
        let first_body = "Post-question ";
        let first_checksum = sha_bytes(
            canonical(&Value::Arr(vec![
                s(chunk_session),
                n(11),
                s("agent_message"),
                s(chunk_id),
                s(chunk_time),
                s(first_body),
            ]))
            .unwrap()
            .as_bytes(),
        );
        let first = format!(
            "{}\n",
            canonical(&obj(vec![
                ("session", s(chunk_session)),
                ("seq", n(11)),
                ("kind", s("agent_message")),
                ("message_id", s(chunk_id)),
                ("created_at", s(chunk_time)),
                ("body", s(first_body)),
                ("checksum", s(&first_checksum)),
            ]))
            .unwrap()
        );
        let continuation_body = "coordinator text";
        let continuation_offset = first.len() as i64;
        let continuation_checksum = sha_bytes(
            canonical(&Value::Arr(vec![
                s(chunk_session),
                n(11),
                s("agent_message"),
                s(chunk_id),
                s(chunk_time),
                s(continuation_body),
                n(continuation_offset),
            ]))
            .unwrap()
            .as_bytes(),
        );
        let continuation = format!(
            "{}\n",
            canonical(&obj(vec![
                ("session", s(chunk_session)),
                ("seq", n(11)),
                ("kind", s("agent_message")),
                ("message_id", s(chunk_id)),
                ("created_at", s(chunk_time)),
                ("body", s(continuation_body)),
                ("continuation_offset", n(continuation_offset)),
                ("checksum", s(&continuation_checksum)),
            ]))
            .unwrap()
        );
        let chunk_range = format!("{first}{continuation}");
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&chunk_path)
            .unwrap()
            .write_all(chunk_range.as_bytes())
            .unwrap();
        let chunk_pointer = format!(
            "\u{1e}{STREAM_PREFIX}[0,{},\"{}\"]",
            chunk_range.len(),
            sha_bytes(chunk_range.as_bytes())
        );
        assert!(peer_body_matches(&database, &chunk_binding, &chunk_pointer).unwrap());

        let bad_continuation = continuation.replace(
            &format!("\"continuation_offset\":{continuation_offset}"),
            &format!("\"continuation_offset\":{}", continuation_offset + 1),
        );
        let bad_range = format!("{first}{bad_continuation}");
        fs::write(&chunk_path, &bad_range).unwrap();
        let bad_pointer = format!(
            "\u{1e}{STREAM_PREFIX}[0,{},\"{}\"]",
            bad_range.len(),
            sha_bytes(bad_range.as_bytes())
        );
        assert!(peer_body_matches(&database, &chunk_binding, &bad_pointer).is_err());
    }
}

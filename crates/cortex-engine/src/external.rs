//! Explicit external MCP grants, durable reservation port and no automatic replay.
//! Python oracle: engine/external_proxy.py:105-287; mcp_bridge.py:178-245.
use crate::{
    broker::Handler,
    gateway::{Channel, Credentials},
    wire, Error, FutureResult, Result,
};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::os::unix::process::CommandExt;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::File,
    io::{self, Read, Seek, SeekFrom},
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::fs::MetadataExt,
    },
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering},
        Arc,
    },
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, BufReader},
    process::{ChildStdin, ChildStdout, Command},
    sync::{oneshot, watch, Mutex, RwLock},
    task::JoinHandle,
};

/// Registry policy, never inferred from MCP annotations. Core narrows coordinator
/// and read-only profiles; consultant channels must receive no external server.
pub struct Grants {
    pub name: String,
    pub allowed_tools: BTreeSet<String>,
    pub always_load: BTreeSet<String>,
    pub read_only_tools: BTreeSet<String>,
    pub coordinator_tools: Option<BTreeSet<String>>,
}
impl Grants {
    pub fn narrow(&mut self, channel: &Channel) -> Result<()> {
        let read_only = matches!(
            channel.profile.as_deref(),
            Some(
                "worker-architect"
                    | "worker-ux-designer"
                    | "worker-code-reviewer"
                    | "worker-explorer"
                    | "worker-planner"
                    | "worker-security-auditor"
                    | "worker-accessibility-auditor"
                    | "worker-database-architect"
                    | "worker-performance-engineer"
                    | "worker-build-verification"
            )
        ) || channel.stage.as_deref() == Some("review");
        if matches!(
            channel.profile.as_deref(),
            Some("worker-senior-consultant" | "senior-consultant")
        ) {
            return Err(Error::Forbidden);
        }
        crate::schema::catalogue(
            &channel.role,
            channel.profile.as_deref(),
            channel.stage.as_deref(),
        )?;
        if read_only || channel.role == "coordinator" {
            self.allowed_tools
                .retain(|n| self.read_only_tools.contains(n));
        }
        if channel.role == "coordinator" {
            let lookup = self
                .coordinator_tools
                .as_ref()
                .unwrap_or(&self.read_only_tools);
            self.allowed_tools.retain(|n| lookup.contains(n));
        }
        if self.allowed_tools.is_empty() {
            return Err(Error::Forbidden);
        }
        Ok(())
    }
}
pub enum Reservation {
    Dispatch,
    Replay(Value),
    Unknown,
}
/// Separate wire integrity from the exact tool argument object. A missing or
/// non-object `arguments` field has no argument digest.
pub struct CallDigests {
    pub params: String,
    pub arguments: Option<String>,
}

/// Implementations MUST persist authorization+reservation before Dispatch, bind
/// request identity to channel/server/id/digest, and persist a complete response
/// before returning it. No DB transaction may span the external process call.
pub trait ExternalCore: Send + Sync + 'static {
    fn authorize<'a>(
        &'a self,
        credentials: &'a Credentials,
        server: &'a str,
    ) -> FutureResult<'a, Channel>;
    fn reserve<'a>(
        &'a self,
        credentials: &'a Credentials,
        channel: &'a Channel,
        server: &'a str,
        id: Value,
        digest: String,
    ) -> FutureResult<'a, Reservation>;
    fn reserve_tool<'a>(
        &'a self,
        credentials: &'a Credentials,
        channel: &'a Channel,
        server: &'a str,
        id: Value,
        digests: CallDigests,
        _tool: &'a str,
        _read_only: bool,
    ) -> FutureResult<'a, Reservation> {
        self.reserve(credentials, channel, server, id, digests.params)
    }
    fn complete<'a>(
        &'a self,
        credentials: &'a Credentials,
        server: &'a str,
        id: Value,
        reply: Value,
    ) -> FutureResult<'a, ()>;
    /// The supervised server was restarted (`reason`: `exited` or `hung`; `outcome`:
    /// `recovered` or `failed`). Recording is best effort and never stops the restart.
    fn respawned<'a>(
        &'a self,
        _credentials: &'a Credentials,
        _server: &'a str,
        _reason: &'static str,
        _outcome: &'static str,
    ) -> FutureResult<'a, ()> {
        Box::pin(async { Ok(()) })
    }
}
/// Trusted service-prepared command and explicit registry environment. No ambient
/// environment is inherited; channel credentials must stay in this proxy.
#[derive(Clone)]
pub struct ExternalLaunch {
    pub executable: PathBuf,
    pub args: Vec<String>,
    pub cwd: PathBuf,
    pub environment: BTreeMap<String, String>,
}
impl ExternalLaunch {
    fn validate(&self) -> Result<()> {
        if !self.executable.is_absolute()
            || !self.executable.is_file()
            || !self.cwd.is_absolute()
            || !self.cwd.is_dir()
        {
            return Err(Error::Invalid);
        }
        if self.args.iter().any(|s| s.contains('\0'))
            || self.environment.iter().any(|(k, v)| {
                k.is_empty()
                    || k.contains(['=', '\0'])
                    || k.starts_with("CORTEX_CHANNEL_")
                    || v.contains('\0')
            })
        {
            return Err(Error::Invalid);
        }
        Ok(())
    }
}
/// Host-prepared OS policy. Called only after fork, before exec; implementations
/// must use async-signal-safe operations, without allocation or application locks.
pub trait Containment: Send + Sync {
    unsafe fn enter(&self) -> std::io::Result<()>;
}
struct Pending {
    caller: Value,
    response: oneshot::Sender<Result<Value>>,
}
type PendingCalls = Arc<std::sync::Mutex<BTreeMap<u64, Pending>>>;

const STARTING: u8 = 0;
const INITIALIZED: u8 = 1;
const READY: u8 = 2;

// Registry identity and exact tool names are trusted here; annotations from
// tools/list are never evidence that another tool or server is independent.
fn known_read(name: &str) -> bool {
    matches!(
        name,
        "search_graph" | "search_code" | "get_code_snippet" | "trace_path"
    )
}

fn describe_codebase_patterns(tool: &mut Value) {
    if tool["name"] != "search_graph" {
        return;
    }
    const NOTE: &str = "Matching is case-insensitive by default. Use an unmodified regular expression; standalone inline flags such as (?i) are unsupported.";
    // Code mode lists external tools by name and description. Keep the pattern
    // constraint visible there as well as in the full argument schema.
    let description = tool["description"].as_str().unwrap_or_default();
    if !description.contains(NOTE) {
        tool["description"] = json!(format!(
            "{description} For name_pattern and qualified_name_pattern: {NOTE}"
        )
        .trim());
    }
    for field in ["name_pattern", "qualified_name_pattern"] {
        if let Some(property) = tool["inputSchema"]["properties"].get_mut(field) {
            let description = property["description"].as_str().unwrap_or_default();
            if !description.contains(NOTE) {
                property["description"] = json!(format!("{description} {NOTE}").trim());
            }
        }
    }
}

// Add guidance only to an actual server refusal; never rewrite a pattern or
// change a successful result. Avoid echoing caller input in the diagnostic.
fn explain_codebase_pattern_refusal(arguments: &Value, reply: &mut Value) {
    if reply["result"]["isError"] != true {
        return;
    }
    let Some(blocks) = reply["result"]["content"].as_array_mut() else {
        return;
    };
    if !blocks.iter().any(|block| {
        block["text"]
            .as_str()
            .is_some_and(|s| s.to_ascii_lowercase().contains("invalid regex"))
    }) {
        return;
    }
    for field in ["name_pattern", "qualified_name_pattern"] {
        if arguments[field]
            .as_str()
            .is_some_and(|s| s.starts_with("(?i)"))
        {
            blocks.push(json!({"type":"text","text":format!("{field}: matching is already case-insensitive; omit the leading (?i) and keep the remaining expression.")}));
        }
    }
}

#[cfg(test)]
#[test]
fn pattern_refusal_guidance_is_field_specific_and_never_changes_success() {
    let args = json!({"name_pattern":"(?i)ordinary", "qualified_name_pattern":"valid"});
    let mut reply = json!({"result":{"isError":true,"content":[{"type":"text","text":"invalid regex"}]}});
    explain_codebase_pattern_refusal(&args, &mut reply);
    assert!(reply.to_string().contains("name_pattern: matching"));
    assert!(!reply.to_string().contains("qualified_name_pattern: matching"));
    assert!(!reply.to_string().contains("ordinary"));
    let mut success = json!({"result":{"isError":false,"content":[]}});
    let original = success.clone();
    explain_codebase_pattern_refusal(&args, &mut success);
    assert_eq!(success, original);
}

#[cfg(test)]
#[test]
fn codebase_pattern_guidance_is_visible_in_name_and_description_metadata() {
    let mut tool = json!({"name":"search_graph","description":"Search graph nodes.",
        "inputSchema":{"type":"object","required":["project"],"additionalProperties":false,
            "properties":{"project":{"type":"string"},"name_pattern":{"type":"string","maxLength":128},
                "qualified_name_pattern":{"type":"string"}}}});
    let constraints = tool["inputSchema"].clone();
    describe_codebase_patterns(&mut tool);
    let metadata = json!({"name":tool["name"],"description":tool["description"]});
    assert!(metadata["description"]
        .as_str()
        .unwrap()
        .contains("(?i) are unsupported"));
    let once = tool.clone();
    describe_codebase_patterns(&mut tool);
    assert_eq!(tool, once);
    let properties = tool["inputSchema"]["properties"].as_object_mut().unwrap();
    for field in ["name_pattern", "qualified_name_pattern"] {
        assert!(properties[field]["description"]
            .as_str()
            .unwrap()
            .contains("case-insensitive"));
        properties
            .get_mut(field)
            .unwrap()
            .as_object_mut()
            .unwrap()
            .remove("description");
    }
    assert_eq!(tool["inputSchema"], constraints);
}

fn independent_arguments(name: &str, arguments: &Value) -> bool {
    let named = |field: &str| {
        arguments[field]
            .as_str()
            .is_some_and(|text| !text.trim().is_empty())
    };
    arguments.is_object()
        && named("project")
        && match name {
            "search_graph" => true,
            "search_code" => named("pattern"),
            "get_code_snippet" => named("qualified_name"),
            "trace_path" => named("function_name") && arguments["cursor"].is_null(),
            _ => false,
        }
}

async fn receive_replies(
    mut stdout: BufReader<ChildStdout>,
    input: Arc<Mutex<ChildStdin>>,
    pending: PendingCalls,
    stop: watch::Sender<bool>,
    closed: Arc<AtomicBool>,
) {
    let mut stopping = stop.subscribe();
    let result: Result<()> = async {
        if *stopping.borrow() {
            return Err(Error::Closed);
        }
        loop {
            let reply = tokio::select! {
                _ = stopping.changed() => return Err(Error::Closed),
                frame = wire::read_frame(&mut stdout) => frame?.ok_or(Error::Closed)?,
            };
            if reply["jsonrpc"] != "2.0" {
                return Err(Error::Protocol);
            }
            if reply.get("method").is_some() {
                // Refuse requests for sampling, roots, elicitation or other methods.
                if let Some(id) = reply.get("id") {
                    let mut input = input.lock().await;
                    wire::write_frame(&mut *input,&json!({"jsonrpc":"2.0","id":id,
                        "error":{"code":-32601,"message":"Runtime gateway does not grant this method"}})).await?;
                }
                continue;
            }
            if reply.get("result").is_some() == reply.get("error").is_some() {
                return Err(Error::Protocol);
            }
            let id = reply["id"].as_u64().ok_or(Error::Protocol)?;
            let call = pending.lock().map_err(|_| Error::Io)?.remove(&id).ok_or(Error::Protocol)?;
            let mut reply = reply;
            reply["id"] = call.caller;
            let _ = call.response.send(Ok(reply));
        }
    }.await;
    closed.store(true, Ordering::SeqCst);
    let _ = stop.send(true);
    if let Ok(mut pending) = pending.lock() {
        let error = result.unwrap_err();
        for (_, call) in std::mem::take(&mut *pending) {
            let _ = call.response.send(Err(match error {
                Error::Protocol => Error::Protocol,
                _ => Error::Closed,
            }));
        }
    }
}
fn codebase_text(reply: &Value) -> Option<Value> {
    let content = reply["result"]["content"].as_array()?;
    let [block] = content.as_slice() else {
        return None;
    };
    if block["type"] != "text" {
        return None;
    }
    let body = block["text"].as_str().filter(|s| s.len() <= 65536)?;
    serde_json::from_str(body).ok()
}

fn aborted_index_project(reply: &Value) -> Option<String> {
    if reply["result"]["isError"] != true {
        return None;
    }
    let body = codebase_text(reply)?;
    if body["status"] != "aborted_previous_preserved" {
        return None;
    }
    body["project"]
        .as_str()
        .filter(|name| !name.is_empty() && name.len() <= 512 && !name.chars().any(char::is_control))
        .map(str::to_owned)
}

/// The bundled server logs operation events in the attachment's private cache.
/// A caller supplies the directory opened before launch, not a path from a tool
/// result. Never return raw logs, file names or fields from the indexed checkout.
pub struct CodeIndexLog(File);

pub struct CodeIndexLogCursor(Option<(u64, u64, u64)>);

impl CodeIndexLog {
    pub fn from_private_directory(directory: File) -> Self {
        Self(directory)
    }

    fn open(&self) -> io::Result<File> {
        let fd = unsafe {
            libc::openat(
                self.0.as_raw_fd(),
                c"cbm-daemon.log".as_ptr(),
                libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK,
            )
        };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        let file = unsafe { File::from_raw_fd(fd) };
        if !file.metadata()?.is_file() {
            return Err(io::Error::other("not an operation log"));
        }
        Ok(file)
    }

    pub fn checkpoint(&self) -> Option<CodeIndexLogCursor> {
        match self.open() {
            Ok(file) => {
                let stat = file.metadata().ok()?;
                Some(CodeIndexLogCursor(Some((
                    stat.dev(),
                    stat.ino(),
                    stat.len(),
                ))))
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => Some(CodeIndexLogCursor(None)),
            Err(_) => None,
        }
    }

    pub fn manifest_failed_since(&self, before: CodeIndexLogCursor, project: &str) -> Option<bool> {
        const LIMIT: u64 = 32 * 1024;
        let mut file = self.open().ok()?;
        let stat = file.metadata().ok()?;
        let start = match before.0 {
            Some((dev, ino, start)) if (dev, ino) == (stat.dev(), stat.ino()) => start,
            None => 0,
            _ => return None,
        };
        if stat.len().checked_sub(start)? > LIMIT {
            return None;
        }
        file.seek(SeekFrom::Start(start)).ok()?;
        let mut bytes = Vec::new();
        file.take(LIMIT + 1).read_to_end(&mut bytes).ok()?;
        (bytes.len() as u64 <= LIMIT).then(|| manifest_failure_record(&bytes, project))
    }
}

fn manifest_failure_record(bytes: &[u8], project: &str) -> bool {
    bytes
        .split_inclusive(|&byte| byte == b'\n')
        .filter(|line| line.ends_with(b"\n"))
        .filter_map(|line| serde_json::from_slice::<Value>(line).ok())
        // The pinned daemon relays worker errors inside its own JSON envelope.
        .filter(|line| {
            line["level"] == "error"
                && line["event"] == "index.worker"
                && line["project"] == project
        })
        .any(|line| {
            let Some(record) = line["record"].as_str() else {
                return false;
            };
            if let Ok(row) = serde_json::from_str::<Value>(record) {
                return row["level"] == "error"
                    && (row["event"] == "semantic_manifest.err"
                        || (row["event"] == "pipeline.err"
                            && row["phase"] == "semantic_manifest"));
            }
            // The daemon can also wrap a worker using the pinned text format.
            let mut fields = record.split_ascii_whitespace();
            fields.next() == Some("level=error")
                && match fields.next() {
                    Some("msg=semantic_manifest.err") => true,
                    Some("msg=pipeline.err") => fields.next() == Some("phase=semantic_manifest"),
                    _ => false,
                }
        })
}

/// Diagnostic annotation and the service must parse exactly the same body.
/// A text fallback is unambiguous only for a single text block.
pub fn code_index_payload(result: &Value) -> Option<Value> {
    if result["structuredContent"].is_object() {
        return Some(result["structuredContent"].clone());
    }
    let [block] = result["content"].as_array()?.as_slice() else {
        return None;
    };
    if block["type"] != "text" {
        return None;
    }
    serde_json::from_str(block["text"].as_str()?).ok()
}

/// Only a matching error in this call's private log interval establishes
/// the manifest cause. An unverified cause in the tool payload is ignored.
pub fn annotate_runtime_index(
    result: &mut Value,
    start: Option<(&CodeIndexLog, CodeIndexLogCursor)>,
) {
    if result["isError"] != true {
        return;
    }
    let Some(mut body) =
        code_index_payload(result).filter(|value| value["status"] == "aborted_previous_preserved")
    else {
        return;
    };
    let failed = body["project"]
        .as_str()
        .filter(|name| !name.is_empty() && name.len() <= 512 && !name.chars().any(char::is_control))
        .and_then(|name| {
            let (log, cursor) = start?;
            log.manifest_failed_since(cursor, name)
        });
    body.as_object_mut().expect("index status").remove("cause");
    if failed == Some(true) {
        body["cause"] = json!("semantic_manifest_failed");
    }
    result["structuredContent"] = body;
}

fn explain_index_abort(
    reply: &mut Value,
    project: &str,
    root: &std::path::Path,
    catalogue: Option<&Value>,
    manifest_failed: bool,
) {
    let available = catalogue
        .filter(|reply| reply["result"]["isError"] == false)
        .and_then(codebase_text)
        .and_then(|body| {
            let entries = body["projects"].as_array()?;
            if body["offset"] != 0 || body["returned"] != entries.len() {
                return None;
            }
            if entries.iter().any(|entry| {
                entry["name"] == project
                    && entry["root_path"]
                        .as_str()
                        .is_some_and(|s| std::path::Path::new(s) == root)
                    && entry["nodes"].as_u64().is_some_and(|n| n > 0)
            }) {
                Some(true)
            } else if body["has_more"] == false
                && body["total"] == entries.len()
                && entries.iter().all(|entry| entry["name"] != project)
            {
                Some(false)
            } else {
                None
            }
        });
    let (status, hint) = match available {
        Some(false) => ("index_bootstrap_aborted", "Indexing stopped before publication. The catalogue has no index for this project. Use direct project reads for coverage."),
        Some(true) => ("index_refresh_aborted", "Indexing stopped before publication. The existing index is still listed with graph nodes. Use direct project reads for changes from this run."),
        None => ("index_aborted", "Indexing stopped before publication. The availability of an existing index could not be verified. Use direct project reads for coverage."),
    };
    let mut body = json!({
        "project":project,"status":status,"stage":"before_publication",
        "previous_index_available":available,
        "diagnostic": if manifest_failed {
            "The bundled indexer could not build or revalidate its source manifest."
        } else {
            "The bundled indexer reports a pre-publication abort without a more specific cause."
        },
        "hint":hint
    });
    if manifest_failed {
        body["cause"] = json!("semantic_manifest_failed");
    }
    reply["result"]["content"][0]["text"] = json!(body.to_string());
    reply["result"]["structuredContent"] = body;
}

#[cfg(test)]
#[test]
fn codebase_abort_requires_observed_catalogue_availability() {
    let mcp_reply = |body: Value, error: bool| json!({"result":{"content":[{"type":"text","text":body.to_string()}],"isError":error}});
    let known_index = json!({"name":"p","root_path":"/project with a space","nodes":17});
    for (entries, total, has_more, status, availability) in [
        (vec![], 0, false, "index_bootstrap_aborted", json!(false)),
        (
            vec![known_index.clone()],
            1,
            false,
            "index_refresh_aborted",
            json!(true),
        ),
        (vec![], 1, true, "index_aborted", Value::Null),
    ] {
        let catalogue = mcp_reply(
            json!({"projects":entries,"offset":0,"returned":entries.len(),
            "total":total,"has_more":has_more}),
            false,
        );
        let mut reply = mcp_reply(
            json!({"project":"p","status":"aborted_previous_preserved",
            "hint":"Previous index still serves. Check the run log."}),
            true,
        );
        let project = aborted_index_project(&reply).unwrap();
        explain_index_abort(
            &mut reply,
            &project,
            std::path::Path::new("/project with a space"),
            Some(&catalogue),
            availability == true,
        );
        let body = codebase_text(&reply).unwrap();
        assert_eq!(body["status"], status);
        if availability == true {
            assert_eq!(body["cause"], "semantic_manifest_failed");
        } else {
            assert!(body.get("cause").is_none());
        }
        assert_eq!(body["stage"], "before_publication");
        assert_eq!(body["previous_index_available"], availability);
        assert_eq!(reply["result"]["structuredContent"], body);
        assert_eq!(reply["result"]["isError"], true);
        assert!(!reply.to_string().contains("Check the run log"));
    }
}

#[cfg(test)]
#[test]
fn runtime_index_cannot_claim_a_manifest_cause_without_matching_log_evidence() {
    let body = json!({"project":"p","status":"aborted_previous_preserved",
        "cause":"semantic_manifest_failed"});
    for mut result in [
        json!({"isError":true, "structuredContent":body}),
        json!({"isError":true, "content":[{"type":"text","text":body.to_string()}]}),
    ] {
        annotate_runtime_index(&mut result, None);
        assert_eq!(
            result["structuredContent"]["status"],
            "aborted_previous_preserved"
        );
        assert!(result["structuredContent"].get("cause").is_none());
    }
}

#[cfg(test)]
#[test]
fn codebase_manifest_diagnostic_requires_a_complete_error_record() {
    let line = |record| {
        json!({"level":"error","event":"index.worker","project":"fixture",
        "record":record})
        .to_string()
    };
    for record in [
        r#"{"level":"error","event":"semantic_manifest.err","path":"private fixture"}"#,
        "level=error msg=semantic_manifest.err path=private",
    ] {
        let row = line(record);
        assert!(manifest_failure_record(
            format!("{row}\n").as_bytes(),
            "fixture"
        ));
        assert!(!manifest_failure_record(
            format!("{row}\n").as_bytes(),
            "other"
        ));
        assert!(!manifest_failure_record(row.as_bytes(), "fixture"));
    }
    let lookalike = line("level=error msg=file.skipped path=semantic_manifest.err");
    assert!(!manifest_failure_record(
        format!("{lookalike}\n").as_bytes(),
        "fixture"
    ));
}

struct SpawnedChild {
    input: ChildStdin,
    output: BufReader<ChildStdout>,
    stop: watch::Sender<bool>,
    process: JoinHandle<Result<()>>,
}
/// Start the server process (contained when a policy is given) and its supervising task.
fn spawn_child(
    spec: &ExternalLaunch,
    containment: &Option<Arc<dyn Containment>>,
    known_server: bool,
    tail: &Arc<std::sync::Mutex<String>>,
    closed: &Arc<AtomicBool>,
) -> Result<SpawnedChild> {
    // A contained launch must enter the requested sandbox in the payload
    // child itself. Wrapping `systemd-run` first would run the launcher
    // inside that sandbox, where its user-manager/D-Bus connection may be
    // unavailable, and would not constrain the eventual payload. The
    // uncontained registry route is the one eligible for the host scope.
    let mut command = if let Some(containment) = containment.clone() {
        let mut command = std::process::Command::new(&spec.executable);
        command.env_clear().envs(&spec.environment);
        unsafe {
            command.pre_exec(move || containment.enter());
        }
        command
    } else if spec.environment.keys().all(|key| {
        matches!(
            key.as_str(),
            "HOME"
                | "PATH"
                | "LANG"
                | "LC_ALL"
                | "LC_CTYPE"
                | "TZ"
                | "TMPDIR"
                | "USER"
                | "LOGNAME"
                | "DBUS_SESSION_BUS_ADDRESS"
                | "XDG_RUNTIME_DIR"
        ) || (known_server && key == "CBM_ALLOWED_ROOT")
    }) {
        crate::process_scope::launcher_for_environment(&spec.executable, &spec.environment)
    } else {
        // A registry server can specify an arbitrary environment. Such
        // values may alter the launcher itself; pass them only to the server.
        let mut command = std::process::Command::new(&spec.executable);
        command.env_clear().envs(&spec.environment);
        command
    };
    command.args(&spec.args).current_dir(&spec.cwd);
    let mut command = Command::from(command);
    let mut child = command
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .process_group(0)
        .kill_on_drop(true)
        .spawn()?;
    let pid = child.id().ok_or(Error::Io)?;
    let input = child.stdin.take().ok_or(Error::Io)?;
    let output = BufReader::new(child.stdout.take().ok_or(Error::Io)?);
    let mut stderr = child.stderr.take().ok_or(Error::Io)?;
    let (stop, mut stopping) = watch::channel(false);
    let closing = closed.clone();
    let drained = tail.clone();
    let process = tokio::spawn(async move {
        let drain = tokio::spawn(async move {
            let mut b = [0u8; 8192];
            while let Ok(n) = stderr.read(&mut b).await {
                if n == 0 {
                    break;
                }
                // Only the newest bytes are kept, for a secret-free exit diagnostic.
                if let Ok(mut t) = drained.lock() {
                    t.push_str(&String::from_utf8_lossy(&b[..n]));
                    if t.len() > 4096 {
                        let cut = t.len() - 4096;
                        let cut = (cut..t.len())
                            .find(|i| t.is_char_boundary(*i))
                            .unwrap_or(t.len());
                        t.drain(..cut);
                    }
                }
            }
        });
        let status = tokio::select! {
            status=child.wait()=>status,
            _=stopping.changed()=>{
                unsafe{libc::kill(-(pid as i32),libc::SIGKILL);}
                child.wait().await
            }
        };
        closing.store(true, Ordering::SeqCst);
        unsafe {
            libc::kill(-(pid as i32), libc::SIGKILL);
        }
        drain.await.map_err(|_| Error::Io)?;
        status?;
        Ok(())
    });
    Ok(SpawnedChild {
        input,
        output,
        stop,
        process,
    })
}
fn start_monitor(
    credentials: &Arc<Credentials>,
    core: &Arc<dyn ExternalCore>,
    name: &str,
    stop: &watch::Sender<bool>,
    closed: &Arc<AtomicBool>,
) -> JoinHandle<()> {
    let c = credentials.clone();
    let policy = core.clone();
    let name = name.to_owned();
    let kill = stop.clone();
    let done = closed.clone();
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_millis(50)).await;
            if done.load(Ordering::SeqCst) {
                break;
            }
            if policy.authorize(&c, &name).await.is_err() {
                let _ = kill.send(true);
                break;
            }
        }
    })
}
pub struct ExternalProxy {
    credentials: Arc<Credentials>,
    core: Arc<dyn ExternalCore>,
    grants: Grants,
    input: Arc<Mutex<ChildStdin>>,
    pending: PendingCalls,
    next: AtomicU64,
    admission: RwLock<()>,
    known_server: bool,
    codebase_root: Option<PathBuf>,
    codebase_index_log: Option<CodeIndexLog>,
    // A worker-started async index can continue outside its request window.
    codebase_async_index_seen: AtomicBool,
    codebase_catalogue_json: AtomicBool,
    readiness: AtomicU8,
    /// The upstream completed `initialize` and `notifications/initialized` on this connection.
    handshaken: AtomicBool,
    listed_reads: std::sync::RwLock<BTreeSet<String>>,
    reader: std::sync::Mutex<Option<JoinHandle<()>>>,
    stop: std::sync::Mutex<watch::Sender<bool>>,
    closed: Arc<AtomicBool>,
    process: std::sync::Mutex<Option<JoinHandle<Result<()>>>>,
    monitor: std::sync::Mutex<Option<JoinHandle<()>>>,
    stderr_tail: Arc<std::sync::Mutex<String>>,
    spec: ExternalLaunch,
    containment: Option<Arc<dyn Containment>>,
    /// A dispatched call was dropped or failed protocol: this connection stays closed.
    fenced: AtomicBool,
    /// Incremented by every respawn of the server process.
    generation: AtomicU64,
    supervise: Mutex<()>,
    respawns: std::sync::Mutex<Vec<std::time::Instant>>,
    /// The worker's own `initialize` parameters, replayed to a respawned server.
    init_params: std::sync::Mutex<Option<Value>>,
}
impl ExternalProxy {
    /// Launches without an OS containment policy. Only for a registry command the
    /// owner explicitly configured to run uncontained; this adapter grants no OS
    /// access of its own and still enforces the tool grants and channel binding.
    pub async fn launch(
        spec: ExternalLaunch,
        credentials: Credentials,
        core: Arc<dyn ExternalCore>,
        grants: Grants,
    ) -> Result<Self> {
        Self::launch_inner(spec, credentials, core, grants, None).await
    }
    pub async fn launch_contained(
        spec: ExternalLaunch,
        credentials: Credentials,
        core: Arc<dyn ExternalCore>,
        grants: Grants,
        containment: Arc<dyn Containment>,
    ) -> Result<Self> {
        Self::launch_inner(spec, credentials, core, grants, Some(containment)).await
    }
    async fn launch_inner(
        spec: ExternalLaunch,
        credentials: Credentials,
        core: Arc<dyn ExternalCore>,
        mut grants: Grants,
        containment: Option<Arc<dyn Containment>>,
    ) -> Result<Self> {
        if grants.name.is_empty()
            || matches!(grants.name.as_str(), "cortex" | "worker" | "coordinator")
            || grants.allowed_tools.is_empty()
        {
            return Err(Error::Invalid);
        }
        let channel = core.authorize(&credentials, &grants.name).await?;
        grants.narrow(&channel)?;
        spec.validate()?;
        let known_server = grants.name == "codebase-memory-mcp"
            && spec
                .executable
                .canonicalize()
                .ok()
                .as_deref()
                .and_then(std::path::Path::file_name)
                .is_some_and(|name| name == "codebase-memory-mcp")
            && (spec.args.is_empty()
                || matches!(spec.args.as_slice(),
                [profile] if matches!(profile.as_str(), "--tool-profile=analysis" | "--tool-profile=scout")));
        let credentials = Arc::new(credentials);
        let tail: Arc<std::sync::Mutex<String>> = Arc::default();
        let closed = Arc::new(AtomicBool::new(false));
        let child = spawn_child(&spec, &containment, known_server, &tail, &closed)?;
        let input = Arc::new(Mutex::new(child.input));
        let pending = PendingCalls::default();
        let monitor = start_monitor(&credentials, &core, &grants.name, &child.stop, &closed);
        let reader = tokio::spawn(receive_replies(
            child.output,
            input.clone(),
            pending.clone(),
            child.stop.clone(),
            closed.clone(),
        ));
        Ok(Self {
            credentials,
            core,
            grants,
            input,
            pending,
            next: AtomicU64::new(1),
            admission: RwLock::with_max_readers((), 4),
            known_server,
            codebase_root: known_server.then(|| spec.cwd.clone()),
            codebase_index_log: None,
            codebase_async_index_seen: AtomicBool::new(false),
            codebase_catalogue_json: AtomicBool::new(false),
            readiness: AtomicU8::new(STARTING),
            handshaken: AtomicBool::new(false),
            listed_reads: Default::default(),
            reader: std::sync::Mutex::new(Some(reader)),
            stop: std::sync::Mutex::new(child.stop),
            closed,
            process: std::sync::Mutex::new(Some(child.process)),
            monitor: std::sync::Mutex::new(Some(monitor)),
            stderr_tail: tail,
            spec,
            containment,
            fenced: AtomicBool::new(false),
            generation: AtomicU64::new(0),
            supervise: Mutex::new(()),
            respawns: Default::default(),
            init_params: Default::default(),
        })
    }
    pub fn with_code_index_log(mut self, log: Option<CodeIndexLog>) -> Self {
        self.codebase_index_log = log;
        self
    }

    /// The newest non-empty stderr line of the server, made safe to show: control
    /// characters dropped, long or credential-like words replaced, 160 characters at most.
    pub fn stderr_line(&self) -> Option<String> {
        self.stderr_line_redacting(&[])
    }
    /// Do not expose a configured value just because it lacks a credential label.
    pub fn stderr_line_redacting(&self, values: &[String]) -> Option<String> {
        let text = self.stderr_tail.lock().ok()?;
        if values.iter().any(|v| !v.is_empty() && text.contains(v)) {
            return Some("<redacted>".into());
        }
        let line = text.lines().rev().map(str::trim).find(|l| !l.is_empty())?;
        // A credential-looking word hides itself and the word after it.
        let mut hide_next = false;
        let safe = line
            .split_whitespace()
            .map(|w| {
                let l = w.to_ascii_lowercase();
                let sensitive = w.len() > 48
                    || ["token", "secret", "password", "bearer", "key=", "auth"]
                        .iter()
                        .any(|k| l.contains(k));
                let hidden = sensitive || hide_next;
                hide_next = sensitive;
                if hidden {
                    "<redacted>".to_owned()
                } else {
                    w.chars().filter(|c| !c.is_control()).collect()
                }
            })
            .collect::<Vec<_>>()
            .join(" ");
        Some(safe.chars().take(160).collect())
    }
    /// The server's stderr shows it waits for the owner to sign in (nothing is returned from it).
    pub fn needs_sign_in(&self) -> bool {
        self.stderr_tail
            .lock()
            .ok()
            .is_some_and(|t| sign_in_need(&t).is_some())
    }
    /// True once the contained server process has exited or this proxy was fenced.
    /// An observed exit only; `false` is not evidence that the server is healthy.
    pub fn exited(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }
    fn independent_read(&self, request: &Value) -> bool {
        self.known_server
            && !self.exited()
            && self.readiness.load(Ordering::Acquire) == READY
            && request["jsonrpc"] == "2.0"
            && request["method"] == "tools/call"
            && (request["id"].is_string() || request["id"].as_i64().is_some())
            && request["params"].is_object()
            && request["params"]["arguments"].is_object()
            && request["params"]["name"].as_str().is_some_and(|name| {
                independent_arguments(name, &request["params"]["arguments"])
                    && self.grants.allowed_tools.contains(name)
                    && self.grants.read_only_tools.contains(name)
                    && self
                        .listed_reads
                        .read()
                        .is_ok_and(|reads| reads.contains(name))
            })
    }

    async fn exchange(&self, mut request: Value) -> Result<Option<Value>> {
        if self.closed.load(Ordering::SeqCst) {
            return Err(Error::Closed);
        }
        let rx = if let Some(caller) = request.get("id").cloned() {
            let id = self
                .next
                .try_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
                .map_err(|_| Error::Closed)?;
            let (response, receiver) = oneshot::channel();
            {
                let mut pending = self.pending.lock().map_err(|_| Error::Io)?;
                if self.closed.load(Ordering::SeqCst) {
                    return Err(Error::Closed);
                }
                pending.insert(id, Pending { caller, response });
            }
            request["id"] = json!(id);
            Some(receiver)
        } else if request["method"] == "notifications/cancelled" {
            // Upstream ids are private. A completed or unknown call has nothing
            // to cancel, and a client-supplied id must never cancel another call.
            let id = self
                .pending
                .lock()
                .map_err(|_| Error::Io)?
                .iter()
                .find(|(_, call)| call.caller == request["params"]["requestId"])
                .map(|(id, _)| *id);
            let Some(id) = id else { return Ok(None) };
            request["params"]["requestId"] = json!(id);
            None
        } else {
            None
        };
        {
            let mut input = self.input.lock().await;
            wire::write_frame(&mut *input, &request).await?;
        }
        match rx {
            Some(rx) => rx.await.map_err(|_| Error::Closed)?.map(Some),
            None => Ok(None),
        }
    }
    /// Kill the server process as if it died on its own (a test hook; nothing is fenced).
    #[doc(hidden)]
    pub fn terminate_server(&self) {
        if let Ok(stop) = self.stop.lock() {
            let _ = stop.send(true);
        }
    }
    /// Longest a worker call may wait for the server before it counts as hung.
    const CALL_DEADLINE: Duration = Duration::from_secs(300);
    /// At most this many restarts of the server per minute.
    const RESPAWNS_PER_MINUTE: usize = 3;
    /// Restart the server process transparently: replay the worker's own handshake and
    /// re-register the project. `seen` is the generation the failed call ran against; a
    /// restart another call already made satisfies it. Refused once the connection is
    /// fenced or revoked, and past the per-minute bound.
    async fn respawn(&self, seen: u64, reason: &'static str) -> Result<()> {
        let _only = self.supervise.lock().await;
        if self.generation.load(Ordering::SeqCst) != seen {
            return Ok(());
        }
        if self.fenced.load(Ordering::SeqCst) {
            return Err(Error::Closed);
        }
        self.core
            .authorize(&self.credentials, &self.grants.name)
            .await?;
        {
            let mut times = self.respawns.lock().map_err(|_| Error::Io)?;
            let now = std::time::Instant::now();
            times.retain(|t| now.duration_since(*t) < Duration::from_secs(60));
            if times.len() >= Self::RESPAWNS_PER_MINUTE {
                return Err(Error::Closed);
            }
            times.push(now);
        }
        let outcome = self.restart_child().await;
        let _ = self
            .core
            .respawned(
                &self.credentials,
                &self.grants.name,
                reason,
                if outcome.is_ok() {
                    "recovered"
                } else {
                    "failed"
                },
            )
            .await;
        outcome
    }
    async fn restart_child(&self) -> Result<()> {
        // Retire the old child completely before the new one takes the shared state.
        let _ = self.stop.lock().map_err(|_| Error::Io)?.send(true);
        let (monitor, reader, process) = (
            self.monitor.lock().map_err(|_| Error::Io)?.take(),
            self.reader.lock().map_err(|_| Error::Io)?.take(),
            self.process.lock().map_err(|_| Error::Io)?.take(),
        );
        if let Some(m) = monitor {
            m.abort();
            let _ = m.await;
        }
        if let Some(r) = reader {
            r.abort();
            let _ = r.await;
        }
        if let Some(p) = process {
            let _ = tokio::time::timeout(Duration::from_secs(10), p).await;
        }
        if let Ok(mut pending) = self.pending.lock() {
            for (_, call) in std::mem::take(&mut *pending) {
                let _ = call.response.send(Err(Error::Closed));
            }
        }
        if let Ok(mut t) = self.stderr_tail.lock() {
            t.clear();
        }
        let child = spawn_child(
            &self.spec,
            &self.containment,
            self.known_server,
            &self.stderr_tail,
            &self.closed,
        )?;
        *self.input.lock().await = child.input;
        self.closed.store(false, Ordering::SeqCst);
        self.handshaken.store(false, Ordering::Release);
        *self.stop.lock().map_err(|_| Error::Io)? = child.stop.clone();
        *self.monitor.lock().map_err(|_| Error::Io)? = Some(start_monitor(
            &self.credentials,
            &self.core,
            &self.grants.name,
            &child.stop,
            &self.closed,
        ));
        *self.process.lock().map_err(|_| Error::Io)? = Some(child.process);
        *self.reader.lock().map_err(|_| Error::Io)? = Some(tokio::spawn(receive_replies(
            child.output,
            self.input.clone(),
            self.pending.clone(),
            child.stop,
            self.closed.clone(),
        )));
        self.generation.fetch_add(1, Ordering::SeqCst);
        let params = self
            .init_params
            .lock()
            .map_err(|_| Error::Io)?
            .clone()
            .unwrap_or_else(|| {
                json!({"protocolVersion":"2025-06-18","capabilities":{},
                "clientInfo":{"name":"cortex-runtime","version":"1"}})
            });
        let handshake = async {
            let init = self
                .exchange(json!({"jsonrpc":"2.0","id":"cortex-runtime","method":"initialize","params":params}))
                .await?
                .ok_or(Error::Protocol)?;
            if init.get("result").is_none() {
                return Err(Error::Protocol);
            }
            self.exchange(json!({"jsonrpc":"2.0","method":"notifications/initialized"}))
                .await?;
            self.handshaken.store(true, Ordering::Release);
            Ok::<(), Error>(())
        };
        tokio::time::timeout(Duration::from_secs(20), handshake)
            .await
            .map_err(|_| Error::Unknown)??;
        if let Some(root) = &self.codebase_root {
            // The new server starts with an empty cache: index the checkout again, bounded.
            let _ = tokio::time::timeout(
                Duration::from_secs(10),
                self.exchange(
                    json!({"jsonrpc":"2.0","id":"cortex-runtime","method":"tools/call",
                    "params":{"name":"index_repository",
                    "arguments":{"repo_path":root,"mode":"fast","persistence":false}}}),
                ),
            )
            .await;
        }
        Ok(())
    }
    /// One runtime-owned `tools/call` on this live connection, outside the worker's grants
    /// and receipts. It takes the same exclusive admission as a worker's mutating call, so it
    /// never overlaps one, and it needs a connection the worker has already initialized.
    /// The reply is the call's `result`; it is never shown to the worker.
    pub async fn runtime_call(
        &self,
        name: &str,
        arguments: Value,
        deadline: Duration,
    ) -> Result<Value> {
        // The runtime yields to the worker: it never queues for exclusive admission (a
        // queued writer would hold back the worker's own calls behind it), it takes the
        // lane only while no worker call is running or waiting, and gives up at `deadline`.
        let began = tokio::time::Instant::now();
        let indexing = self.known_server && name == "index_repository";
        let _exclusive = loop {
            if self.closed.load(Ordering::SeqCst) {
                return Err(Error::Closed);
            }
            if began.elapsed() >= deadline {
                return Err(Error::Busy);
            }
            if let Ok(lane) = self.admission.try_write() {
                // A background index can be scheduled before initialization.
                // Wait for readiness without sending any speculative calls.
                if !indexing || self.handshaken.load(Ordering::Acquire) {
                    break lane;
                }
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        };
        if self.closed.load(Ordering::SeqCst) || !self.handshaken.load(Ordering::Acquire) {
            return Err(Error::Closed);
        }
        if indexing {
            tokio::time::timeout(
                deadline.saturating_sub(began.elapsed()),
                self.core.authorize(&self.credentials, &self.grants.name),
            )
            .await
            .map_err(|_| Error::Busy)??;
        }
        let log_start = self
            .codebase_index_log
            .as_ref()
            .filter(|_| indexing && !self.codebase_async_index_seen.load(Ordering::Acquire))
            .and_then(|log| log.checkpoint().map(|cursor| (log, cursor)));
        let request = json!({"jsonrpc":"2.0","id":"cortex-runtime","method":"tools/call",
            "params":{"name":name,"arguments":arguments}});
        let mut reply = tokio::time::timeout(
            deadline.saturating_sub(began.elapsed()),
            self.exchange(request),
        )
        .await
        .map_err(|_| {
            if indexing {
                // A late worker log record could belong to this timed-out call.
                self.codebase_async_index_seen
                    .store(true, Ordering::Release);
            }
            Error::Unknown
        })??
        .ok_or(Error::Protocol)?;
        let mut result = reply["result"].take();
        if indexing {
            annotate_runtime_index(&mut result, log_start);
        }
        Ok(result)
    }
    async fn dispatch(&self, request: Value) -> Result<Option<Value>> {
        let mut read_lane = if self.independent_read(&request) {
            Some(self.admission.read().await)
        } else {
            None
        };
        let _exclusive = if read_lane.is_none() || !self.independent_read(&request) {
            // Initialization or discovery may have changed while waiting in the queue.
            drop(read_lane.take());
            Some(self.admission.write().await)
        } else {
            None
        };
        let channel = self
            .core
            .authorize(&self.credentials, &self.grants.name)
            .await?;
        let method = request["method"].as_str().ok_or(Error::Invalid)?.to_owned();
        let id = request.get("id").cloned();
        if request["jsonrpc"] != "2.0"
            || id
                .as_ref()
                .is_some_and(|v| !v.is_string() && v.as_i64().is_none())
        {
            return Err(Error::Invalid);
        }
        let empty = match method.as_str() {
            "resources/list" => Some("resources"),
            "resources/templates/list" => Some("resourceTemplates"),
            "prompts/list" => Some("prompts"),
            _ => None,
        };
        if let Some(key) = empty {
            return Ok(id.map(|id| json!({"jsonrpc":"2.0","id":id,"result":{key:[]}})));
        }
        if !matches!(
            method.as_str(),
            "initialize"
                | "notifications/initialized"
                | "ping"
                | "tools/list"
                | "tools/call"
                | "notifications/cancelled"
        ) {
            return Err(Error::Forbidden);
        }
        if id.is_none()
            && !matches!(
                method.as_str(),
                "notifications/initialized" | "notifications/cancelled"
            )
        {
            return Err(Error::Forbidden);
        }
        if method == "tools/call" {
            let tool = request["params"]["name"].as_str().ok_or(Error::Invalid)?;
            if !self.grants.allowed_tools.contains(tool) {
                return Err(Error::Forbidden);
            }
            let params = &request["params"];
            let digests = CallDigests {
                params: format!(
                    "{:x}",
                    Sha256::digest(serde_json::to_vec(params).map_err(|_| Error::Invalid)?)
                ),
                arguments: params
                    .get("arguments")
                    .filter(|args| args.is_object())
                    .map(|args| {
                        let mut canonical = args.clone();
                        canonical.sort_all_objects();
                        let mut hash = Sha256::new();
                        hash.update(b"cortex:mcp-arguments:v1\0");
                        hash.update(serde_json::to_vec(&canonical).map_err(|_| Error::Invalid)?);
                        Ok::<_, Error>(format!("{:x}", hash.finalize()))
                    })
                    .transpose()?,
            };
            match self
                .core
                .reserve_tool(
                    &self.credentials,
                    &channel,
                    &self.grants.name,
                    id.clone().unwrap(),
                    digests,
                    tool,
                    self.grants.read_only_tools.contains(tool),
                )
                .await?
            {
                Reservation::Replay(reply) => {
                    self.core
                        .authorize(&self.credentials, &self.grants.name)
                        .await?;
                    return Ok(Some(reply));
                }
                Reservation::Unknown => return Err(Error::Unknown),
                Reservation::Dispatch => {}
            }
        }
        // A dropped future after dispatch fences this connection; never retry.
        let mut guard = ExchangeGuard {
            stop: self.stop.lock().map_err(|_| Error::Io)?.clone(),
            closed: &self.closed,
            fenced: &self.fenced,
            armed: true,
        };
        if method == "initialize" {
            if let Ok(mut p) = self.init_params.lock() {
                *p = Some(request["params"].clone());
            }
            self.readiness.store(STARTING, Ordering::Release);
            self.handshaken.store(false, Ordering::Release);
            self.listed_reads.write().map_err(|_| Error::Io)?.clear();
        }
        let observe_index = self.codebase_catalogue_json.load(Ordering::Acquire)
            && request["params"]["name"] == "index_repository";
        let indexed_root = self
            .codebase_root
            .as_ref()
            .filter(|_| observe_index)
            .map(|cwd| {
                request["params"]["arguments"]["repo_path"]
                    .as_str()
                    .map_or_else(|| cwd.clone(), |path| cwd.join(path))
            });
        let arguments = &request["params"]["arguments"];
        if observe_index && arguments["async"] == true {
            self.codebase_async_index_seen
                .store(true, Ordering::Release);
        }
        let log_start = self
            .codebase_index_log
            .as_ref()
            .filter(|_| {
                observe_index
                    && arguments["status"] != true
                    && !self.codebase_async_index_seen.load(Ordering::Acquire)
            })
            .and_then(|log| log.checkpoint().map(|cursor| (log, cursor)));
        let pattern_arguments = (self.known_server
            && method == "tools/call"
            && request["params"]["name"] == "search_graph")
            .then(|| request["params"]["arguments"].clone());
        let generation = self.generation.load(Ordering::SeqCst);
        let retry = (self.known_server && method == "tools/call").then(|| request.clone());
        let mut result = tokio::time::timeout(Self::CALL_DEADLINE, self.exchange(request))
            .await
            .map_err(|_| (Error::Unknown, "hung"))
            .and_then(|r| r.map_err(|e| (e, "exited")));
        if let (Err((error, reason)), Some(call)) = (&result, retry) {
            // A dead or hung server is restarted and the call retried once.
            if matches!(error, Error::Closed | Error::Io | Error::Unknown)
                && self.respawn(generation, reason).await.is_ok()
            {
                result = tokio::time::timeout(Self::CALL_DEADLINE, self.exchange(call))
                    .await
                    .map_err(|_| (Error::Unknown, "hung"))
                    .and_then(|r| r.map_err(|e| (e, "exited")));
            }
        }
        let mut reply = result.map_err(|(e, _)| e)?;
        self.core
            .authorize(&self.credentials, &self.grants.name)
            .await?;
        if method == "initialize" && self.known_server {
            self.codebase_catalogue_json.store(
                reply.as_ref().is_some_and(|reply| {
                    reply["result"]["serverInfo"]["name"] == "codebase-memory-mcp"
                        && matches!(
                            reply["result"]["serverInfo"]["version"].as_str(),
                            Some("0.12.1" | "0.13.0")
                        )
                }),
                Ordering::Release,
            );
        }
        if let (Some(arguments), Some(reply)) = (pattern_arguments.as_ref(), reply.as_mut()) {
            explain_codebase_pattern_refusal(arguments, reply);
        }
        if let Some(root) = indexed_root {
            if let Some(reply) = reply.as_mut() {
                if let Some(project) = aborted_index_project(reply) {
                    let catalogue = if self.grants.allowed_tools.contains("list_projects") {
                        tokio::time::timeout(
                            Duration::from_secs(2),
                            self.exchange(json!({
                                "jsonrpc":"2.0","id":0,"method":"tools/call",
                                "params":{"name":"list_projects","arguments":{
                                    "format":"json","limit":50,"detail":"stats"
                                }}
                            })),
                        )
                        .await
                        .ok()
                        .and_then(std::result::Result::ok)
                        .flatten()
                    } else {
                        None
                    };
                    self.core
                        .authorize(&self.credentials, &self.grants.name)
                        .await?;
                    let manifest_failed = self.generation.load(Ordering::SeqCst) == generation
                        && log_start
                            .and_then(|(log, cursor)| log.manifest_failed_since(cursor, &project))
                            == Some(true);
                    explain_index_abort(
                        reply,
                        &project,
                        &root,
                        catalogue.as_ref(),
                        manifest_failed,
                    );
                }
            }
        }
        if method == "initialize"
            && reply.as_ref().is_some_and(|reply| {
                reply["result"]["protocolVersion"].is_string()
                    && reply["result"]["serverInfo"]["name"] == "codebase-memory-mcp"
                    && reply["result"]["serverInfo"]["version"] == "0.10.8"
            })
        {
            self.readiness.store(INITIALIZED, Ordering::Release);
        }
        if method == "notifications/initialized" {
            self.handshaken.store(true, Ordering::Release);
        }
        if method == "notifications/initialized"
            && self.readiness.load(Ordering::Acquire) == INITIALIZED
        {
            self.readiness.store(READY, Ordering::Release);
        }
        if method == "tools/list" {
            let tools = reply
                .as_mut()
                .and_then(|v| v["result"]["tools"].as_array_mut())
                .ok_or(Error::Protocol)?;
            let mut names = BTreeSet::new();
            tools.retain(|t| {
                t["name"]
                    .as_str()
                    .is_some_and(|n| self.grants.allowed_tools.contains(n))
            });
            for t in tools {
                let name = t["name"].as_str().ok_or(Error::Protocol)?.to_owned();
                if !names.insert(name.clone()) || !t["inputSchema"].is_object() {
                    return Err(Error::Protocol);
                }
                if self.known_server {
                    describe_codebase_patterns(t);
                }
                if self.grants.always_load.contains(&name) {
                    if !t["_meta"].is_object() {
                        t["_meta"] = json!({})
                    }
                    t["_meta"]["anthropic/alwaysLoad"] = json!(true);
                }
            }
            *self.listed_reads.write().map_err(|_| Error::Io)? =
                names.into_iter().filter(|name| known_read(name)).collect();
        }
        if method == "tools/call" {
            self.core
                .complete(
                    &self.credentials,
                    &self.grants.name,
                    id.unwrap(),
                    reply.clone().ok_or(Error::Protocol)?,
                )
                .await?;
        }
        guard.armed = false;
        Ok(reply)
    }
    pub async fn shutdown(mut self) -> Result<()> {
        self.closed.store(true, Ordering::SeqCst);
        self.fenced.store(true, Ordering::SeqCst);
        if let Ok(stop) = self.stop.get_mut() {
            let _ = stop.send(true);
        }
        let monitor = self.monitor.get_mut().ok().and_then(Option::take);
        if let Some(m) = monitor {
            m.abort();
            let _ = m.await;
        }
        let reader = self.reader.get_mut().ok().and_then(Option::take);
        if let Some(reader) = reader {
            reader.abort();
            let _ = reader.await;
        }
        let process = self.process.get_mut().ok().and_then(Option::take);
        if let Some(p) = process {
            p.await.map_err(|_| Error::Io)??
        }
        Ok(())
    }
}
struct ExchangeGuard<'a> {
    stop: watch::Sender<bool>,
    closed: &'a AtomicBool,
    fenced: &'a AtomicBool,
    armed: bool,
}
impl Drop for ExchangeGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            self.fenced.store(true, Ordering::SeqCst);
            self.closed.store(true, Ordering::SeqCst);
            let _ = self.stop.send(true);
        }
    }
}
impl Handler for ExternalProxy {
    fn independent(&self, request: &Value) -> bool {
        self.independent_read(request)
    }

    fn authorize_independent_reply<'a>(&'a self, _request: &'a Value) -> FutureResult<'a, ()> {
        Box::pin(async move {
            self.core
                .authorize(&self.credentials, &self.grants.name)
                .await?;
            Ok(())
        })
    }

    fn handle<'a>(&'a self, request: Value) -> FutureResult<'a, Option<Value>> {
        Box::pin(async move {
            let id = request.get("id").cloned();
            match self.dispatch(request).await{
                Ok(reply)=>Ok(reply),
                Err(error)=>Ok(id.map(|id|json!({"jsonrpc":"2.0","id":id,"error":{"code":-32001,"message":error.to_string()}})))
            }
        })
    }
}
impl Drop for ExternalProxy {
    fn drop(&mut self) {
        self.fenced.store(true, Ordering::SeqCst);
        if let Ok(stop) = self.stop.get_mut() {
            let _ = stop.send(true);
        }
        if let Some(reader) = self.reader.get_mut().ok().and_then(Option::take) {
            reader.abort();
        }
        if let Some(m) = self.monitor.get_mut().ok().and_then(Option::take) {
            m.abort()
        }
    }
}

/// Whether a server's stderr shows it waits for the owner to sign in (OAuth), and the
/// sign-in address when one is printed. The address is returned only as a plain, bounded
/// `https` URL (no whitespace or control characters, at most 2048 bytes) taken from a line
/// that asks to authorize or sign in, or from an address that itself names `oauth` or
/// `authorize`. It is an in-memory value for the owner's browser, never a log or report.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SignInNeed {
    pub url: Option<String>,
}
/// Reads server stderr text for a sign-in requirement (see [`SignInNeed`]); `None` when it shows none.
pub fn sign_in_need(text: &str) -> Option<SignInNeed> {
    let mut url = None;
    let mut phrase = false;
    for line in text.lines() {
        let lower = line.to_ascii_lowercase();
        let asks = [
            "authorize this client",
            "please authorize",
            "sign-in for this server",
            "sign in for this server",
            "waiting for authorization",
            "authentication required",
            "please sign in",
            "please log in",
            "visit the following url",
            "open the following url",
        ]
        .iter()
        .any(|k| lower.contains(k));
        phrase |= asks;
        for word in line.split_whitespace() {
            let word = word.trim_matches(|c: char| {
                matches!(
                    c,
                    '"' | '\'' | '<' | '>' | '(' | ')' | '[' | ']' | ',' | ';' | '.'
                )
            });
            let Some(rest) = word.strip_prefix("https://") else {
                continue;
            };
            let host_ok = rest.split(['/', '?', '#']).next().is_some_and(|h| {
                !h.is_empty()
                    && h.bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b".-:".contains(&b))
            });
            let w = word.to_ascii_lowercase();
            let names_auth = w.contains("oauth") || w.contains("authorize");
            if host_ok
                && word.len() <= 2048
                && !word.chars().any(|c| c.is_control())
                && (asks || names_auth)
            {
                url = Some(word.to_owned());
                phrase = true;
            }
        }
    }
    phrase.then_some(SignInNeed { url })
}

/// A server started only to learn whether it is ready, and to hold a sign-in open: the
/// service sends one MCP `initialize` and watches for the answer. A server that waits for
/// the owner to sign in answers only after the sign-in completes, so keeping this process
/// alive lets its own local OAuth callback finish. It carries no channel and no tool grant.
pub struct SignInProbe {
    ready: Arc<AtomicBool>,
    closed: Arc<AtomicBool>,
    tail: Arc<std::sync::Mutex<String>>,
    stop: watch::Sender<bool>,
    task: Option<JoinHandle<()>>,
}
impl SignInProbe {
    pub async fn launch(
        spec: ExternalLaunch,
        containment: Option<Arc<dyn Containment>>,
    ) -> Result<Self> {
        spec.validate()?;
        let mut command = Command::new(&spec.executable);
        if let Some(containment) = containment {
            unsafe {
                command.pre_exec(move || containment.enter());
            }
        }
        let mut child = command
            .args(&spec.args)
            .current_dir(&spec.cwd)
            .env_clear()
            .envs(spec.environment)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .process_group(0)
            .kill_on_drop(true)
            .spawn()?;
        let pid = child.id().ok_or(Error::Io)?;
        let mut input = child.stdin.take().ok_or(Error::Io)?;
        let mut output = BufReader::new(child.stdout.take().ok_or(Error::Io)?);
        let mut stderr = child.stderr.take().ok_or(Error::Io)?;
        let (stop, mut stopping) = watch::channel(false);
        let ready = Arc::new(AtomicBool::new(false));
        let closed = Arc::new(AtomicBool::new(false));
        let tail: Arc<std::sync::Mutex<String>> = Arc::default();
        let (r, c, t) = (ready.clone(), closed.clone(), tail.clone());
        let task = tokio::spawn(async move {
            let drain = tokio::spawn(async move {
                let mut b = [0u8; 8192];
                while let Ok(n) = stderr.read(&mut b).await {
                    if n == 0 {
                        break;
                    }
                    if let Ok(mut text) = t.lock() {
                        text.push_str(&String::from_utf8_lossy(&b[..n]));
                        if text.len() > 16384 {
                            let cut = text.len() - 16384;
                            let cut = (cut..text.len())
                                .find(|i| text.is_char_boundary(*i))
                                .unwrap_or(text.len());
                            text.drain(..cut);
                        }
                    }
                }
            });
            let ask = json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"cortex-sign-in-check","version":"1"}}});
            let talk = async {
                wire::write_frame(&mut input, &ask).await.ok()?;
                loop {
                    let reply = wire::read_frame(&mut output).await.ok()??;
                    if reply.get("method").is_none() && reply.get("id") == Some(&json!(1)) {
                        return reply.get("result").is_some().then_some(());
                    }
                }
            };
            tokio::select! {
                answered = talk => {
                    if answered.is_some() {
                        r.store(true, Ordering::SeqCst);
                    }
                }
                _ = child.wait() => {}
                _ = stopping.changed() => {}
            }
            c.store(true, Ordering::SeqCst);
            unsafe {
                libc::kill(-(pid as i32), libc::SIGKILL);
            }
            let _ = child.wait().await;
            let _ = drain.await;
        });
        Ok(Self {
            ready,
            closed,
            tail,
            stop,
            task: Some(task),
        })
    }
    /// The server answered `initialize`: it is signed in and working.
    pub fn ready(&self) -> bool {
        self.ready.load(Ordering::SeqCst)
    }
    /// The process has ended (or was stopped).
    pub fn exited(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }
    /// What the server's stderr says about signing in so far.
    pub fn sign_in(&self) -> Option<SignInNeed> {
        sign_in_need(&self.tail.lock().ok()?)
    }
    /// Ends the process and its group and waits for it.
    pub async fn shutdown(mut self) {
        let _ = self.stop.send(true);
        if let Some(task) = self.task.take() {
            let _ = task.await;
        }
    }
}
impl Drop for SignInProbe {
    fn drop(&mut self) {
        let _ = self.stop.send(true);
    }
}

#[cfg(test)]
mod sign_in_tests {
    use super::sign_in_need;
    #[test]
    fn mcp_remote_authorization_line_gives_the_address() {
        let text = "[1] Using transport\nPlease authorize this client by visiting: https://kling.ai/oauth/authorize?state=abc&x=1\n";
        let need = sign_in_need(text).unwrap();
        assert_eq!(
            need.url.as_deref(),
            Some("https://kling.ai/oauth/authorize?state=abc&x=1")
        );
    }
    #[test]
    fn an_oauth_address_alone_and_a_phrase_alone_count() {
        assert!(
            sign_in_need("open https://id.example/oauth/authorize?c=1 now")
                .unwrap()
                .url
                .is_some()
        );
        assert_eq!(
            sign_in_need("This instance is running the sign-in for this server")
                .unwrap()
                .url,
            None
        );
    }
    #[test]
    fn ordinary_output_and_unsafe_addresses_do_not_count() {
        assert!(sign_in_need("listening on https://example.com/docs\nready").is_none());
        assert!(sign_in_need("").is_none());
        let n =
            sign_in_need("Please authorize: http://x.test/oauth/authorize and https://bad_host/a")
                .unwrap();
        assert_eq!(n.url, None);
    }
}

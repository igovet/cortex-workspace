//! One short model text (a task title, a commit message, a pull request text)
//! through an ordinary ACP engine session, off the task lifecycle.
//!
//! The launch is the route's [`crate::native_routes::SelectedRoute::session_launch`],
//! the same hardened launch every engine session uses: a cleared environment with
//! the real `HOME` and the connection's own native directory, and for Codex the
//! pinned native launcher, which turns every owner MCP server off, checks that
//! with `codex mcp list` and the disabled features with `codex features list`
//! before App Server starts (`native_codex_runtime::verify`), and gives App
//! Server only a non-persistent trust layer. A Codex route without that launcher
//! is refused, never run unchecked.
//!
//! The session works in an empty private scratch directory that is removed
//! afterwards, gets no ACP MCP servers, is set to the route's model, the route's
//! parameters and the engine's read-only mode (`read-only` or `plan`; an engine
//! offering neither is refused), and receives one text prompt. Every permission
//! request is answered with the reject option, or cancelled when none is
//! offered, and makes the answer unusable; so does any tool call. Only the
//! session's `agent_message_chunk` text is kept. The whole run is bounded by its
//! budget, then the engine is shut down and its process group reaped. Nothing is
//! written to a project store, no runtime task or channel exists, and the
//! session is never shown in a task's history.
//!
//! [`side_answer`] is the same run for the task side chat and questions about a
//! result, with two differences: on Claude it works in the task's checkout and
//! offers only Claude Code's native read tools (Read, Grep, Glob), still
//! read-only and without MCP, shell, edit, network or delegation tools (see its
//! documentation); and a refused tool call or permission request does not make
//! the answer unusable: the model is told no and answers without it.
use cortex_engine::{
    engine::{Engine, Event, PermissionDecision, PermissionPolicy},
    environment::{EngineKind, LaunchSpec},
    FutureResult,
};
use serde_json::Value;
use std::{
    collections::BTreeMap,
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::Duration,
};
use tokio::{sync::Semaphore, time::Instant};

/// The machine-level settings assistant's engine run (its own MCP tool channel).
pub mod assistant;

/// The longest answer kept.
const MAX_ANSWER: usize = 64 * 1024;
/// The run budget starts only after all admission gates clear.
const ADMISSION_WAIT: Duration = Duration::from_secs(120);
pub(crate) const MAX_TEXT_RUNS: usize = 2;
static TEXT_RUNS: Semaphore = Semaphore::const_new(MAX_TEXT_RUNS);
/// One ACP request inside the run (initialize, session/new, configure).
const STEP: Duration = Duration::from_secs(15);

/// Denies everything and remembers that it was asked. A side-chat session (`.1`)
/// is allowed the tools of its own read-only project files server only.
struct DenyAll(Arc<AtomicBool>, bool);
impl PermissionPolicy for DenyAll {
    fn authority(&self) -> FutureResult<'_, ()> {
        Box::pin(async { Ok(()) })
    }
    fn decide<'a>(
        &'a self,
        _: &'a str,
        _: &'a Value,
        _: u64,
        request: &'a Value,
    ) -> FutureResult<'a, PermissionDecision> {
        if self.1 && side_files_call(&request["toolCall"]) {
            if let Some(allow) = cortex_engine::permission::allow_option(request) {
                return Box::pin(async move { Ok(PermissionDecision::Selected(allow)) });
            }
        }
        self.0.store(true, Ordering::SeqCst);
        let reject = cortex_engine::permission::reject_option(request);
        Box::pin(async move {
            Ok(match reject {
                Some(option) => PermissionDecision::Selected(option),
                None => PermissionDecision::Cancelled,
            })
        })
    }
}

/// An empty private directory below the project's own `.tmp` (never the system `/tmp`),
/// removed with everything in it when dropped.
struct Scratch(PathBuf);
impl Scratch {
    fn new(project: &std::path::Path) -> std::io::Result<Self> {
        Ok(Self(cortex_core::project_tmp::scratch(
            project,
            "short-text",
        )?))
    }
}
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// The engine's built-in read-only mode, matched by its exact value. Once the
/// native Codex launcher defines the worker permission profile, codex-acp
/// (2.6.0) groups its mode list (`sandbox-modes` holding `read-only` and the
/// other built-in modes, `permission-profiles` holding
/// `permission-profile:cortex-workspace`), so the values are searched inside
/// groups too. Only the exact built-in value is taken, never a profile mode:
/// codex-acp sends `read-only` as a per-turn `readOnly` sandbox policy with
/// approval on request, whatever `default_permissions` the launch layers set.
fn read_only_mode(options: &Value) -> Option<&'static str> {
    fn listed(values: &Value, mode: &str) -> bool {
        values.as_array().is_some_and(|values| {
            values.iter().any(|v| {
                v["value"] == mode || (v.get("group").is_some() && listed(&v["options"], mode))
            })
        })
    }
    ["read-only", "plan"].into_iter().find(|m| {
        options.as_array().is_some_and(|a| {
            a.iter()
                .any(|o| o["id"] == "mode" && listed(&o["options"], m))
        })
    })
}

/// How often a short text that found the single engine-start slot taken asks again.
const START_RETRY: Duration = Duration::from_millis(100);
/// The most a short text waits for that slot: another engine start (a title
/// draft, the task's own start) normally holds it for a few seconds.
const START_WAIT: Duration = Duration::from_secs(10);

/// The permit to start one interactive side-answer engine. A taken engine-start slot is waited
/// for, bounded by half the run's budget and [`START_WAIT`]. A memory refusal
/// stays immediate here so a side chat keeps its interactive bound.
async fn engine_start_slot(
    budget: Duration,
) -> Result<crate::native_resources::Permit, &'static str> {
    wait_for_start_slot(budget, crate::native_resources::auxiliary_engine).await
}

async fn wait_for_start_slot<T>(
    budget: Duration,
    mut try_acquire: impl FnMut() -> Result<T, &'static str>,
) -> Result<T, &'static str> {
    let deadline = tokio::time::Instant::now() + START_WAIT.min(budget / 2);
    loop {
        match try_acquire() {
            Err("engine_start_busy") if tokio::time::Instant::now() < deadline => {
                tokio::time::sleep(START_RETRY).await;
            }
            other => return other,
        }
    }
}

/// Wait for a local title/draft permit before acquiring any provider or host
/// lease. Use the same deadline for the remaining admission gates and keep the
/// permit through the run and its teardown.
pub(crate) async fn with_text_capacity<T>(
    capacity: &Semaphore,
    run: impl AsyncFnOnce(Instant) -> Result<T, &'static str>,
) -> Result<T, &'static str> {
    let deadline = Instant::now() + ADMISSION_WAIT;
    let _permit = tokio::time::timeout_at(deadline, capacity.acquire())
        .await
        .map_err(|_| "short_text_capacity_timeout")?
        .map_err(|_| "resource_admission_unavailable")?;
    // A permit and the timer can become ready on the same poll.
    if Instant::now() >= deadline {
        return Err("short_text_capacity_timeout");
    }
    run(deadline).await
}

/// One prompt on `launch` with `model` and `parameters`. The answer text, or the
/// reason there is none: `codex_hardening_unavailable`, `no_private_directory`,
/// `short_text_capacity_timeout`, `engine_start_busy`, `waiting_for_memory`, `waiting_for_cpu`,
/// `resource_admission_unavailable`,
/// `engine_unavailable`, `engine_initialize_failed`, `engine_session_failed`,
/// `engine_configuration_failed`, `engine_failed`, `no_read_only_mode`, `timeout`,
/// `permission_requested`, `tool_call`, `model_refused`, `no_answer`.
pub async fn complete(
    launch: LaunchSpec,
    model: &str,
    parameters: &BTreeMap<String, String>,
    prompt: &str,
    budget: Duration,
) -> Result<String, &'static str> {
    let system = editorial_system("Generate the requested short editable text. Use the supplied context. Respond with text only.");
    with_text_capacity(&TEXT_RUNS, async |deadline| {
        turn(
            launch,
            model,
            parameters,
            &system,
            prompt,
            budget,
            Run::Text(deadline),
        )
        .await
    })
    .await
}

/// What a run answers, and so which tool calls it tolerates.
#[derive(Clone, Copy)]
enum Run<'a> {
    /// A short machine text: any tool call or permission request makes it unusable.
    Text(Instant),
    /// Strict like a machine text, but with interactive admission bounds.
    InteractiveText,
    /// An owner's side question, reading the given checkout or (`None`) only its
    /// prompt. A refused tool call or permission request is told no and the
    /// model answers without it; only a tool call that is not read-only and was
    /// reported as completed makes the answer unusable.
    Owner(Option<&'a std::path::Path>),
}

/// Add the canonical skill without introducing task-role instructions.
fn editorial_system(system: &str) -> String {
    let skill = include_str!("../../../skills/editorial-self-check/SKILL.md");
    let body = skill
        .split_once("\n---\n")
        .map(|(_, body)| body.trim())
        .unwrap_or(skill);
    format!("{system}\n\nApply the following only within the requested language, output format and length limits; those requirements take precedence.\n\n{body}")
}

/// A human-facing side-chat answer without project file access (an engine
/// without a side-chat file reader). Its session offers no built-in tools on
/// Claude; a tool call that is refused is told no and the model answers without
/// it, as in [`side_answer`].
pub async fn side_result_answer(
    launch: LaunchSpec,
    model: &str,
    parameters: &BTreeMap<String, String>,
    system: &str,
    prompt: &str,
    budget: Duration,
) -> Result<String, &'static str> {
    let system = editorial_system(system);
    turn(
        launch,
        model,
        parameters,
        &system,
        prompt,
        budget,
        Run::Owner(None),
    )
    .await
}

/// An interactive worker-question translation keeps its separate caller deadline.
pub async fn result_answer(
    launch: LaunchSpec,
    model: &str,
    parameters: &BTreeMap<String, String>,
    system: &str,
    prompt: &str,
    budget: Duration,
) -> Result<String, &'static str> {
    turn(
        launch,
        model,
        parameters,
        system,
        prompt,
        budget,
        Run::InteractiveText,
    )
    .await
}

/// One tool-free classifier prompt, with the same admission as a title draft.
pub async fn classify(
    launch: LaunchSpec,
    model: &str,
    parameters: &BTreeMap<String, String>,
    system: &str,
    prompt: &str,
    budget: Duration,
) -> Result<String, &'static str> {
    turn(
        launch,
        model,
        parameters,
        system,
        prompt,
        budget,
        Run::Text(Instant::now() + ADMISSION_WAIT),
    )
    .await
}

/// Native Claude Code tools a side-chat session also goes without: it reads
/// the checkout and nothing else, so it fetches and searches no network.
pub const SIDE_CHAT_DISALLOWED_TOOLS: &[&str] = &["WebFetch", "WebSearch"];

/// The only built-in Claude Code tools a side-chat session that reads the
/// checkout is offered (`_meta.claudeCode.options.tools`, the explicit tool set
/// of the pinned claude-agent-acp): every other built-in tool, the tool search
/// and its deferred tools included, does not exist in the session, so the model
/// cannot try a tool that is not read-only. A session without file access gets
/// an empty set.
pub const SIDE_CHAT_CLAUDE_TOOLS: &[&str] = &["Read", "Grep", "Glob"];

/// Whether a side-chat run on `engine` reads the checkout: Claude through its
/// native Read, Grep and Glob, Codex (whose native shell is off) through the
/// session's own read-only project files server ([`crate::side_chat_files`]).
pub fn side_chat_reads_files(engine: EngineKind) -> bool {
    matches!(engine, EngineKind::Claude | EngineKind::Codex)
}

/// A tool call (or a permission request's `toolCall`) of the side chat's own
/// read-only project files server.
fn side_files_call(call: &Value) -> bool {
    let server = crate::side_chat_files::SERVER;
    let named = |v: &Value| {
        v.as_str().is_some_and(|n| {
            n.starts_with(&format!("mcp__{server}__"))
                || n.starts_with(&format!("mcp.{server}."))
                || n.starts_with(&format!("{server}."))
        })
    };
    let raw = call
        .get("rawInput")
        .or_else(|| call.get("raw_input"))
        .unwrap_or(&Value::Null);
    raw["server"] == server
        || named(&call["name"])
        || named(&call["title"])
        || named(&call["_meta"]["claudeCode"]["toolName"])
}

/// One side-chat answer: [`complete`]'s hardened, read-only session with its
/// own `system` instructions, reading the task's `checkout`.
///
/// On Claude the session works in `checkout` (Claude Code's native Read, Grep
/// and Glob read it without asking; Cortex private stores stay denied,
/// credential files and every path outside the checkout ask, and every such
/// request is rejected; Bash, Edit, Write and the other mutating or delegating
/// tools, plus WebFetch and WebSearch, are removed from the session).
///
/// On Codex the session works in a private scratch directory and its App
/// Server gets exactly one MCP server, the read-only project files server of
/// [`crate::side_chat_files`] rooted at `checkout`, through the hardened
/// launcher's verified relay layers (never ACP `session/new` servers); its
/// permission requests are allowed, every other one is rejected.
///
/// On both, `read` and `search` calls and calls of that server are accepted.
/// Any other tool call is refused (the tool does not exist in the session, or
/// its permission request is answered no): the model gets that tool error and
/// keeps answering, so one refused call never drops the answer. Only a call that
/// is not read-only and is nevertheless reported as completed makes the answer
/// unusable (`tool_call`): the session's read-only guarantee was not kept. A
/// rejected permission request does not: the model is told no and answers
/// without that file.
pub async fn side_answer(
    launch: LaunchSpec,
    model: &str,
    parameters: &BTreeMap<String, String>,
    system: &str,
    prompt: &str,
    budget: Duration,
    checkout: &std::path::Path,
) -> Result<String, &'static str> {
    if !checkout.is_absolute() || !checkout.is_dir() {
        return Err("no_checkout");
    }
    let system = editorial_system(system);
    turn(
        launch,
        model,
        parameters,
        &system,
        prompt,
        budget,
        Run::Owner(Some(checkout)),
    )
    .await
}

async fn turn(
    mut launch: LaunchSpec,
    model: &str,
    parameters: &BTreeMap<String, String>,
    system: &str,
    prompt: &str,
    budget: Duration,
    run: Run<'_>,
) -> Result<String, &'static str> {
    let (admission_deadline, owner, checkout) = match run {
        Run::Text(deadline) => (Some(deadline), false, None),
        Run::InteractiveText => (None, false, None),
        Run::Owner(checkout) => (None, true, checkout),
    };
    if launch.engine == EngineKind::Codex && launch.codex_launcher.is_none() {
        return Err("codex_hardening_unavailable");
    }
    // OpenCode runs the one `cortex` agent every Cortex launch configures, whose
    // native file and web tools ask (`opencode_config_content`): the deny-all policy below
    // rejects each request, so a tool-using answer is unusable like on the other
    // engines. It has no read-only mode to select and no side-chat file server.
    let opencode = launch.engine == EngineKind::OpenCode;
    if opencode && checkout.is_some() {
        return Err("engine_unavailable");
    }
    // The route was resolved for the project folder: its `.tmp` holds every scratch.
    let project = launch.cwd.clone();
    let scratch = Scratch::new(&project).map_err(|_| "no_private_directory")?;
    let claude = launch.engine == EngineKind::Claude;
    let codex = launch.engine == EngineKind::Codex;
    // A Claude side chat reads in the checkout; everything else works in the scratch.
    let side = checkout.is_some();
    let reading = checkout
        .filter(|_| claude)
        .map(std::path::Path::to_path_buf);
    if let Some(checkout) = checkout.filter(|_| codex) {
        let server = crate::side_chat_files::entry(checkout).ok_or("no_file_server")?;
        let launcher = launch
            .codex_launcher
            .take()
            .ok_or("codex_hardening_unavailable")?;
        launch.codex_launcher = Some(launcher.with_mcp_servers(vec![server]));
    }
    // Codex's code mode does not list MCP tools in any tool description: say where they are.
    let codex_system;
    let system = if side && codex {
        codex_system = format!(
            "{system}\n\n{}",
            crate::side_chat_files::codex_cheat_sheet()
        );
        codex_system.as_str()
    } else {
        system
    };
    let cwd = reading.clone().unwrap_or_else(|| scratch.0.clone());
    launch.cwd = cwd.clone();
    let asked = Arc::new(AtomicBool::new(false));
    let prompt_dir = Scratch::new(&project).map_err(|_| "no_private_directory")?;
    let path = prompt_dir.0.join("model-instructions.md");
    if codex || opencode {
        use std::{io::Write, os::unix::fs::OpenOptionsExt};
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
            .and_then(|mut f| f.write_all(if opencode { system.trim() } else { system }.as_bytes()))
            .map_err(|_| "no_private_directory")?;
    }
    // Owner-set provider/model slots and request rate still apply. Machine text
    // uses the remaining admission time and does not claim host priority
    // while it is blocked by provider policy.
    let provider_deadline = || match admission_deadline {
        Some(deadline) if Instant::now() >= deadline => Err("engine_start_busy"),
        Some(deadline) => Ok(deadline),
        None => Ok(Instant::now() + budget / 2),
    };
    let slot_identity = (launch.engine.name(), model);
    let slot_home = launch.native_home.clone();
    let _session_slot = tokio::time::timeout_at(
        provider_deadline()?,
        crate::native_slots::admit_session(
            &slot_home,
            slot_identity.0,
            slot_identity.1,
            || None,
            |_| {},
        ),
    )
    .await
    .map_err(|_| "engine_start_busy")?
    .map_err(|_| "resource_admission_unavailable")?;
    tokio::time::timeout_at(
        provider_deadline()?,
        crate::native_slots::admit_request(&slot_home, slot_identity.0, slot_identity.1),
    )
    .await
    .map_err(|_| "engine_start_busy")?
    .map_err(|_| "resource_admission_unavailable")?;
    let startup = match admission_deadline {
        Some(deadline) => crate::native_resources::short_text_engine_until(deadline).await?,
        None => engine_start_slot(budget).await?,
    };
    // A synchronous host sample may have crossed the admission deadline.
    if admission_deadline.is_some_and(|deadline| Instant::now() >= deadline) {
        return Err("engine_start_busy");
    }
    let run_deadline = admission_deadline.map(|_| Instant::now() + budget);
    let connect = Engine::launch_with_model_instructions(
        launch,
        Arc::new(DenyAll(asked.clone(), side)),
        (codex || opencode).then_some(path.as_path()),
    );
    let engine = match run_deadline {
        Some(deadline) => tokio::time::timeout_at(deadline, connect)
            .await
            .map_err(|_| "timeout")?,
        None => connect.await,
    }
    .map_err(|_| "engine_unavailable")?;
    let step = STEP.min(budget);
    let mut timeout_code = "engine_initialize_failed";
    let turn = async {
        engine.initialize(step).await.map_err(|_| timeout_code)?;
        let meta = claude.then(|| {
            let mut meta = crate::native_engine_policy::claude_session_meta();
            meta["systemPrompt"] = Value::from(system);
            if owner {
                if let Some(tools) = meta["claudeCode"]["options"]["disallowedTools"].as_array_mut()
                {
                    tools.extend(SIDE_CHAT_DISALLOWED_TOOLS.iter().map(|t| Value::from(*t)));
                }
                let offered: &[&str] = if side { SIDE_CHAT_CLAUDE_TOOLS } else { &[] };
                meta["claudeCode"]["options"]["tools"] = Value::from(offered.to_vec());
            }
            meta
        });
        timeout_code = "engine_session_failed";
        let session = engine
            .start_session_with_meta(&cwd, vec![], meta, step)
            .await
            .map_err(|_| timeout_code)?;
        drop(startup);
        timeout_code = "engine_configuration_failed";
        engine
            .configure(&session, "model", model, step)
            .await
            .map_err(|_| timeout_code)?;
        for (key, value) in parameters {
            if key != "mode" {
                engine
                    .configure(&session, key, value, step)
                    .await
                    .map_err(|_| timeout_code)?;
            }
        }
        if !opencode {
            let mode = read_only_mode(&session.config_options()).ok_or("no_read_only_mode")?;
            engine
                .configure(&session, "mode", mode, step)
                .await
                .map_err(|_| timeout_code)?;
        }
        timeout_code = "timeout";
        let mut text = String::new();
        let mut acted = false;
        // Read and search calls a side chat made, by id; their updates may omit the kind.
        let mut reads = std::collections::BTreeSet::<String>::new();
        let mut collect = |params: &Value| {
            let update = &params["update"];
            match update["sessionUpdate"].as_str() {
                Some("agent_message_chunk") if update["content"]["type"] == "text" => {
                    if text.len() <= MAX_ANSWER {
                        text.push_str(update["content"]["text"].as_str().unwrap_or(""));
                    }
                }
                Some(kind @ ("tool_call" | "tool_call_update")) if owner => {
                    let id = update["toolCallId"].as_str().unwrap_or("").to_owned();
                    // The project files server only reads, whatever kind the engine gives its calls.
                    let read = matches!(update["kind"].as_str(), Some("read" | "search"));
                    match update.get("kind").filter(|k| !k.is_null()) {
                        _ if side && side_files_call(update) && !id.is_empty() => {
                            reads.insert(id);
                        }
                        Some(_) if side && read && !id.is_empty() => {
                            reads.insert(id);
                        }
                        None if kind == "tool_call_update" && reads.contains(&id) => {}
                        // A call that is not read-only and still ran: the guarantee was not kept.
                        _ if update["status"] == "completed" => acted = true,
                        // Refused (a removed tool, a permission answered no) or not run:
                        // the model gets the tool error and keeps answering.
                        _ => {}
                    }
                }
                Some("tool_call" | "tool_call_update") => acted = true,
                _ => {}
            }
        };
        let pending = engine.prompt(&session, prompt);
        tokio::pin!(pending);
        let reply = loop {
            tokio::select! {
                // A reply already delivered by the reader precedes its close marker.
                biased;
                reply = &mut pending => break reply,
                event = engine.next_event() => match event {
                    Some(Event::Update(params)) => collect(&params),
                    Some(Event::TransportClosed) | None => break Err(cortex_engine::Error::Closed),
                    _ => {}
                }
            }
        };
        for event in engine.drain_events().await {
            if let Event::Update(params) = event {
                collect(&params);
            }
        }
        if let Err(error) = &reply {
            crate::native_slots::observe_error(&slot_home, slot_identity.0, slot_identity.1, error);
        }
        let reply = reply.map_err(|_| "engine_failed")?;
        // An owner answer's rejected request (a credential file, a path outside
        // the checkout, a tool that is not read-only) was answered no; the model
        // answers without it.
        if asked.load(Ordering::SeqCst) && !owner {
            return Err("permission_requested");
        }
        if acted {
            return Err("tool_call");
        }
        if reply["stopReason"] != "end_turn" {
            return Err("model_refused");
        }
        let text = text.trim().to_owned();
        if text.is_empty() || text.len() > MAX_ANSWER {
            return Err("no_answer");
        }
        Ok(text)
    };
    let outcome = tokio::time::timeout_at(
        run_deadline.unwrap_or_else(|| Instant::now() + budget),
        turn,
    )
    .await;
    let _ = engine.shutdown().await;
    drop(scratch);
    outcome.unwrap_or(Err(timeout_code))
}

#[cfg(test)]
mod tests {
    use super::{
        read_only_mode, wait_for_start_slot, with_text_capacity, ADMISSION_WAIT, MAX_TEXT_RUNS,
        START_RETRY,
    };
    use serde_json::json;
    use std::{
        cell::Cell,
        future::Future,
        task::{Context, Poll, Waker},
        time::Duration,
    };
    use tokio::{sync::Semaphore, time::Instant};

    #[tokio::test(start_paused = true)]
    async fn title_and_draft_capacity_queues_two_active_runs_and_returns_permits() {
        let capacity = Semaphore::new(MAX_TEXT_RUNS);
        let active = Cell::new(0);
        let hold = async |_| {
            active.set(active.get() + 1);
            std::future::pending::<Result<(), &'static str>>().await
        };
        let mut cx = Context::from_waker(Waker::noop());
        let mut first = Box::pin(with_text_capacity(&capacity, hold));
        let mut second = Box::pin(with_text_capacity(&capacity, hold));
        assert!(first.as_mut().poll(&mut cx).is_pending());
        assert!(second.as_mut().poll(&mut cx).is_pending());
        assert_eq!(active.get(), 2);

        let started = Instant::now();
        let never_run = async |_| -> Result<(), &'static str> { panic!("expired attempt ran") };
        assert_eq!(
            with_text_capacity(&capacity, never_run).await,
            Err("short_text_capacity_timeout")
        );
        assert!(started.elapsed() >= ADMISSION_WAIT);
        assert!(started.elapsed() < ADMISSION_WAIT + Duration::from_secs(1));

        let mut at_deadline = Box::pin(with_text_capacity(&capacity, never_run));
        assert!(at_deadline.as_mut().poll(&mut cx).is_pending());
        tokio::time::advance(ADMISSION_WAIT).await;
        drop(first);
        assert_eq!(at_deadline.await, Err("short_text_capacity_timeout"));

        assert_eq!(
            with_text_capacity(&capacity, async |_| Ok(())).await,
            Ok(())
        );
        assert_eq!(capacity.available_permits(), 1);
        drop(second);
        assert_eq!(capacity.available_permits(), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn title_and_draft_host_wait_uses_the_time_left_after_capacity() {
        use std::os::{
            linux::net::SocketAddrExt,
            unix::net::{SocketAddr, UnixDatagram},
        };

        let namespace = format!("capacity-budget-{}", std::process::id());
        let address = SocketAddr::from_abstract_name(format!("{namespace}.engine.0")).unwrap();
        let _host_slot = UnixDatagram::bind_addr(&address).unwrap();
        let capacity = Semaphore::new(MAX_TEXT_RUNS);
        let held = capacity.acquire_many(MAX_TEXT_RUNS as u32).await.unwrap();
        let started = Instant::now();
        let mut wait = Box::pin(with_text_capacity(&capacity, async |deadline| {
            assert_eq!(deadline, started + ADMISSION_WAIT);
            crate::native_resources::short_text_admission_fixture(
                &namespace,
                || panic!("sampled memory with no startup slot"),
                deadline,
            )
            .await
            .map(drop)
        }));
        assert!(wait
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
            .is_pending());
        tokio::time::advance(Duration::from_secs(90)).await;
        drop(held);

        assert_eq!(wait.await, Err("engine_start_busy"));
        assert!(started.elapsed() >= ADMISSION_WAIT);
        assert!(started.elapsed() < ADMISSION_WAIT + Duration::from_secs(1));
        assert_eq!(capacity.available_permits(), 2);
    }

    /// A title draft and the task's classification start their engines together and
    /// share the one engine-start slot: the later one waits for the earlier one's
    /// start (bounded) instead of failing it, and still reports a slot that stays
    /// taken as `engine_start_busy`, never as an engine failure.
    #[tokio::test(start_paused = true)]
    async fn a_taken_engine_start_slot_is_waited_for_within_its_bound() {
        let started = Instant::now();
        assert_eq!(
            wait_for_start_slot::<()>(Duration::from_secs(1), || Err("engine_start_busy")).await,
            Err("engine_start_busy")
        );
        assert!(started.elapsed() >= Duration::from_millis(500));
        assert!(started.elapsed() < Duration::from_millis(500) + START_RETRY);

        let held = Cell::new(true);
        let waiter = wait_for_start_slot(Duration::from_secs(20), || {
            if held.get() {
                Err("engine_start_busy")
            } else {
                Ok(())
            }
        });
        tokio::pin!(waiter);
        assert_eq!(
            waiter
                .as_mut()
                .poll(&mut Context::from_waker(Waker::noop())),
            Poll::Pending
        );
        let released = Instant::now();
        held.set(false);
        assert_eq!(waiter.await, Ok(()));
        assert!(released.elapsed() >= START_RETRY);
        assert!(released.elapsed() < START_RETRY * 2);

        let started = Instant::now();
        assert_eq!(
            wait_for_start_slot::<()>(Duration::from_secs(20), || Err("waiting_for_memory")).await,
            Err("waiting_for_memory")
        );
        assert_eq!(started.elapsed(), Duration::ZERO);
    }

    /// The built-in read-only mode is found in codex-acp's (2.6.0) flat mode list
    /// and in the grouped one it reports once the launcher defines the worker
    /// permission profile (shapes observed with the bundled codex-acp 2.6.0 and
    /// Codex 0.166.0); a profile mode is never taken for it.
    #[test]
    fn read_only_mode_is_the_built_in_value_in_flat_and_grouped_lists() {
        let built_in = ["read-only", "workspace-write", "agent", "agent-full-access"]
            .map(|v| json!({"value": v, "name": v}));
        let flat = json!([{"id":"model","options":[{"value":"read-only"}]},
            {"id":"mode","type":"select","currentValue":"agent","options":built_in}]);
        assert_eq!(read_only_mode(&flat), Some("read-only"));
        let grouped = json!([{"id":"mode","type":"select","currentValue":"agent","options":[
            {"group":"sandbox-modes","name":"Sandbox Modes","options":built_in},
            {"group":"permission-profiles","name":"Permission Profiles",
             "options":[{"value":"permission-profile:cortex-workspace","name":"cortex-workspace"}]}]}]);
        assert_eq!(read_only_mode(&grouped), Some("read-only"));
        // Claude's `plan` stays the fallback.
        let plan = json!([{"id":"mode","options":[{"value":"default"},{"value":"plan"}]}]);
        assert_eq!(read_only_mode(&plan), Some("plan"));
        // Wide modes only, a profile named like a read-only mode, or a value
        // outside the mode option: none is a read-only mode.
        for options in [
            json!([{"id":"mode","options":[{"value":"agent"},{"value":"agent-full-access"}]}]),
            json!([{"id":"mode","options":[{"group":"permission-profiles","options":[
                {"value":"permission-profile:read-only"},{"value":"permission-profile::read-only"}]}]}]),
            json!([{"id":"mode","options":[{"group":"sandbox-modes","options":[{"value":"agent"}]}]},
                {"id":"other","options":[{"value":"read-only"}]}]),
            json!([{"id":"mode","options":[{"value":"agent","options":[{"value":"read-only"}]}]}]),
        ] {
            assert_eq!(read_only_mode(&options), None, "{options}");
        }
    }
}

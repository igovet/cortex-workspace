//! The machine-level settings assistant's engine run: one hardened ACP session
//! on the route the automatic selection chose, with exactly one MCP server, the
//! assistant's own tool channel.
//!
//! The channel is the same verified broker the task sessions use
//! ([`cortex_engine::broker::Broker`]): a private socket, a one-time token and a
//! peer check that the caller descends from the engine process this run started.
//! Its [`Handler`] answers `tools/list` and `tools/call` in this process, so the
//! tools run with the service's own settings save paths. The session has no
//! native shell, edit, network or delegation tool and no project; every other
//! tool call, and every permission request that is not one of the assistant's
//! own tools, is rejected and makes the answer unusable (`tool_call`).
use super::*;
use cortex_engine::broker::{Broker, Handler};

/// The server's name in the session; its tools reach the model as
/// `mcp__settings_assistant__<tool>`.
pub const SERVER: &str = "settings_assistant";

fn own_call(call: &Value) -> bool {
    let named = |v: &Value| {
        v.as_str().is_some_and(|n| {
            n.starts_with(&format!("mcp__{SERVER}__"))
                || n.starts_with(&format!("mcp.{SERVER}."))
                || n.starts_with(&format!("{SERVER}."))
        })
    };
    let raw = call
        .get("rawInput")
        .or_else(|| call.get("raw_input"))
        .unwrap_or(&Value::Null);
    raw["server"] == SERVER
        || named(&call["name"])
        || named(&call["title"])
        || named(&call["_meta"]["claudeCode"]["toolName"])
}

struct Policy(Arc<AtomicBool>);
impl PermissionPolicy for Policy {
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
        if own_call(&request["toolCall"]) {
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

/// Everything one assistant run needs besides the route.
pub struct Channel {
    pub handler: Arc<dyn Handler>,
    /// The executable that relays a session's MCP traffic to the broker (the service binary).
    pub relay: PathBuf,
    /// A private directory for the broker's socket.
    pub broker_parent: PathBuf,
    /// The tool names, for the Codex cheat sheet.
    pub cheat_sheet: String,
}

/// One assistant turn: `system` and `prompt` in, the model's reply text out.
/// `project` is the machine-level private folder the session's scratch lives
/// under (never a project). Failure reasons are those of [`complete`] plus
/// `relay_unavailable`.
pub async fn run(
    mut launch: LaunchSpec,
    model: &str,
    parameters: &BTreeMap<String, String>,
    system: &str,
    prompt: &str,
    budget: Duration,
    channel: Channel,
) -> Result<String, &'static str> {
    if launch.engine == EngineKind::Codex && launch.codex_launcher.is_none() {
        return Err("codex_hardening_unavailable");
    }
    // OpenCode has no read-only mode to select.
    if launch.engine == EngineKind::OpenCode {
        return Err("engine_unavailable");
    }
    let claude = launch.engine == EngineKind::Claude;
    let codex = launch.engine == EngineKind::Codex;
    let project = launch.cwd.clone();
    let scratch = Scratch::new(&project).map_err(|_| "no_private_directory")?;
    let broker = Broker::new(&channel.broker_parent, channel.handler.clone())
        .map_err(|_| "relay_unavailable")?;
    let entry = broker
        .entry(SERVER, &channel.relay)
        .map_err(|_| "relay_unavailable")?;
    if codex {
        let launcher = launch
            .codex_launcher
            .take()
            .ok_or("codex_hardening_unavailable")?;
        launch.codex_launcher = Some(launcher.with_mcp_servers(vec![entry.clone()]));
    }
    launch.expose(std::iter::once(broker.directory().to_path_buf()));
    let system = editorial_system(system);
    let system = if codex {
        format!("{system}\n\n{}", channel.cheat_sheet)
    } else {
        system
    };
    let cwd = scratch.0.clone();
    launch.cwd = cwd.clone();
    let asked = Arc::new(AtomicBool::new(false));
    let instructions = if codex {
        let path = broker
            .write_model_instructions(&system)
            .map_err(|_| "no_private_directory")?;
        Some(path)
    } else {
        None
    };
    let slot_identity = (launch.engine.name(), model);
    let slot_home = launch.native_home.clone();
    let _session_slot = tokio::time::timeout(
        budget / 2,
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
    tokio::time::timeout(
        budget / 2,
        crate::native_slots::admit_request(&slot_home, slot_identity.0, slot_identity.1),
    )
    .await
    .map_err(|_| "engine_start_busy")?
    .map_err(|_| "resource_admission_unavailable")?;
    let startup = engine_start_slot(budget).await?;
    let engine = Engine::launch_with_model_instructions(
        launch,
        Arc::new(Policy(asked.clone())),
        instructions.as_deref(),
    )
    .await
    .map_err(|_| "engine_unavailable")?;
    let step = STEP.min(budget);
    let mut timeout_code = "engine_initialize_failed";
    let turn = async {
        broker
            .bind_engine(engine.pid())
            .map_err(|_| "relay_unavailable")?;
        engine.initialize(step).await.map_err(|_| timeout_code)?;
        let meta = claude.then(|| {
            let mut meta = crate::native_engine_policy::claude_session_meta();
            meta["systemPrompt"] = Value::from(system.as_str());
            if let Some(tools) = meta["claudeCode"]["options"]["disallowedTools"].as_array_mut() {
                tools.extend(SIDE_CHAT_DISALLOWED_TOOLS.iter().map(|t| Value::from(*t)));
            }
            meta
        });
        timeout_code = "engine_session_failed";
        let servers = if codex { vec![] } else { vec![entry] };
        let session = engine
            .start_session_with_meta(&cwd, servers, meta, step)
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
        let mode = read_only_mode(&session.config_options()).ok_or("no_read_only_mode")?;
        engine
            .configure(&session, "mode", mode, step)
            .await
            .map_err(|_| timeout_code)?;
        timeout_code = "timeout";
        let mut text = String::new();
        let mut acted = false;
        let mut own = std::collections::BTreeSet::<String>::new();
        let mut collect = |params: &Value| {
            let update = &params["update"];
            match update["sessionUpdate"].as_str() {
                Some("agent_message_chunk") if update["content"]["type"] == "text" => {
                    if text.len() <= MAX_ANSWER {
                        text.push_str(update["content"]["text"].as_str().unwrap_or(""));
                    }
                }
                Some(kind @ ("tool_call" | "tool_call_update")) => {
                    let id = update["toolCallId"].as_str().unwrap_or("").to_owned();
                    if own_call(update) && !id.is_empty() {
                        own.insert(id);
                    } else if !(kind == "tool_call_update" && own.contains(&id)) {
                        acted = true;
                    }
                }
                _ => {}
            }
        };
        let pending = engine.prompt(&session, prompt);
        tokio::pin!(pending);
        let reply = loop {
            tokio::select! {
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
        if asked.load(Ordering::SeqCst) || acted {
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
    let outcome = tokio::time::timeout(budget, turn).await;
    let _ = engine.shutdown().await;
    drop(broker);
    drop(scratch);
    outcome.unwrap_or(Err(timeout_code))
}

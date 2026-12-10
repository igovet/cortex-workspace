//! The OpenCode catalogue read through its v2 API.
//!
//! OpenCode 2.x serves a versioned HTTP API (`opencode serve`). Its `/api/model` lists
//! every selectable model together with its effort `variants`, limits and
//! capabilities, `/api/provider` names the providers and `/api/agent` holds the
//! agents. One read of each replaces the former ACP sweep, which switched the
//! session to every model in turn (`session/set_config_option`, one confirmed round
//! trip per model, 191 for the owner's configuration) to learn each model's efforts
//! and failed the whole catalogue when a single switch was not echoed.
//!
//! The server is the same verified install, launched under the same Landlock domain
//! as every catalogue read; it listens on loopback only, and its Basic-auth password
//! is a fresh random value held in the server's environment and this process.
use super::*;
use base64::Engine as _;
use serde_json::Value;
use std::{collections::BTreeMap, path::Path};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::TcpStream,
    process::{Child, ChildStdout},
};

/// What follows the binary name on the line a started server prints.
const LISTENING: &str = "server listening on http://127.0.0.1:";
/// The most one response may hold (the owner's 191 models take 130 KB).
const RESPONSE_MAX: usize = 32 << 20;
/// How long the configured `cortex` agent may take to show up after the location
/// boots (observed: about 0.7 s).
#[cfg(not(test))]
const AGENT_WAIT: Duration = Duration::from_secs(10);
#[cfg(test)]
const AGENT_WAIT: Duration = Duration::from_millis(1500);
const POLL: Duration = Duration::from_millis(150);

fn transport() -> String {
    "engine_unreachable:EngineTransportClosed".to_owned()
}
fn protocol() -> String {
    "engine_unreachable:EngineProtocolError".to_owned()
}
fn timeout() -> String {
    "engine_unreachable:EngineTimeout".to_owned()
}

/// A random Basic-auth password for the private server.
pub(super) fn password() -> std::io::Result<String> {
    let mut bytes = [0; 24];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

/// A started `opencode serve`: its loopback port and process.
pub(super) struct Server {
    child: Child,
    port: u16,
    authorization: String,
    logs: Logs,
    stderr: tokio::task::JoinHandle<std::io::Result<u64>>,
    stdout: tokio::task::JoinHandle<()>,
    deadline: tokio::time::Instant,
}
impl Server {
    /// Spawn the server and wait for the line that names its port.
    pub(super) async fn start(
        mut command: Command,
        logs: Logs,
        password: &str,
        budget: Duration,
    ) -> std::result::Result<Self, String> {
        let deadline = tokio::time::Instant::now() + budget;
        let mut child = command.spawn().map_err(|e| {
            match e.kind() {
                std::io::ErrorKind::NotFound => "engine_unreachable:FileNotFoundError",
                std::io::ErrorKind::PermissionDenied => "engine_unreachable:PermissionError",
                _ => "engine_unreachable:OSError",
            }
            .to_owned()
        })?;
        let stderr = spawn_stderr_drain(child.stderr.take().unwrap(), logs.clone(), None);
        let mut lines = BufReader::new(child.stdout.take().unwrap());
        let port = tokio::time::timeout_at(deadline, async {
            let mut line = String::new();
            loop {
                line.clear();
                if lines.read_line(&mut line).await.map_err(|_| transport())? == 0 {
                    return Err(transport());
                }
                if let Some(rest) = line.trim_end().strip_prefix(LISTENING) {
                    return rest.parse::<u16>().map_err(|_| protocol());
                }
            }
        })
        .await
        .unwrap_or_else(|_| Err(timeout()));
        let port = match port {
            Ok(port) => port,
            Err(reason) => {
                let server = Self::assemble(child, 0, password, logs, stderr, lines, deadline);
                // The process never listened: report why, and still stop it.
                server
                    .close()
                    .await
                    .map_err(|_| "machine_outcome_unknown".to_owned())?;
                return Err(reason);
            }
        };
        logs.row("server_listening", json!({"loopback":true}));
        Ok(Self::assemble(
            child, port, password, logs, stderr, lines, deadline,
        ))
    }
    fn assemble(
        child: Child,
        port: u16,
        password: &str,
        logs: Logs,
        stderr: tokio::task::JoinHandle<std::io::Result<u64>>,
        mut stdout: BufReader<ChildStdout>,
        deadline: tokio::time::Instant,
    ) -> Self {
        // Whatever else the server prints is discarded, never left to fill the pipe.
        let stdout = tokio::spawn(async move {
            let mut sink = [0; 4096];
            while stdout.read(&mut sink).await.is_ok_and(|n| n > 0) {}
        });
        let authorization = format!(
            "Basic {}",
            base64::engine::general_purpose::STANDARD.encode(format!("opencode:{password}"))
        );
        Self {
            child,
            port,
            authorization,
            logs,
            stderr,
            stdout,
            deadline,
        }
    }
    /// `GET target` as JSON, bounded by the observation's deadline.
    async fn get(&self, target: &str) -> std::result::Result<Value, String> {
        let request = format!(
            "GET {target} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nAuthorization: {}\r\nAccept: application/json\r\nConnection: close\r\n\r\n",
            self.port, self.authorization
        );
        let exchange = async {
            let mut stream = TcpStream::connect(("127.0.0.1", self.port))
                .await
                .map_err(|_| transport())?;
            stream
                .write_all(request.as_bytes())
                .await
                .map_err(|_| transport())?;
            read_response(&mut stream).await
        };
        match tokio::time::timeout_at(self.deadline, exchange).await {
            Ok(Ok((200, body))) => serde_json::from_slice(&body).map_err(|_| protocol()),
            Ok(Ok(_)) => Err(protocol()),
            Ok(Err(reason)) => Err(reason),
            Err(_) => {
                self.logs
                    .row("timeout", json!({"target":target.split('?').next()}));
                Err(timeout())
            }
        }
    }
    /// The query `location[directory]=<path>` of a location-scoped read.
    fn scoped(path: &str, directory: &Path, extra: &str) -> String {
        format!(
            "{path}?location%5Bdirectory%5D={}{extra}",
            percent(&directory.to_string_lossy())
        )
    }
    /// Stop the process group and settle its output, as `Peer::close` does.
    pub(super) async fn close(mut self) -> std::result::Result<(), String> {
        let pid = self.child.id();
        let signal = |signal: i32| {
            if let Some(pid) = pid {
                unsafe {
                    libc::kill(-(pid as i32), signal);
                }
            }
        };
        signal(libc::SIGTERM);
        let status = match tokio::time::timeout(Duration::from_secs(5), self.child.wait()).await {
            Ok(status) => status,
            Err(_) => {
                signal(libc::SIGKILL);
                tokio::time::timeout(Duration::from_secs(5), self.child.wait())
                    .await
                    .map_err(|_| "machine_outcome_unknown".to_owned())?
            }
        };
        let Ok(status) = status else {
            return Err("machine_outcome_unknown".into());
        };
        use std::os::unix::process::ExitStatusExt;
        self.logs.row(
            "process_exited",
            json!({"exit_code":status.code().unwrap_or_else(|| -status.signal().unwrap_or(9))}),
        );
        self.stdout.abort();
        match tokio::time::timeout(Duration::from_secs(1), self.stderr).await {
            Ok(Ok(Ok(0))) => Ok(()),
            Ok(Ok(Ok(_))) => Err("native_catalog_stderr_unqualified".into()),
            _ => Err("machine_outcome_unknown".into()),
        }
    }
}

/// RFC 3986 percent-encoding of one query value (unreserved characters and `/` stay).
fn percent(text: &str) -> String {
    let mut out = String::new();
    for b in text.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~/".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// One HTTP/1.1 response: its status and decoded body. Complete when the framing
/// says so (`Content-Length` or the last chunk), or when the server closes.
async fn read_response(stream: &mut TcpStream) -> std::result::Result<(u16, Vec<u8>), String> {
    let mut raw = Vec::new();
    let mut chunk = [0; 16 * 1024];
    loop {
        let n = stream.read(&mut chunk).await.map_err(|_| transport())?;
        raw.extend_from_slice(&chunk[..n]);
        if raw.len() > RESPONSE_MAX {
            return Err(protocol());
        }
        if let Some(parsed) = parse_response(&raw, n == 0)? {
            return Ok(parsed);
        }
        if n == 0 {
            return Err(transport());
        }
    }
}
/// `Ok(None)`: more bytes are needed. `closed` says no more will come.
fn parse_response(raw: &[u8], closed: bool) -> std::result::Result<Option<(u16, Vec<u8>)>, String> {
    let Some(split) = raw.windows(4).position(|w| w == b"\r\n\r\n") else {
        return Ok(None);
    };
    let head = std::str::from_utf8(&raw[..split]).map_err(|_| protocol())?;
    let mut lines = head.split("\r\n");
    let status = lines
        .next()
        .and_then(|l| {
            l.strip_prefix("HTTP/1.1 ")
                .or_else(|| l.strip_prefix("HTTP/1.0 "))
        })
        .and_then(|l| l.split(' ').next())
        .and_then(|code| code.parse::<u16>().ok())
        .ok_or_else(protocol)?;
    let (mut length, mut chunked) = (None, false);
    for line in lines {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        match name.trim().to_ascii_lowercase().as_str() {
            "content-length" => length = value.trim().parse::<usize>().ok(),
            "transfer-encoding" => chunked = value.to_ascii_lowercase().contains("chunked"),
            _ => {}
        }
    }
    let body = &raw[split + 4..];
    if chunked {
        return Ok(decode_chunked(body)?.map(|body| (status, body)));
    }
    match length {
        Some(length) if body.len() >= length => Ok(Some((status, body[..length].to_vec()))),
        Some(_) => Ok(None),
        None if closed => Ok(Some((status, body.to_vec()))),
        None => Ok(None),
    }
}
/// A chunked body once its last chunk has arrived; `Ok(None)` while it has not.
fn decode_chunked(mut rest: &[u8]) -> std::result::Result<Option<Vec<u8>>, String> {
    let mut body = Vec::new();
    loop {
        let Some(end) = rest.windows(2).position(|w| w == b"\r\n") else {
            return Ok(None);
        };
        let size = std::str::from_utf8(&rest[..end])
            .ok()
            .and_then(|s| s.split(';').next())
            .and_then(|s| usize::from_str_radix(s.trim(), 16).ok())
            .ok_or_else(protocol)?;
        rest = &rest[end + 2..];
        if size == 0 {
            // Trailers (if any) end the message; the terminating blank line is enough.
            return Ok(Some(body));
        }
        if rest.len() < size + 2 {
            return Ok(None);
        }
        body.extend_from_slice(&rest[..size]);
        if &rest[size..size + 2] != b"\r\n" {
            return Err(protocol());
        }
        rest = &rest[size + 2..];
    }
}

/// Whether `/api/agent` lists Cortex's primary agent (configuration applied).
fn offers_agent(agents: &Value) -> bool {
    agents["data"].as_array().is_some_and(|list| {
        list.iter()
            .any(|a| a["id"] == oc::AGENT && a["mode"] == "primary" && a["hidden"] != true)
    })
}

/// The catalogue of one server: wait for the configured agent, then read the
/// models until two consecutive reads agree.
pub(super) async fn read(
    server: &Server,
    workspace: &Path,
) -> std::result::Result<observation::Observation, String> {
    let info = server.get("/api/info").await?;
    if !info["version"].as_str().is_some_and(oc::qualified) {
        return Err("engine_unreachable:RuntimeError".into());
    }
    // The first location request boots it; OpenCode's configuration plugins (providers,
    // the `cortex` agent) settle shortly after.
    server
        .get(&Server::scoped("/api/location", workspace, ""))
        .await?;
    let agents_target = Server::scoped("/api/agent", workspace, "");
    let waited = tokio::time::Instant::now();
    loop {
        let agents = server.get(&agents_target).await?;
        if offers_agent(&agents) {
            break;
        }
        if waited.elapsed() >= AGENT_WAIT {
            // Models alone cannot establish that Cortex's required agent is usable.
            return Err(
                if agents["data"].as_array().is_some_and(|a| !a.is_empty()) {
                    "opencode_cortex_mode_not_advertised".into()
                } else {
                    timeout()
                },
            );
        }
        tokio::time::sleep(POLL).await;
    }
    let providers = server
        .get(&Server::scoped("/api/provider", workspace, ""))
        .await?;
    let model_target = Server::scoped("/api/model", workspace, "");
    let mut previous: Option<Value> = None;
    for _ in 0..5 {
        let models = server.get(&model_target).await?;
        if previous.as_ref() == Some(&models) {
            let mut observed = from_api(&models, &providers)?;
            observed.complete_inventory = [&models, &providers].iter().all(|v| {
                v.get("next").is_none_or(Value::is_null)
                    && v.get("cursor").is_none_or(Value::is_null)
                    && v["partial"] != true
                    && v["hasMore"] != true
            }) && providers["data"].as_array().is_some_and(|rows| {
                !rows.is_empty()
                    && rows
                        .iter()
                        .all(|r| r["id"].as_str().is_some_and(|id| !id.is_empty()))
            });
            if observed.complete_inventory {
                observed.unobserved_providers = providers["data"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter_map(|row| row["id"].as_str())
                    .filter(|provider| {
                        !observed.models.iter().any(|m| {
                            m["value"]
                                .as_str()
                                .and_then(|id| id.split_once('/'))
                                .is_some_and(|(p, _)| p == *provider)
                        })
                    })
                    .map(str::to_owned)
                    .collect();
            }
            return Ok(observed);
        }
        previous = Some(models);
        tokio::time::sleep(POLL).await;
    }
    // Still changing after five reads: the last one is what the engine offers now.
    from_api(&previous.unwrap_or(Value::Null), &providers)
}

/// Efforts, models and context windows from `/api/model` and `/api/provider`. A
/// model is offered as `provider/model`; its efforts are its `variants` plus
/// `default`, exactly the `effort` values an ACP session reports for it.
pub(super) fn from_api(
    models: &Value,
    providers: &Value,
) -> std::result::Result<observation::Observation, String> {
    let list = models["data"].as_array().ok_or_else(protocol)?;
    let names: BTreeMap<&str, &str> = providers["data"]
        .as_array()
        .map(|list| {
            list.iter()
                .filter_map(|p| Some((p["id"].as_str()?, p["name"].as_str()?)))
                .collect()
        })
        .unwrap_or_default();
    let (mut offered, mut levels, mut contexts) = (vec![], BTreeMap::new(), BTreeMap::new());
    for model in list {
        let (Some(provider), Some(id)) = (model["providerID"].as_str(), model["modelID"].as_str())
        else {
            return Err(protocol());
        };
        if model["enabled"] == false {
            continue;
        }
        let value = format!("{provider}/{id}");
        let provider_name = names.get(provider).copied().unwrap_or(provider);
        let name = model["name"]
            .as_str()
            .filter(|s| !s.is_empty())
            .unwrap_or(id);
        let mut efforts: Vec<String> = model["variants"]
            .as_array()
            .map(|v| {
                v.iter()
                    .filter_map(|v| v["id"].as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default();
        if !efforts.is_empty() && !efforts.iter().any(|e| e == "default") {
            efforts.push("default".into());
        }
        if offered.iter().any(|m: &Value| m["value"] == json!(value)) {
            continue;
        }
        levels.insert(value.clone(), efforts);
        if let Some(context) = model["limit"]["context"].as_u64().filter(|n| *n > 0) {
            contexts.insert(value.clone(), context);
        }
        offered.push(json!({"value":value,"name":format!("{provider_name} / {name}")}));
    }
    Ok(observation::from_catalog(
        offered,
        levels,
        contexts,
        oc::AGENT,
    ))
}

#[cfg(test)]
#[path = "config_catalog_opencode_v2_tests.rs"]
pub(super) mod tests;

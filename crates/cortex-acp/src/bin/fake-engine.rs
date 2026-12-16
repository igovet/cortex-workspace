//! Scriptable fake ACP agent (stdio) for integration tests.
//!
//! Script (`FAKE_ENGINE_SCRIPT` = path to JSON, re-read on every prompt):
//! ```json
//! {"rules":[{"match":"substr","system":"substr","turn":1,"actions":[...]}],"default":[...]}
//! ```
//! First rule whose present conditions all hold wins (`match`: prompt text substring,
//! `system`: `_meta.systemPrompt` substring, `turn`: 1-based prompt count of the session).
//! Otherwise `default` runs. Actions: `{"say":t}`, `{"tool":name,"args":{},"server":optional}`,
//! `{"sleep_ms":n}`, `{"request_permission":{"tool":"mcp__cortex__x","title":"..."}}`,
//! `{"stop_reason":"refusal"}`, `{"fail":"message"}`.
//! `FAKE_ENGINE_MODELS` (optional, comma separated) sets the advertised model options (default `fake-model,fake-model-2`).
//! `FAKE_ENGINE_LOG` (optional path) receives JSONL records of what the engine saw.
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::time::Duration;

struct Mcp {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    next: u64,
}

impl Mcp {
    fn spawn(entry: &Value) -> std::io::Result<Mcp> {
        let mut cmd = Command::new(entry["command"].as_str().unwrap_or(""));
        cmd.args(
            entry["args"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str),
        );
        for e in entry["env"].as_array().into_iter().flatten() {
            if let (Some(k), Some(v)) = (e["name"].as_str(), e["value"].as_str()) {
                cmd.env(k, v);
            }
        }
        let mut child = cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        let stdin = child.stdin.take().unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        let mut m = Mcp { child, stdin, stdout, next: 1 };
        m.request(
            "initialize",
            json!({"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"fake-engine","version":"0.1.0"}}),
        )?;
        writeln!(m.stdin, "{}", json!({"jsonrpc":"2.0","method":"notifications/initialized"}))?;
        m.stdin.flush()?;
        Ok(m)
    }

    fn request(&mut self, method: &str, params: Value) -> std::io::Result<Value> {
        let id = self.next;
        self.next += 1;
        writeln!(self.stdin, "{}", json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}))?;
        self.stdin.flush()?;
        loop {
            let mut line = String::new();
            if self.stdout.read_line(&mut line)? == 0 {
                return Err(std::io::Error::other("mcp server closed"));
            }
            let Ok(v) = serde_json::from_str::<Value>(&line) else { continue };
            if v["id"] == id {
                return Ok(v);
            }
        }
    }
}

impl Drop for Mcp {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

struct Session {
    servers: Vec<Value>,
    system: String,
    turns: u64,
    mcp: HashMap<String, Mcp>,
    config: Vec<Value>,
}

struct Engine {
    rx: Receiver<Value>,
    sessions: HashMap<String, Session>,
    next_session: u64,
    next_out: u64,
    log: Option<std::fs::File>,
    cancelled: bool,
}

fn out(v: &Value) {
    let mut o = std::io::stdout().lock();
    let _ = writeln!(o, "{v}");
    let _ = o.flush();
}

/// Advertised models: `FAKE_ENGINE_MODELS` (comma separated, first = default) or the two built-in fakes.
fn models() -> Vec<String> {
    let listed: Vec<String> = std::env::var("FAKE_ENGINE_MODELS")
        .unwrap_or_default()
        .split(',')
        .map(|m| m.trim().to_owned())
        .filter(|m| !m.is_empty())
        .collect();
    if listed.is_empty() { vec!["fake-model".into(), "fake-model-2".into()] } else { listed }
}

fn config_options(model: &str, effort: &str) -> Vec<Value> {
    let options: Vec<Value> = models().iter().map(|m| json!({"value":m,"name":m})).collect();
    vec![
        json!({"id":"model","name":"Model","type":"select","category":"model","currentValue":model,
            "options":options}),
        json!({"id":"effort","name":"Effort","type":"select","category":"thought_level","currentValue":effort,
            "options":[{"value":"low","name":"Low"},{"value":"medium","name":"Medium"},{"value":"high","name":"High"}]}),
    ]
}

impl Engine {
    fn log(&mut self, rec: Value) {
        if let Some(f) = &mut self.log {
            let _ = writeln!(f, "{rec}");
        }
    }

    fn update(&self, sid: &str, update: Value) {
        out(&json!({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":sid,"update":update}}));
    }

    fn handle_idle(&mut self, v: Value) {
        let id = v.get("id").cloned();
        let method = v["method"].as_str().unwrap_or("").to_owned();
        let p = &v["params"];
        let reply = |result: Value| out(&json!({"jsonrpc":"2.0","id":id,"result":result}));
        match method.as_str() {
            "initialize" => reply(json!({"protocolVersion":1,
                "agentCapabilities":{"loadSession":false,"promptCapabilities":{}},
                "agentInfo":{"name":"fake-engine","version":"0.1.0"}})),
            "session/new" => {
                self.next_session += 1;
                let sid = format!("fake-{}", self.next_session);
                let servers = p["mcpServers"].as_array().cloned().unwrap_or_default();
                let system = p["_meta"]["systemPrompt"].as_str().unwrap_or("").to_owned();
                self.log(json!({"event":"session_new","sessionId":sid,"cwd":p["cwd"],"mcpServers":servers,"meta":p["_meta"]}));
                let config = config_options(&models()[0], "medium");
                reply(json!({"sessionId":sid,"configOptions":config}));
                self.sessions.insert(sid, Session { servers, system, turns: 0, mcp: HashMap::new(), config });
            }
            "session/set_config_option" => {
                let sid = p["sessionId"].as_str().unwrap_or("");
                let (cid, val) = (p["configId"].as_str().unwrap_or(""), p["value"].as_str().unwrap_or(""));
                self.log(json!({"event":"set_config_option","configId":cid,"value":val}));
                if let Some(s) = self.sessions.get_mut(sid) {
                    for o in &mut s.config {
                        if o["id"] == cid {
                            o["currentValue"] = json!(val);
                        }
                    }
                    reply(json!({"configOptions":s.config}));
                } else {
                    out(&json!({"jsonrpc":"2.0","id":id,"error":{"code":-32602,"message":"unknown session"}}));
                }
            }
            "session/prompt" => self.prompt(id.unwrap_or(Value::Null), v["params"].clone()),
            "session/cancel" => {}
            _ if id.is_some() => out(&json!({"jsonrpc":"2.0","id":id,"error":{"code":-32601,"message":"method not found"}})),
            _ => {}
        }
    }

    /// Sleep, returning early (true) if a cancel arrives.
    fn sleep(&mut self, ms: u64) -> bool {
        let deadline = std::time::Instant::now() + Duration::from_millis(ms);
        loop {
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            match self.rx.recv_timeout(left) {
                Ok(v) if v["method"] == "session/cancel" => {
                    self.cancelled = true;
                    return true;
                }
                Ok(_) => {}
                Err(RecvTimeoutError::Timeout) => return false,
                Err(RecvTimeoutError::Disconnected) => return true,
            }
        }
    }

    fn request_permission(&mut self, sid: &str, spec: &Value) -> Value {
        self.next_out += 1;
        let rid = format!("fake-req-{}", self.next_out);
        let tool = spec["tool"].as_str().unwrap_or("mcp__cortex__x");
        out(&json!({"jsonrpc":"2.0","id":rid,"method":"session/request_permission","params":{
            "sessionId":sid,
            "toolCall":{"toolCallId":"perm-1","title":spec["title"].as_str().unwrap_or(tool),"kind":"other",
                "status":"pending","rawInput":spec["args"],"_meta":{"claudeCode":{"toolName":tool}}},
            "options":[{"optionId":"allow","name":"Allow","kind":"allow_once"},
                       {"optionId":"deny","name":"Deny","kind":"reject_once"}]}}));
        loop {
            match self.rx.recv() {
                Ok(v) if v["id"] == rid.as_str() && v.get("method").is_none() => return v,
                Ok(v) if v["method"] == "session/cancel" => self.cancelled = true,
                Ok(_) => {}
                Err(_) => return json!({"error":"closed"}),
            }
        }
    }

    fn prompt(&mut self, id: Value, params: Value) {
        let sid = params["sessionId"].as_str().unwrap_or("").to_owned();
        let text: String = params["prompt"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|b| b["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n");
        let Some(sess) = self.sessions.get_mut(&sid) else {
            out(&json!({"jsonrpc":"2.0","id":id,"error":{"code":-32602,"message":"unknown session"}}));
            return;
        };
        sess.turns += 1;
        let (turn, system) = (sess.turns, sess.system.clone());
        self.log(json!({"event":"prompt","sessionId":sid,"turn":turn,"text":text}));
        self.cancelled = false;
        let actions = load_actions(&text, &system, turn);
        let mut stop = "end_turn".to_owned();
        for a in actions {
            if self.cancelled {
                break;
            }
            if let Some(t) = a["say"].as_str() {
                self.update(&sid, json!({"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":t}}));
            } else if let Some(ms) = a["sleep_ms"].as_u64() {
                self.sleep(ms);
            } else if let Some(r) = a["stop_reason"].as_str() {
                stop = r.to_owned();
            } else if let Some(m) = a["fail"].as_str() {
                out(&json!({"jsonrpc":"2.0","id":id,"error":{"code":-32000,"message":m}}));
                return;
            } else if a.get("request_permission").is_some() {
                let resp = self.request_permission(&sid, &a["request_permission"]);
                let outcome = resp["result"]["outcome"].clone();
                self.log(json!({"event":"permission_outcome","outcome":outcome}));
                self.update(&sid, json!({"sessionUpdate":"fake_permission_result","outcome":outcome}));
            } else if let Some(name) = a["tool"].as_str() {
                self.run_tool(&sid, name, &a);
            }
        }
        if self.cancelled {
            stop = "cancelled".into();
        }
        out(&json!({"jsonrpc":"2.0","id":id,"result":{"stopReason":stop}}));
    }

    fn run_tool(&mut self, sid: &str, name: &str, a: &Value) {
        self.next_out += 1;
        let call_id = format!("call-{}", self.next_out);
        let args = a.get("args").cloned().unwrap_or(json!({}));
        let sess = self.sessions.get_mut(sid).unwrap();
        let entry = match a["server"].as_str() {
            Some(n) => sess.servers.iter().find(|s| s["name"] == n).cloned(),
            None => sess.servers.first().cloned(),
        };
        let server = entry.as_ref().and_then(|e| e["name"].as_str()).unwrap_or("none").to_owned();
        let full = format!("mcp__{server}__{name}");
        self.update(sid, json!({"sessionUpdate":"tool_call","toolCallId":call_id,"title":full,"kind":"other",
            "status":"in_progress","rawInput":args,"_meta":{"claudeCode":{"toolName":full}}}));
        let result: Result<Value, String> = (|| {
            let entry = entry.ok_or("no mcp server")?;
            let sess = self.sessions.get_mut(sid).unwrap();
            if !sess.mcp.contains_key(&server) {
                sess.mcp.insert(server.clone(), Mcp::spawn(&entry).map_err(|e| e.to_string())?);
            }
            let m = sess.mcp.get_mut(&server).unwrap();
            let r = m
                .request("tools/call", json!({"name":name,"arguments":args}))
                .map_err(|e| e.to_string())?;
            if let Some(e) = r.get("error") {
                return Err(e["message"].as_str().unwrap_or("rpc error").to_owned());
            }
            Ok(r["result"].clone())
        })();
        let (status, text, raw) = match result {
            Ok(r) => {
                let text: String = r["content"].as_array().into_iter().flatten()
                    .filter_map(|c| c["text"].as_str()).collect::<Vec<_>>().join("\n");
                (if r["isError"] == true { "failed" } else { "completed" }, text, r)
            }
            Err(e) => ("failed", e.clone(), json!({"error":e})),
        };
        self.log(json!({"event":"tool_result","tool":name,"status":status,"text":text}));
        self.update(sid, json!({"sessionUpdate":"tool_call_update","toolCallId":call_id,"status":status,
            "title":full,"content":[{"type":"content","content":{"type":"text","text":text}}],
            "rawOutput":raw,"_meta":{"claudeCode":{"toolName":full}}}));
    }
}

fn load_actions(prompt: &str, system: &str, turn: u64) -> Vec<Value> {
    let Some(path) = std::env::var_os("FAKE_ENGINE_SCRIPT") else {
        return vec![json!({"say":"ok"})];
    };
    let script: Value = std::fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or(json!({}));
    for rule in script["rules"].as_array().into_iter().flatten() {
        let ok = rule["match"].as_str().is_none_or(|m| prompt.contains(m))
            && rule["system"].as_str().is_none_or(|m| system.contains(m))
            && rule["turn"].as_u64().is_none_or(|t| t == turn);
        if ok {
            return rule["actions"].as_array().cloned().unwrap_or_default();
        }
    }
    script["default"].as_array().cloned().unwrap_or_else(|| vec![json!({"say":"ok"})])
}

fn main() {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for line in std::io::stdin().lock().lines() {
            let Ok(line) = line else { break };
            if let Ok(v) = serde_json::from_str::<Value>(&line) {
                if tx.send(v).is_err() {
                    break;
                }
            }
        }
    });
    let log = std::env::var_os("FAKE_ENGINE_LOG")
        .and_then(|p| std::fs::OpenOptions::new().create(true).append(true).open(p).ok());
    let mut e = Engine { rx, sessions: HashMap::new(), next_session: 0, next_out: 0, log, cancelled: false };
    while let Ok(v) = e.rx.recv() {
        e.handle_idle(v);
    }
}

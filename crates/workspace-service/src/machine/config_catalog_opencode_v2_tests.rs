use super::*;
use std::{
    io::Write as _,
    net::TcpListener,
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc, Mutex,
    },
};

/// A loopback stand-in for `opencode serve`'s v2 API, with the real response shapes:
/// the models carry `variants`, `limit` and `enabled`; `/api/model` is sent chunked.
pub(in crate::machine) struct FakeApi {
    pub port: u16,
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
    /// Every `(path, authorized)` the server answered, in order.
    pub requests: Arc<Mutex<Vec<(String, bool)>>>,
}
impl FakeApi {
    /// `agent` is the one primary agent listed (`cortex` once configured); it is
    /// listed as `build` for the first `settle` agent reads. When `password_file`
    /// names a file, a request must carry Basic `opencode:<that file's text>`.
    pub(in crate::machine) fn start(
        agent: &'static str,
        settle: usize,
        password_file: Option<PathBuf>,
    ) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        let stop = Arc::new(AtomicBool::new(false));
        let requests = Arc::new(Mutex::new(Vec::new()));
        let agent_reads = Arc::new(AtomicUsize::new(0));
        let thread = {
            let (stop, requests) = (stop.clone(), requests.clone());
            std::thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    let Ok((mut stream, _)) = listener.accept() else {
                        std::thread::sleep(Duration::from_millis(5));
                        continue;
                    };
                    stream.set_nonblocking(false).unwrap();
                    stream
                        .set_read_timeout(Some(Duration::from_secs(5)))
                        .unwrap();
                    let mut raw = Vec::new();
                    let mut chunk = [0; 4096];
                    while !raw.windows(4).any(|w| w == b"\r\n\r\n") {
                        match stream.read(&mut chunk) {
                            Ok(0) | Err(_) => break,
                            Ok(n) => raw.extend_from_slice(&chunk[..n]),
                        }
                    }
                    let head = String::from_utf8_lossy(&raw).into_owned();
                    let target = head
                        .lines()
                        .next()
                        .and_then(|l| l.split(' ').nth(1))
                        .unwrap_or("")
                        .to_owned();
                    let path = target.split('?').next().unwrap().to_owned();
                    let authorized = password_file.as_ref().is_none_or(|file| {
                        let password = std::fs::read_to_string(file).unwrap_or_default();
                        let expected = format!(
                            "authorization: Basic {}",
                            base64::engine::general_purpose::STANDARD
                                .encode(format!("opencode:{password}"))
                        );
                        !password.is_empty()
                            && head.lines().any(|l| l.eq_ignore_ascii_case(&expected))
                    });
                    requests.lock().unwrap().push((path.clone(), authorized));
                    let reply = if !authorized {
                        "HTTP/1.1 401 Unauthorized\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
                            .to_owned()
                    } else {
                        let (body, chunked) = match path.as_str() {
                            "/api/info" => (json!({"version":"2.4.5"}), false),
                            "/api/location" => {
                                (json!({"location":{"directory":"/w"},"data":[]}), false)
                            }
                            "/api/agent" => {
                                let reads = agent_reads.fetch_add(1, Ordering::Relaxed);
                                let id = if reads < settle { "build" } else { agent };
                                (
                                    json!({"data":[{"id":id,"mode":"primary","hidden":false},
                                        {"id":"general","mode":"subagent","hidden":false}]}),
                                    false,
                                )
                            }
                            "/api/provider" => (json!({"data":[{"id":"p","name":"Prov"}]}), false),
                            "/api/model" => (models(), true),
                            _ => (json!({"error":"unknown"}), false),
                        };
                        let status = if body["error"].is_null() {
                            "200 OK"
                        } else {
                            "404 Not Found"
                        };
                        let text = body.to_string();
                        if chunked {
                            // Two chunks, the second split mid-token.
                            let (a, b) = text.split_at(text.len() / 2);
                            format!(
                                "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ntransfer-encoding: chunked\r\nconnection: close\r\n\r\n{:x}\r\n{a}\r\n{:x}\r\n{b}\r\n0\r\n\r\n",
                                a.len(),
                                b.len()
                            )
                        } else {
                            format!(
                                "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{text}",
                                text.len()
                            )
                        }
                    };
                    let _ = stream.write_all(reply.as_bytes());
                }
            })
        };
        Self {
            port,
            stop,
            thread: Some(thread),
            requests,
        }
    }
}
impl Drop for FakeApi {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// `/api/model` as OpenCode 2.4.5 sends it for two models: one with effort variants
/// and a context window, one with neither variants nor a limit beyond the minimum,
/// plus a disabled model and a repeated one.
fn models() -> Value {
    let model = |id: &str, variants: Value, context: u64, enabled: bool| {
        json!({"id":id,"modelID":id,"providerID":"p","name":format!("Model {id}"),
            "capabilities":{"tools":true,"input":["text"],"output":["text"]},
            "variants":variants,"time":{"released":1},"cost":[],"status":"active",
            "enabled":enabled,"limit":{"context":context,"output":32000}})
    };
    json!({"location":{"directory":"/w"},"data":[
        model("m-a", json!([{"id":"low"},{"id":"high"}]), 200000, true),
        model("m-b", json!([]), 1000000, true),
        model("m-off", json!([]), 1000, false),
        model("m-a", json!([{"id":"low"}]), 5, true),
    ]})
}

struct Scratch(PathBuf);
impl Scratch {
    fn new() -> Self {
        use std::os::unix::fs::DirBuilderExt;
        let root = std::env::temp_dir().join(format!("cw-oc-v2-{}", random_id().unwrap()));
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&root)
            .unwrap();
        Self(root)
    }
    fn env(&self) -> RouteEnvironment {
        use std::os::unix::fs::DirBuilderExt;
        for directory in ["state", "config", "home"] {
            std::fs::DirBuilder::new()
                .mode(0o700)
                .create(self.0.join(directory))
                .unwrap();
        }
        RouteEnvironment {
            home: self.0.join("home"),
            config: self.0.join("config"),
            state: self.0.join("state"),
            routing_override: None,
        }
    }
}
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A process that prints the listening line a started `opencode serve` prints.
fn listening(port: u16) -> Command {
    let mut c = Command::new("/bin/sh");
    c.args([
        "-c",
        &format!("echo 'server listening on http://127.0.0.1:{port}'; exec sleep 60"),
    ])
    .stdin(Stdio::null())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped())
    .kill_on_drop(true);
    unsafe {
        c.pre_exec(|| {
            if libc::setsid() < 0 {
                Err(std::io::Error::last_os_error())
            } else {
                Ok(())
            }
        });
    }
    c
}

#[test]
fn models_efforts_and_context_windows_come_from_one_api_read() {
    let providers = json!({"data":[{"id":"p","name":"Prov"}]});
    let observed = from_api(&models(), &providers).unwrap();
    let values: Vec<_> = observed
        .models
        .iter()
        .map(|m| m["value"].as_str().unwrap())
        .collect();
    // A disabled model and a repeated id are not offered twice; the first wins.
    assert_eq!(values, ["p/m-a", "p/m-b"]);
    assert_eq!(observed.models[0]["name"], "Prov / Model m-a");
    // Efforts are the model's variants plus `default`, as ACP reports them; a model
    // without variants offers none.
    assert_eq!(observed.levels["p/m-a"], ["low", "high", "default"]);
    assert!(observed.levels["p/m-b"].is_empty());
    assert_eq!(observed.contexts["p/m-a"], 200000);
    assert_eq!(observed.contexts["p/m-b"], 1000000);
    assert!(observed.offers("mode", "cortex"));
    assert!(!observed.offers("mode", "build"));
    // The snapshot carries the real context window, not null.
    let record = json!({"id":"cn_0000000000a1","approved_fingerprint":"fixture","state":"configured",
        "engine":"opencode","name":"OpenCode"});
    let snapshot = observation::snapshot(&record, observed).unwrap();
    assert_eq!(snapshot["entries"][0]["context_window_tokens"], 200000);
    let efforts: Vec<_> = snapshot["entries"][0]["route"]["supported_parameters"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|p| p[0] == "thought_level")
        .map(|p| p[1].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(efforts, ["default", "high", "low"]);
    assert!(snapshot["entries"][1]["route"]["supported_parameters"]
        .as_array()
        .unwrap()
        .iter()
        .all(|p| p[0] != "thought_level"));
    // A provider the API does not name keeps its id as the label; garbage is refused.
    let unnamed = from_api(&models(), &json!({"data":[]})).unwrap();
    assert_eq!(unnamed.models[0]["name"], "p / Model m-a");
    assert!(from_api(&json!({"data":[{"modelID":"x"}]}), &providers).is_err());
    assert!(from_api(&json!({}), &providers).is_err());
}

#[test]
fn http_framing_is_read_by_length_chunks_or_close() {
    let ok = b"HTTP/1.1 200 OK\r\ncontent-length: 7\r\n\r\n{\"a\":1}";
    assert_eq!(parse_response(ok, false).unwrap().unwrap().0, 200);
    // Incomplete: more bytes are needed, never a partial body.
    assert!(parse_response(&ok[..ok.len() - 2], false)
        .unwrap()
        .is_none());
    assert!(parse_response(&ok[..20], false).unwrap().is_none());
    let chunked = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3\r\n{\"a\r\n4\r\n\":1}\r\n0\r\n\r\n";
    let (_, body) = parse_response(chunked, false).unwrap().unwrap();
    assert_eq!(body, b"{\"a\":1}");
    assert!(parse_response(&chunked[..chunked.len() - 5], false)
        .unwrap()
        .is_none());
    // No length: complete only when the server closes.
    let bare = b"HTTP/1.1 200 OK\r\n\r\nxyz";
    assert!(parse_response(bare, false).unwrap().is_none());
    assert_eq!(parse_response(bare, true).unwrap().unwrap().1, b"xyz");
    let denied = b"HTTP/1.1 401 Unauthorized\r\ncontent-length: 0\r\n\r\n";
    assert_eq!(parse_response(denied, false).unwrap().unwrap().0, 401);
    assert!(parse_response(b"nonsense\r\n\r\n", true).is_err());
    assert!(parse_response(
        b"HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n\r\nzz\r\n",
        false
    )
    .is_err());
}

#[test]
fn locations_are_percent_encoded_in_the_query() {
    assert_eq!(
        Server::scoped("/api/model", Path::new("/tmp/a b/ü"), ""),
        "/api/model?location%5Bdirectory%5D=/tmp/a%20b/%C3%BC"
    );
    assert_eq!(percent("a-b_c.d~e/f"), "a-b_c.d~e/f");
}

#[tokio::test]
async fn the_catalogue_waits_for_the_cortex_agent_then_reads_models_once_stable() {
    let scratch = Scratch::new();
    let env = scratch.env();
    let api = FakeApi::start("cortex", 3, None);
    let logs = Logs::new(&env).unwrap();
    let server = Server::start(listening(api.port), logs, "pw", Duration::from_secs(20))
        .await
        .unwrap();
    let observed = read(&server, Path::new("/w")).await.unwrap();
    assert!(observed.complete_inventory);
    assert_eq!(observed.models.len(), 2);
    assert!(observed.offers("mode", "cortex"));
    server.close().await.unwrap();
    let requests = api.requests.lock().unwrap().clone();
    let reads = |path: &str| requests.iter().filter(|(p, _)| p == path).count();
    // Three reads before the agent settled, one after; the model list needs two
    // identical reads and is not swept per model.
    assert_eq!(reads("/api/agent"), 4);
    assert_eq!(reads("/api/model"), 2);
    assert_eq!(reads("/api/provider"), 1);
    assert_eq!(requests[0].0, "/api/info");
    assert_eq!(requests[1].0, "/api/location");
}

#[tokio::test]
async fn a_server_that_never_offers_the_cortex_agent_is_refused() {
    let scratch = Scratch::new();
    let env = scratch.env();
    let api = FakeApi::start("build", 0, None);
    let logs = Logs::new(&env).unwrap();
    let server = Server::start(listening(api.port), logs, "pw", Duration::from_secs(20))
        .await
        .unwrap();
    let error = read(&server, Path::new("/w")).await.err().unwrap();
    assert_eq!(error, "opencode_cortex_mode_not_advertised");
    server.close().await.unwrap();
    // The models were never read: models alone do not establish a usable route.
    assert!(api
        .requests
        .lock()
        .unwrap()
        .iter()
        .all(|(path, _)| path != "/api/model"));
}

#[tokio::test]
async fn requests_carry_the_servers_basic_auth_password() {
    let scratch = Scratch::new();
    let env = scratch.env();
    let file = scratch.0.join("password");
    std::fs::write(&file, "right").unwrap();
    let api = FakeApi::start("cortex", 0, Some(file));
    let logs = Logs::new(&env).unwrap();
    // The wrong password is a protocol failure, never a catalogue.
    let wrong = Server::start(
        listening(api.port),
        logs.clone(),
        "wrong",
        Duration::from_secs(20),
    )
    .await
    .unwrap();
    assert_eq!(
        read(&wrong, Path::new("/w")).await.err().unwrap(),
        "engine_unreachable:EngineProtocolError"
    );
    wrong.close().await.unwrap();
    let right = Server::start(listening(api.port), logs, "right", Duration::from_secs(20))
        .await
        .unwrap();
    assert_eq!(read(&right, Path::new("/w")).await.unwrap().models.len(), 2);
    right.close().await.unwrap();
}

#[tokio::test]
async fn a_server_that_exits_before_listening_is_a_transport_failure() {
    let scratch = Scratch::new();
    let env = scratch.env();
    let logs = Logs::new(&env).unwrap();
    let mut c = Command::new("/bin/sh");
    c.args(["-c", "exit 3"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let error = Server::start(c, logs, "pw", Duration::from_secs(20))
        .await
        .err()
        .unwrap();
    assert_eq!(error, "engine_unreachable:EngineTransportClosed");
}

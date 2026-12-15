use cortex_engine::{
    broker::Broker,
    gateway::{Channel, Credentials, Gateway, GatewayCore},
    schema, wire, Error, FutureResult,
};
use serde_json::{json, Value};
use std::{
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc,
    },
    time::Duration,
};
use tokio::{
    io::{AsyncWriteExt, BufReader},
    net::UnixStream,
};
struct Core {
    restricted: AtomicBool,
    live: AtomicBool,
    calls: AtomicUsize,
}
fn credentials() -> Credentials {
    Credentials::new(
        "ch_123456abcdef".into(),
        std::env::current_dir().unwrap(),
        "fixture-token-only-0123456789".into(),
    )
    .unwrap()
}
fn channel() -> Channel {
    Channel {
        task: "fixture-task".into(),
        attempt: "fixture-attempt".into(),
        owner_epoch: 7,
        principal: "fixture-worker".into(),
        role: "worker".into(),
        profile: Some("worker-backend-dev".into()),
        stage: Some("execution".into()),
    }
}
impl GatewayCore for Core {
    fn supports_channel(&self, channel: &Channel, name: &str) -> bool {
        !self.restricted.load(Ordering::SeqCst)
            || channel.stage.as_deref() == Some("execution") && name == "project_read"
    }
    fn authenticate<'a>(&'a self, c: &'a Credentials) -> FutureResult<'a, Channel> {
        Box::pin(async move {
            if !self.live.load(Ordering::SeqCst) || c.secret() != "fixture-token-only-0123456789" {
                return Err(Error::Forbidden);
            }
            Ok(channel())
        })
    }
    fn execute<'a>(
        &'a self,
        c: &'a Credentials,
        _: &'a Channel,
        name: &'a str,
        args: Value,
        _: Value,
    ) -> FutureResult<'a, Value> {
        Box::pin(async move {
            self.authenticate(c).await?;
            self.calls.fetch_add(1, Ordering::SeqCst);
            assert_eq!(name, "project_read");
            Ok(json!({"content":[{"type":"text","text":args["path"]}]}))
        })
    }
}
fn core() -> Arc<Core> {
    Arc::new(Core {
        restricted: AtomicBool::new(false),
        live: AtomicBool::new(true),
        calls: AtomicUsize::new(0),
    })
}
#[tokio::test]
async fn advertised_schemas_enforce_channel_and_ignore_forged_meta() {
    let c = core();
    let g = Gateway::new(c.clone(), credentials());
    let list = g
        .handle(json!({"jsonrpc":"2.0","id":1,"method":"tools/list"}))
        .await
        .unwrap();
    assert!(list["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .any(|t| t["name"] == "result_submit"));
    for (id, args) in [
        (2, json!({"path":"Cargo.toml","unexpected":true})),
        (3, json!({"path":""})),
        (4, json!({"path":"Cargo.toml"})),
    ] {
        let r=g.handle(json!({"jsonrpc":"2.0","id":id,"method":"tools/call","params":{"name":"project_read","arguments":args,"_meta":{"role":"coordinator","owner_epoch":999}}})).await.unwrap();
        assert_eq!(r.get("result").is_some(), id == 4);
    }
    assert_eq!(c.calls.load(Ordering::SeqCst), 1);
    assert!(g.handle(json!({"jsonrpc":"2.0","method":"tools/call","params":{"name":"project_read","arguments":{"path":"Cargo.toml"}}})).await.is_none());
    assert_eq!(c.calls.load(Ordering::SeqCst), 1);
    c.live.store(false, Ordering::SeqCst);
    assert!(g
        .handle(json!({"jsonrpc":"2.0","id":5,"method":"tools/list"}))
        .await
        .unwrap()
        .get("error")
        .is_some());
    assert!(g.handle(json!({"jsonrpc":"2.0","id":6,"method":"tools/call","params":{"name":"project_read","arguments":{"path":"Cargo.toml"}}})).await.unwrap().get("error").is_some());
}
#[tokio::test]
async fn channel_restriction_filters_discovery_and_calls() {
    let c = core();
    c.restricted.store(true, Ordering::SeqCst);
    let g = Gateway::new(c.clone(), credentials());
    let listing = g
        .handle(json!({"jsonrpc":"2.0","id":1,"method":"tools/list"}))
        .await
        .unwrap();
    let tools = listing["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0]["name"], "project_read");
    let refused=g.handle(json!({"jsonrpc":"2.0","id":2,"method":"tools/call",
        "params":{"name":"result_submit","arguments":{"report":"# Not allowed","summary":"No","checks":[],"request_key":"r"}}})).await.unwrap();
    assert!(refused.get("error").is_some());
    // A tool outside this channel's catalogue is a refusal that names its reason.
    assert_eq!(refused["error"]["code"], -32001);
    assert_eq!(refused["error"]["data"]["code"], "tool_not_offered");
    assert_eq!(
        refused["error"]["message"],
        "authority_refused: tool_not_offered: This tool is not offered to this channel's role and stage. Use only the tools listed by tools/list."
    );
    // Schema-invalid arguments name the code and point at the live schema.
    let invalid = g
        .handle(json!({"jsonrpc":"2.0","id":3,"method":"tools/call",
        "params":{"name":"project_read","arguments":{"path":"a","invented":1}}}))
        .await
        .unwrap();
    assert_eq!(invalid["error"]["code"], -32602);
    assert_eq!(invalid["error"]["data"]["code"], "invalid_arguments");
    assert_eq!(c.calls.load(Ordering::SeqCst), 0);
}
#[tokio::test]
async fn channel_restriction_updates_batch_members_and_guidance() {
    struct NarrowBatch;
    impl GatewayCore for NarrowBatch {
        fn authenticate<'a>(&'a self, _: &'a Credentials) -> FutureResult<'a, Channel> {
            Box::pin(async { Ok(channel()) })
        }
        fn supports_channel(&self, _: &Channel, name: &str) -> bool {
            matches!(name, "read_batch" | "project_read")
        }
        fn execute<'a>(
            &'a self,
            _: &'a Credentials,
            _: &'a Channel,
            _: &'a str,
            _: Value,
            _: Value,
        ) -> FutureResult<'a, Value> {
            Box::pin(async { Err(Error::Forbidden) })
        }
    }
    let gateway = Gateway::new(Arc::new(NarrowBatch), credentials());
    let reply = gateway
        .handle(json!({"jsonrpc":"2.0","id":1,"method":"tools/list"}))
        .await
        .unwrap();
    let tools = reply["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 2);
    let batch = tools.iter().find(|t| t["name"] == "read_batch").unwrap();
    let read = tools.iter().find(|t| t["name"] == "project_read").unwrap();
    assert_eq!(
        batch["inputSchema"]["properties"]["calls"]["items"]["properties"]["tool"]["enum"],
        json!(["project_read"])
    );
    assert_eq!(
        batch["inputSchema"]["properties"]["calls"]["items"]["allOf"][0]["then"]["properties"]
            ["arguments"],
        read["inputSchema"]
    );
    assert!(!batch.to_string().contains("read_large_output"));
    assert!(batch["inputSchema"].get("examples").is_none());
}

#[tokio::test]
async fn result_submit_rejects_extra_fields_without_echoing_values() {
    let c = core();
    let g = Gateway::new(c.clone(), credentials());
    let valid = json!({"report":"# Report","summary":"Summary","checks":[],"request_key":"r","objective_status":"complete"});
    let value = "unexpected-value-not-for-diagnostics";
    let mut top = valid.clone();
    top["artifacts"] = json!(value);
    let mut nested = valid.clone();
    nested["checks"] = json!([{"name":"check","outcome":"passed","closed_by":value}]);
    let mut ambiguous = valid.clone();
    ambiguous["checks[0].closed_by"] = json!(value);
    let mut oversized = valid;
    oversized["é".repeat(129)] = json!(value);
    let shortened = format!(r#"arguments["{}"...]"#, "é".repeat(128));
    for (args, field) in [
        (top, "arguments.artifacts"),
        (nested, "arguments.checks[0].closed_by"),
        (ambiguous, r#"arguments["checks[0].closed_by"]"#),
        (oversized, shortened.as_str()),
    ] {
        let reply = g
            .handle(json!({
                "jsonrpc":"2.0","id":1,"method":"tools/call",
                "params":{"name":"result_submit","arguments":args}
            }))
            .await
            .unwrap();
        assert_eq!(reply["error"]["code"], -32602);
        assert_eq!(reply["error"]["data"]["code"], "invalid_arguments");
        assert_eq!(reply["error"]["data"]["reason"], "unexpected_property");
        assert_eq!(reply["error"]["data"]["field"], field);
        assert!(!reply.to_string().contains(value));
    }
    assert_eq!(c.calls.load(Ordering::SeqCst), 0);
}

#[test]
fn synthesis_submit_excludes_request_keys_and_names_the_gap_feedback_fields() {
    let tools = schema::catalogue("coordinator", None, None).unwrap();
    let tool = tools
        .iter()
        .find(|t| t["name"] == "synthesis_submit")
        .unwrap();
    let input = &tool["inputSchema"];
    assert!(tool["description"]
        .as_str()
        .unwrap()
        .contains("Omit request_key"));
    let item = &input["properties"]["not_verified"]["items"]["properties"]["item"];
    let detail = item["description"].as_str().unwrap();
    assert!(detail.contains("required_not_verified"));
    assert!(detail.contains("unrecognized_not_verified"));
    let mut args = json!({
        "text":"The change is ready.",
        "outcomes":[{"id":"change","status":"done","evidence":"Updated file"}],
        "not_verified":[{"item":"Device check","description":"Device check","blocker":"No device available"}]
    });
    schema::validate(input, &args).unwrap();
    args["request_key"] = json!("invalid");
    assert!(matches!(
        schema::validate(input, &args),
        Err(Error::InvalidField {field, reason:"unexpected_property"}) if field == "arguments.request_key"
    ));
}

#[test]
fn result_submit_accepts_explicit_zero_and_requires_the_checks_array() {
    for (profile, stage) in [
        ("worker-general", "execution"),
        ("worker-code-reviewer", "review"),
    ] {
        let tools = schema::catalogue("worker", Some(profile), Some(stage)).unwrap();
        let tool = tools.iter().find(|t| t["name"] == "result_submit").unwrap();
        assert!(tool["description"]
            .as_str()
            .unwrap()
            .contains("Always include checks"));
        let schema = &tool["inputSchema"];
        let mut args = json!({"report":"# Report","summary":"Summary","request_key":"r"});
        if stage == "execution" {
            args["objective_status"] = json!("complete");
        } else {
            args["verdict"] = json!("APPROVE");
        }
        assert!(matches!(
            schema::validate(schema, &args),
            Err(Error::InvalidField {field, reason:"missing_required_field"}) if field == "arguments.checks"
        ));
        args["checks"] = Value::Null;
        assert!(matches!(
            schema::validate(schema, &args),
            Err(Error::InvalidField {field, reason:"wrong_type"}) if field == "arguments.checks"
        ));
        args["checks"] = json!([]);
        schema::validate(schema, &args).unwrap();
        args["checks"] =
            json!([{"name":"tests","outcome":"passed","tool_call_ref":"native-command:tests"}]);
        schema::validate(schema, &args).unwrap();
        for code in [0, 1, 255] {
            args["checks"][0]["expected_exit_code"] = json!(code);
            schema::validate(schema, &args).unwrap();
        }
        for (code, expected) in [
            (json!(-1), "number_out_of_bounds"),
            (json!(256), "number_out_of_bounds"),
            (json!("0"), "wrong_type"),
            (json!(0.5), "wrong_type"),
            (Value::Null, "wrong_type"),
        ] {
            args["checks"][0]["expected_exit_code"] = code;
            assert!(matches!(
                schema::validate(schema, &args),
                Err(Error::InvalidField {field, reason})
                    if field == "arguments.checks[0].expected_exit_code" && reason == expected
            ));
        }
    }
}

#[test]
fn result_submit_advertises_rejection_and_verbatim_receipts_for_each_variant() {
    for (profile, stage, has_receipts) in [
        ("worker-backend-dev", "execution", true),
        ("worker-code-reviewer", "review", true),
        ("worker-senior-consultant", "execution", false),
    ] {
        let tool = schema::catalogue("worker", Some(profile), Some(stage))
            .unwrap()
            .into_iter()
            .find(|tool| tool["name"] == "result_submit")
            .unwrap();
        assert!(tool["description"].as_str().unwrap().contains(
            "Unknown fields such as artifacts (which belongs to write_report) are rejected."
        ));
        let input = &tool["inputSchema"];
        assert_eq!(input["additionalProperties"], false);
        assert!(input["properties"].get("artifacts").is_none());
        let checks = &input["properties"]["checks"]["items"]["properties"];
        let inline_guidance = "cite the original failure as failed, not the exit-0 rerun as passed";
        assert_eq!(
            tool["description"]
                .as_str()
                .unwrap()
                .contains(inline_guidance),
            has_receipts
        );
        if has_receipts {
            assert!(checks["outcome"]["description"]
                .as_str()
                .unwrap()
                .contains(inline_guidance));
            let description = checks["tool_call_ref"]["description"].as_str().unwrap();
            assert!(description.contains("copy the exact tool_call_ref field"));
            assert!(description.contains("do not add, replace or guess a prefix"));
            assert!(!description.contains("gateway:"));
        } else {
            assert!(checks.get("tool_call_ref").is_none());
        }
    }
}

#[tokio::test]
async fn a_named_core_refusal_keeps_authority_and_its_code() {
    struct Refusing;
    impl GatewayCore for Refusing {
        fn authenticate<'a>(&'a self, _: &'a Credentials) -> FutureResult<'a, Channel> {
            Box::pin(async { Ok(channel()) })
        }
        fn execute<'a>(
            &'a self,
            _: &'a Credentials,
            _: &'a Channel,
            _: &'a str,
            _: Value,
            _: Value,
        ) -> FutureResult<'a, Value> {
            Box::pin(async { Err(Error::Refused("write_denied")) })
        }
    }
    let g = Gateway::new(Arc::new(Refusing), credentials());
    let r = g
        .handle(json!({"jsonrpc":"2.0","id":1,"method":"tools/call",
        "params":{"name":"project_read","arguments":{"path":"src"}}}))
        .await
        .unwrap();
    assert_eq!(r["error"]["code"], -32001);
    assert_eq!(r["error"]["data"]["code"], "write_denied");
    assert_eq!(r["error"]["data"]["retryable"], false);
    assert!(r["error"]["data"]["hint"]
        .as_str()
        .unwrap()
        .contains("protected"));
}
/// Each tool definition is keyed by the sha256 of its canonical JSON (object keys
/// sorted, no whitespace), and every catalogue entry names an existing key. A
/// definition edited in place must be re-keyed, together with its catalogue
/// references; otherwise the key no longer identifies the advertised contract.
#[test]
fn tool_definition_keys_are_the_sha256_of_their_content() {
    use sha2::{Digest, Sha256};
    fn canonical(v: &Value) -> String {
        match v {
            Value::Object(m) => {
                let mut keys: Vec<_> = m.keys().collect();
                keys.sort();
                let fields: Vec<String> = keys
                    .into_iter()
                    .map(|k| format!("{}:{}", Value::String(k.clone()), canonical(&m[k])))
                    .collect();
                format!("{{{}}}", fields.join(","))
            }
            Value::Array(a) => format!(
                "[{}]",
                a.iter().map(canonical).collect::<Vec<_>>().join(",")
            ),
            other => other.to_string(),
        }
    }
    let d: Value = serde_json::from_str(include_str!("../schema/tools.json")).unwrap();
    let tools = d["tools"].as_object().unwrap();
    for (key, tool) in tools {
        let digest = format!("{:x}", Sha256::digest(canonical(tool).as_bytes()));
        assert_eq!(
            &digest, key,
            "tool {} is keyed {key} but its content hashes to {digest}; re-key it and its catalogue references",
            tool["name"]
        );
    }
    for (name, ids) in d["catalogues"].as_object().unwrap() {
        for id in ids.as_array().unwrap() {
            assert!(
                tools.contains_key(id.as_str().unwrap()),
                "catalogue {name} names unknown tool key {id}"
            );
        }
    }
}
/// The coordinator's question options may carry the runtime-owned `after: pause` outcome,
/// in both the single and the batched form; a worker's question may not.
#[test]
fn coordinator_question_options_advertise_the_pause_outcome() {
    let tools = schema::catalogue("coordinator", None, None).unwrap();
    let question = tools
        .iter()
        .find(|t| t["name"] == "user_question_request")
        .unwrap();
    let props = &question["inputSchema"]["properties"];
    for items in [
        &props["options"]["items"],
        &props["questions"]["items"]["properties"]["options"]["items"],
    ] {
        let object = &items["anyOf"][1]["properties"]["after"];
        assert_eq!(object["enum"], serde_json::json!(["pause"]));
        assert!(object["description"]
            .as_str()
            .unwrap()
            .contains("pauses the task"));
    }
    let tools = schema::catalogue("worker", Some("worker-general"), Some("execution")).unwrap();
    if let Some(ask) = tools.iter().find(|t| t["name"] == "ask_question") {
        assert!(!ask.to_string().contains("\"after\""));
    }
}
#[test]
fn catalogues_all_profiles_review_and_no_legacy_mutation_route() {
    let d: Value = serde_json::from_str(include_str!("../schema/tools.json")).unwrap();
    assert_eq!(d["catalogues"].as_object().unwrap().len(), 47);
    assert!(schema::catalogue("untrusted", None, None).is_err());
    assert!(schema::catalogue("worker", Some("invented"), None).is_err());
    for key in d["catalogues"].as_object().unwrap().keys() {
        let p: Vec<_> = key.split('|').collect();
        let tools =
            schema::catalogue(p[0], (!p[1].is_empty()).then_some(p[1]), Some(p[2])).unwrap();
        assert!(tools.iter().any(|t| t["name"] == "create_draft"));
        assert!(!tools.iter().any(|t| matches!(
            t["name"].as_str(),
            Some("delegate" | "accept" | "complete_task")
        )));
    }
    let s = json!({"type":"object","required":["a"],"additionalProperties":false,"properties":{"a":{"type":"array","minItems":1,"uniqueItems":true,"items":{"type":"string","minLength":2,"maxLength":3,"pattern":"^[a-zé]+$"}}}});
    assert!(schema::validate(&s, &json!({"a":["éé"]})).is_ok());
    for value in [
        json!({}),
        json!({"a":["a"]}),
        json!({"a":["abcd"]}),
        json!({"a":["aa","aa"]}),
        json!({"a":["AA"]}),
        json!({"a":["aa"],"b":true}),
    ] {
        assert!(schema::validate(&s, &value).is_err());
    }
}
#[tokio::test]
async fn wire_rejects_duplicates_nested_and_truncated_frames() {
    for bytes in [
        b"{\"a\":1,\"a\":2}".as_slice(),
        b"{\"a\":{\"b\":1,\"b\":2}}".as_slice(),
        b"{} {}".as_slice(),
    ] {
        assert!(wire::parse(bytes).is_err());
    }
    assert!(wire::parse(&vec![b' '; wire::MAX_FRAME + 1]).is_err());
    assert!(wire::read_frame(&mut BufReader::new(b"{}".as_slice()))
        .await
        .is_err());
    let (mut writer, reader) = tokio::io::duplex(64);
    tokio::spawn(async move {
        for chunk in ["{\"x\":\"", "é", "é\"}\n"] {
            writer.write_all(chunk.as_bytes()).await.unwrap();
        }
    });
    assert_eq!(
        wire::read_frame(&mut BufReader::new(reader))
            .await
            .unwrap()
            .unwrap()["x"],
        "éé"
    );
}
async fn connect(b: &Broker, token: &str) -> UnixStream {
    let mut s = UnixStream::connect(b.endpoint()).await.unwrap();
    s.write_all(format!("{token}\n").as_bytes()).await.unwrap();
    s
}
#[tokio::test]
async fn private_broker_relay_secret_free_and_revocation() {
    let c = core();
    let g = Arc::new(Gateway::new(c.clone(), credentials()));
    let b = Broker::new(&std::env::temp_dir(), g).unwrap();
    b.bind_engine(std::process::id()).unwrap();
    let entry = b
        .entry(
            "cortex",
            std::path::Path::new(
                &std::env::var_os("CARGO_BIN_EXE_cortex-mcp-relay")
                    .expect("Cargo test binary: cortex-mcp-relay"),
            ),
        )
        .unwrap();
    let text = serde_json::to_string(&entry).unwrap();
    assert!(!text.contains(credentials().secret()));
    assert!(!text.contains("relay.token"));
    let token =
        std::fs::read_to_string(b.endpoint().parent().unwrap().join("relay.token")).unwrap();
    let mut bad = connect(&b, "wrong").await;
    let _ = wire::write_frame(&mut bad, &json!({"jsonrpc":"2.0","id":1,"method":"ping"})).await;
    assert!(tokio::time::timeout(
        Duration::from_secs(2),
        wire::read_frame(&mut BufReader::new(bad))
    )
    .await
    .unwrap()
    .is_err_or_none());
    assert_eq!(b.tools_receipt().state, "not_observed");
    let mut good = connect(&b, &token).await;
    wire::write_frame(
        &mut good,
        &json!({"jsonrpc":"2.0","id":1,"method":"tools/list"}),
    )
    .await
    .unwrap();
    let mut reader = BufReader::new(good);
    assert!(wire::read_frame(&mut reader)
        .await
        .unwrap()
        .unwrap()
        .get("result")
        .is_some());
    assert_eq!(b.tools_receipt().state, "complete");
    assert_eq!(b.tools_receipt().worker_result_submit_present, Some(true));
    c.live.store(false, Ordering::SeqCst);
    wire::write_frame(
        reader.get_mut(),
        &json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}),
    )
    .await
    .unwrap();
    assert!(wire::read_frame(&mut reader)
        .await
        .unwrap()
        .unwrap()
        .get("error")
        .is_some());
    drop(reader);
    b.shutdown().await.unwrap();
}
/// A relay whose broker is gone ends at once, even while the engine keeps the
/// relay's stdin open and waits for its reply. Left running, the relay would wait
/// for the engine to close that pipe, and the engine for the relay: after a service
/// crash the engine process would never exit and recovery would hold its task.
#[tokio::test]
async fn relay_exits_when_its_broker_goes_away_while_the_engine_holds_its_stdin() {
    use tokio::io::AsyncBufReadExt;
    let c = core();
    let g = Arc::new(Gateway::new(c.clone(), credentials()));
    let b = Broker::new(&std::env::temp_dir(), g).unwrap();
    b.bind_engine(std::process::id()).unwrap();
    let mut relay = tokio::process::Command::new(
        std::env::var_os("CARGO_BIN_EXE_cortex-mcp-relay").expect("Cargo test binary: cortex-mcp-relay"),
    )
        .arg(b.endpoint())
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut stdin = relay.stdin.take().unwrap();
    let mut stdout = BufReader::new(relay.stdout.take().unwrap());
    // One round trip proves the relay is connected before the broker goes away.
    stdin
        .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/list\"}\n")
        .await
        .unwrap();
    let mut line = String::new();
    tokio::time::timeout(Duration::from_secs(10), stdout.read_line(&mut line))
        .await
        .expect("relay reply")
        .unwrap();
    assert!(line.contains("\"result\""), "{line}");
    b.shutdown().await.unwrap();
    let status = tokio::time::timeout(Duration::from_secs(10), relay.wait())
        .await
        .expect("the relay outlived its broker while its stdin stayed open")
        .unwrap();
    assert!(status.success(), "{status:?}");
    drop(stdin);
}
#[tokio::test]
async fn fake_engine_launches_real_stdio_relay_into_bound_gateway() {
    use cortex_engine::{
        engine::{Engine, PermissionDecision, PermissionPolicy},
        environment::{EngineKind, LaunchSpec},
    };
    use std::collections::BTreeMap;
    struct Policy;
    impl PermissionPolicy for Policy {
        fn authority(&self) -> FutureResult<'_, ()> {
            Box::pin(async { Ok(()) })
        }
        fn decide<'a>(
            &'a self,
            _: &'a str,
            _: &'a Value,
            _: u64,
            _: &'a Value,
        ) -> FutureResult<'a, PermissionDecision> {
            Box::pin(async { Ok(PermissionDecision::Cancelled) })
        }
    }
    let c = core();
    let g = Arc::new(Gateway::new(c.clone(), credentials()));
    let b = Broker::new(&std::env::temp_dir(), g).unwrap();
    let home = std::env::current_dir().unwrap();
    let e = Engine::launch(
        LaunchSpec {
            engine: EngineKind::Codex,
            executable: std::env::var_os("CARGO_BIN_EXE_fake-engine")
                .expect("Cargo test binary: fake-engine").into(),
            args: vec!["relay".into()],
            cwd: home.clone(),
            native_home: home.clone(),
            credential_directory: home.clone(),
            base_environment: BTreeMap::new(),
            codex_launcher: None,
            confinement: None,
        },
        Arc::new(Policy),
    )
    .await
    .unwrap();
    b.bind_engine(e.pid()).unwrap();
    e.initialize(Duration::from_secs(3)).await.unwrap();
    let entry = b
        .entry(
            "cortex",
            std::path::Path::new(
                &std::env::var_os("CARGO_BIN_EXE_cortex-mcp-relay")
                    .expect("Cargo test binary: cortex-mcp-relay"),
            ),
        )
        .unwrap();
    e.start_session(&home, vec![entry], Duration::from_secs(3))
        .await
        .unwrap();
    assert_eq!(c.calls.load(Ordering::SeqCst), 1);
    e.shutdown().await.unwrap();
    b.shutdown().await.unwrap();
}
trait Ended {
    fn is_err_or_none(self) -> bool;
}
impl Ended for cortex_engine::Result<Option<Value>> {
    fn is_err_or_none(self) -> bool {
        !matches!(self, Ok(Some(_)))
    }
}

use cortex_mcp::*;
use serde_json::{json, Value};

struct H;
impl ToolHandler for H {
    fn is_implemented(&self, n: &str) -> bool {
        matches!(n, "echo" | "refuse" | "boom")
    }
    fn call(&self, n: &str, a: Value) -> Result<ToolOutput, ToolError> {
        match n {
            "echo" => Ok(ToolOutput::text(a["msg"].as_str().unwrap()).with_structured(json!({"ok":true}))),
            "refuse" => Err(ToolError::refused("nope", "try later")),
            _ => Err(ToolError::Internal("x".into())),
        }
    }
}

fn server() -> Server {
    let schema = json!({"type":"object","properties":{"msg":{"type":"string","minLength":1}},"required":["msg"],"additionalProperties":false});
    Server::new(
        vec![
            ToolDef::new("echo", "Echo", schema.clone()),
            ToolDef::new("refuse", "R", json!({"type":"object"})),
            ToolDef::new("boom", "B", json!({"type":"object"})),
            ToolDef::new("unimplemented", "U", json!({"type":"object"})),
        ],
        H,
    )
}

fn run(lines: &[&str]) -> Vec<Value> {
    let input = lines.join("\n") + "\n";
    let mut out = Vec::new();
    server().serve(input.as_bytes(), &mut out).unwrap();
    String::from_utf8(out).unwrap().lines().map(|l| serde_json::from_str(l).unwrap()).collect()
}

#[test]
fn round_trip() {
    let r = run(&[
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"t","version":"1"}}}"#,
        r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
        r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#,
        r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"echo","arguments":{"msg":"hi"}}}"#,
        r#"{"jsonrpc":"2.0","id":4,"method":"ping"}"#,
    ]);
    assert_eq!(r.len(), 4, "notification must not be answered");
    assert_eq!(r[0]["result"]["protocolVersion"], "2025-11-25");
    assert!(r[0]["result"]["capabilities"]["tools"].is_object());
    let names: Vec<_> = r[1]["result"]["tools"].as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert_eq!(names, ["echo", "refuse", "boom"]);
    assert_eq!(r[2]["result"]["content"][0]["text"], "hi");
    assert_eq!(r[2]["result"]["structuredContent"]["ok"], true);
    assert_eq!(r[2]["result"]["isError"], false);
    assert_eq!(r[3]["result"], json!({}));
}

#[test]
fn version_negotiation() {
    let r = run(&[
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18"}}"#,
        r#"{"jsonrpc":"2.0","id":2,"method":"initialize","params":{"protocolVersion":"1999-01-01"}}"#,
    ]);
    assert_eq!(r[0]["result"]["protocolVersion"], "2025-06-18");
    assert_eq!(r[1]["result"]["protocolVersion"], "2025-11-25");
}

#[test]
fn errors() {
    let r = run(&[
        r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"echo","arguments":{}}}"#,
        r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"echo","arguments":{"msg":"a","x":1}}}"#,
        r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"unimplemented","arguments":{}}}"#,
        r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"refuse","arguments":{}}}"#,
        r#"{"jsonrpc":"2.0","id":5,"method":"nope"}"#,
        r#"{not json"#,
        r#"{"jsonrpc":"2.0","id":6,"method":"tools/call","params":{"name":"boom"}}"#,
    ]);
    assert_eq!(r[0]["error"]["code"], -32602);
    assert_eq!(r[0]["error"]["data"]["field"], "arguments.msg");
    assert_eq!(r[1]["error"]["code"], -32602);
    assert_eq!(r[2]["error"]["code"], -32001);
    assert_eq!(r[2]["error"]["data"]["code"], "tool_not_offered");
    assert_eq!(r[3]["error"]["code"], -32001);
    assert_eq!(r[3]["error"]["data"]["code"], "nope");
    assert_eq!(r[3]["error"]["data"]["hint"], "try later");
    assert_eq!(r[4]["error"]["code"], -32601);
    assert_eq!(r[5]["error"]["code"], -32700);
    assert_eq!(r[6]["error"]["code"], -32603);
}

#[test]
fn trim() {
    let mut s = server();
    s.trim_descriptions(1);
    assert!(s.tools().iter().all(|t| t.description.chars().count() <= 1));
    let mut t = ToolDef::new("a", &"x".repeat(100), json!({}));
    t.trim_description(10);
    assert_eq!(t.description.chars().count(), 10);
}

fn load() -> Catalogue {
    let text = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/../../resources/tools.json")).unwrap();
    Catalogue::from_tools_json(&text).unwrap()
}

#[test]
fn real_catalogue() {
    let c = load();
    let names = |role, profile, stage| -> Vec<String> { c.tools_for(role, profile, stage).into_iter().map(|t| t.name).collect() };
    let co = names("coordinator", None, None);
    for n in ["plan_submit", "answer_submit", "synthesis_submit"] {
        assert!(co.iter().any(|x| x == n), "{n}");
    }
    let w = names("worker", Some("worker-general"), Some("execution"));
    for n in ["result_submit", "project_write", "command_run"] {
        assert!(w.iter().any(|x| x == n), "{n}");
    }
    assert!(c.tools_for("bogus", None, None).is_empty());
    assert!(c.tools_for("worker", None, None).is_empty());
}

#[test]
fn every_schema_is_usable_by_validator() {
    let c = load();
    let mut n = 0;
    for (role, p, s) in [("coordinator", None, None), ("worker", Some("worker-general"), Some("execution")), ("worker", Some("worker-code-reviewer"), Some("review")), ("worker", Some("worker-explorer"), Some("execution"))] {
        for t in c.tools_for(role, p, s) {
            assert!(t.input_schema.is_object(), "{}", t.name);
            // Must not panic; a schema-valid example (if given) must be accepted.
            let _ = validate(&t.input_schema, &json!({}));
            if let Some(ex) = t.input_schema["examples"].as_array() {
                for e in ex {
                    validate(&t.input_schema, e).unwrap_or_else(|e2| panic!("{}: {e2}", t.name));
                }
            }
            assert!(t.to_json()["inputSchema"].is_object());
            n += 1;
        }
    }
    assert!(n > 20);
}

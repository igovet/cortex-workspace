//! Trivial MCP stdio server (newline-delimited JSON-RPC) with one tool: `echo`.
use serde_json::{json, Value};
use std::io::{BufRead, Write};

fn main() {
    let stdin = std::io::stdin();
    let mut out = std::io::stdout();
    for line in stdin.lock().lines() {
        let Ok(line) = line else { break };
        let Ok(v) = serde_json::from_str::<Value>(&line) else { continue };
        let Some(id) = v.get("id").cloned() else { continue };
        let result = match v["method"].as_str().unwrap_or("") {
            "initialize" => json!({
                "protocolVersion": v["params"]["protocolVersion"].as_str().unwrap_or("2024-11-05"),
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "echo-mcp", "version": "0.1.0"}
            }),
            "tools/list" => json!({"tools":[{
                "name":"echo","description":"Echo text back",
                "inputSchema":{"type":"object","properties":{"text":{"type":"string"}},"required":["text"]}
            }]}),
            "tools/call" => {
                if v["params"]["name"] == "echo" {
                    let text = v["params"]["arguments"]["text"].as_str().unwrap_or("");
                    json!({"content":[{"type":"text","text":text}],"isError":false})
                } else {
                    json!({"content":[{"type":"text","text":"unknown tool"}],"isError":true})
                }
            }
            _ => {
                let e = json!({"jsonrpc":"2.0","id":id,"error":{"code":-32601,"message":"method not found"}});
                writeln!(out, "{e}").ok();
                out.flush().ok();
                continue;
            }
        };
        writeln!(out, "{}", json!({"jsonrpc":"2.0","id":id,"result":result})).ok();
        out.flush().ok();
    }
}

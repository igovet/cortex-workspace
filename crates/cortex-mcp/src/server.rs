use crate::catalogue::ToolDef;
use crate::schema;
use serde_json::{json, Value};
use std::io::{BufRead, Write};

const LATEST: &str = "2025-11-25";
const KNOWN_VERSIONS: [&str; 4] = ["2024-11-05", "2025-03-26", "2025-06-18", LATEST];
const VALIDATION_HINT: &str = "The arguments do not match this tool's advertised inputSchema. Send only its exact properties within their bounds.";

#[derive(Debug, Clone, Default, PartialEq)]
pub struct ToolOutput {
    pub text: String,
    pub structured: Option<Value>,
}

impl ToolOutput {
    pub fn text(t: impl Into<String>) -> Self {
        Self { text: t.into(), structured: None }
    }
    pub fn with_structured(mut self, v: Value) -> Self {
        self.structured = Some(v);
        self
    }
}

#[derive(Debug, Clone, thiserror::Error)]
pub enum ToolError {
    /// Authority/state refusal -> JSON-RPC error -32001 with data{code,hint}.
    #[error("authority_refused: {code}: {hint}")]
    Refused { code: String, message: String, hint: String },
    /// Bad arguments -> -32602.
    #[error("invalid_arguments: {0}")]
    Invalid(String),
    /// Unexpected failure -> -32603.
    #[error("internal error: {0}")]
    Internal(String),
}

impl ToolError {
    pub fn refused(code: &str, hint: &str) -> Self {
        Self::Refused { code: code.into(), message: code.into(), hint: hint.into() }
    }
}

pub trait ToolHandler: Send + Sync {
    /// Whether this handler implements `name`; only implemented tools are advertised.
    fn is_implemented(&self, name: &str) -> bool;
    fn call(&self, name: &str, args: Value) -> Result<ToolOutput, ToolError>;
}

pub struct Server {
    tools: Vec<ToolDef>,
    handler: Box<dyn ToolHandler>,
    server_name: String,
    server_version: String,
}

impl Server {
    /// Advertises only the tools the handler implements.
    pub fn new(tools: Vec<ToolDef>, handler: impl ToolHandler + 'static) -> Self {
        let tools = tools.into_iter().filter(|t| handler.is_implemented(&t.name)).collect();
        Self {
            tools,
            handler: Box::new(handler),
            server_name: "cortex".into(),
            server_version: env!("CARGO_PKG_VERSION").into(),
        }
    }

    pub fn with_server_info(mut self, name: &str, version: &str) -> Self {
        self.server_name = name.into();
        self.server_version = version.into();
        self
    }

    /// Shorten advertised descriptions (full by default).
    pub fn trim_descriptions(&mut self, max_chars: usize) {
        crate::catalogue::trim_descriptions(&mut self.tools, max_chars);
    }

    pub fn tools(&self) -> &[ToolDef] {
        &self.tools
    }

    /// Handle one JSON-RPC message; `None` for notifications.
    pub fn handle(&self, request: Value) -> Option<Value> {
        let id = request.get("id").cloned();
        let bad_id = id.as_ref().is_some_and(|v| !v.is_string() && v.as_i64().is_none());
        if request["jsonrpc"] != "2.0" || !request["method"].is_string() || bad_id {
            return Some(err(Value::Null, -32600, "Invalid request", None));
        }
        let id = id?; // notifications are ignored
        let params = request.get("params").cloned().unwrap_or_else(|| json!({}));
        Some(match self.dispatch(request["method"].as_str().unwrap(), params) {
            Ok(result) => json!({"jsonrpc":"2.0","id":id,"result":result}),
            Err(e) => {
                let (code, msg, data) = e;
                err(id, code, &msg, data)
            }
        })
    }

    fn dispatch(&self, method: &str, p: Value) -> Result<Value, (i64, String, Option<Value>)> {
        match method {
            "initialize" => {
                let Some(v) = p["protocolVersion"].as_str() else {
                    return Err(invalid_args("initialize requires protocolVersion"));
                };
                let version = if KNOWN_VERSIONS.contains(&v) { v } else { LATEST };
                Ok(json!({"protocolVersion":version,"capabilities":{"tools":{"listChanged":false}},
                    "serverInfo":{"name":self.server_name,"version":self.server_version}}))
            }
            "ping" => Ok(json!({})),
            "tools/list" => Ok(json!({"tools": self.tools.iter().map(ToolDef::to_json).collect::<Vec<_>>()})),
            "tools/call" => self.call(p),
            m => Err((-32601, format!("Method not found: {m}"), None)),
        }
    }

    fn call(&self, p: Value) -> Result<Value, (i64, String, Option<Value>)> {
        // Unknown params fields are tolerated: newer MCP revisions add optional ones.
        if !p.is_object() {
            return Err(invalid_args("params must be an object"));
        }
        let name = p["name"].as_str().ok_or_else(|| invalid_args("name is required"))?;
        let args = p.get("arguments").cloned().unwrap_or_else(|| json!({}));
        let Some(tool) = self.tools.iter().find(|t| t.name == name) else {
            return Err(refusal("tool_not_offered", "This tool is not offered on this channel; call tools/list for the available tools."));
        };
        if let Err(e) = schema::validate(&tool.input_schema, &args) {
            return Err((
                -32602,
                format!("invalid_arguments: {}: {} ({VALIDATION_HINT})", e.field, e.reason),
                Some(json!({"code":"invalid_arguments","field":e.field,"reason":e.reason,"hint":VALIDATION_HINT})),
            ));
        }
        match self.handler.call(name, args) {
            Ok(out) => {
                let mut r = json!({"content":[{"type":"text","text":out.text}],"isError":false});
                if let Some(s) = out.structured {
                    r["structuredContent"] = s;
                }
                Ok(r)
            }
            Err(ToolError::Refused { code, hint, .. }) => Err(refusal(&code, &hint)),
            Err(ToolError::Invalid(m)) => Err((
                -32602,
                format!("invalid_arguments: {m}"),
                Some(json!({"code":"invalid_arguments","retryable":false,"hint":m})),
            )),
            Err(ToolError::Internal(m)) => Err((-32603, format!("internal error: {m}"), None)),
        }
    }

    /// Serve newline-delimited JSON-RPC until EOF.
    pub fn serve<R: BufRead, W: Write>(&self, reader: R, mut writer: W) -> std::io::Result<()> {
        for line in reader.lines() {
            let line = line?;
            if line.trim().is_empty() {
                continue;
            }
            let reply = match serde_json::from_str::<Value>(&line) {
                Ok(Value::Array(_)) => Some(err(Value::Null, -32600, "Batch requests are not supported", None)),
                Ok(v) => self.handle(v),
                Err(e) => Some(err(Value::Null, -32700, &format!("Parse error: {e}"), None)),
            };
            if let Some(r) = reply {
                writeln!(writer, "{r}")?;
                writer.flush()?;
            }
        }
        Ok(())
    }
}

/// Serve on the process stdin/stdout (blocking).
pub fn serve_stdio(server: &Server) -> std::io::Result<()> {
    server.serve(std::io::stdin().lock(), std::io::stdout().lock())
}

fn err(id: Value, code: i64, message: &str, data: Option<Value>) -> Value {
    let mut e = json!({"code":code,"message":message});
    if let Some(d) = data {
        e["data"] = d;
    }
    json!({"jsonrpc":"2.0","id":id,"error":e})
}

fn invalid_args(msg: &str) -> (i64, String, Option<Value>) {
    (
        -32602,
        format!("invalid_arguments: {msg}"),
        Some(json!({"code":"invalid_arguments","retryable":false,"hint":msg})),
    )
}

fn refusal(code: &str, hint: &str) -> (i64, String, Option<Value>) {
    (
        -32001,
        format!("authority_refused: {code}: {hint}"),
        Some(json!({"code":code,"retryable":false,"hint":hint})),
    )
}

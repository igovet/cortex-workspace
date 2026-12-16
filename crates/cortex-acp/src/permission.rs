//! Classification of `session/request_permission`: only Cortex MCP tools are allowed.
use serde_json::{json, Value};

/// How claude-agent-acp names a tool of the `cortex` MCP server.
pub const CORTEX_MCP_TOOL_PREFIX: &str = "mcp__cortex__";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    /// Select this offered allow option.
    Allow(String),
    /// Select this offered reject option.
    Reject(String),
    /// No suitable option offered: cancel.
    Cancel,
}

/// Engine-declared tool name (`toolCall.name` or `_meta.claudeCode.toolName`).
pub fn tool_name(params: &Value) -> Option<&str> {
    let call = &params["toolCall"];
    call["name"]
        .as_str()
        .or_else(|| call["_meta"]["claudeCode"]["toolName"].as_str())
}

/// True when the request concerns a tool of the `cortex` MCP server.
/// Claude: `mcp__cortex__x`; OpenCode: `cortex_x`; Codex: the call names the
/// server `cortex` in `rawInput.server` or a `cortex`-prefixed title.
pub fn is_cortex_tool(params: &Value) -> bool {
    if let Some(name) = tool_name(params) {
        return name.starts_with(CORTEX_MCP_TOOL_PREFIX) || name.starts_with("cortex_");
    }
    let call = &params["toolCall"];
    if call["rawInput"]["server"] == "cortex" {
        return true;
    }
    call["title"].as_str().is_some_and(|t| {
        t.starts_with(CORTEX_MCP_TOOL_PREFIX) || t.starts_with("cortex/") || t.starts_with("cortex.")
    })
}

fn option_of(params: &Value, kinds: &[&str]) -> Option<String> {
    let options = params["options"].as_array()?;
    kinds.iter().find_map(|kind| {
        options.iter().find_map(|o| {
            (o["kind"] == *kind)
                .then(|| o["optionId"].as_str())
                .flatten()
                .filter(|id| !id.is_empty())
                .map(str::to_owned)
        })
    })
}

pub fn decide(params: &Value) -> Decision {
    if is_cortex_tool(params) {
        if let Some(id) = option_of(params, &["allow_once", "allow_always"]) {
            return Decision::Allow(id);
        }
    }
    match option_of(params, &["reject_once", "reject_always"]) {
        Some(id) => Decision::Reject(id),
        None => Decision::Cancel,
    }
}

/// The JSON-RPC `result` for a decision (note the nested `outcome.outcome`).
pub fn result_for(d: &Decision) -> Value {
    match d {
        Decision::Allow(id) | Decision::Reject(id) => {
            json!({"outcome":{"outcome":"selected","optionId":id}})
        }
        Decision::Cancel => json!({"outcome":{"outcome":"cancelled"}}),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn opts() -> Value {
        json!([{"optionId":"aa","kind":"allow_always"},{"optionId":"a","kind":"allow_once"},{"optionId":"r","kind":"reject_once"}])
    }

    #[test]
    fn allows_cortex_tool_preferring_one_shot() {
        let p = json!({"toolCall":{"_meta":{"claudeCode":{"toolName":"mcp__cortex__plan_submit"}}},"options":opts()});
        assert_eq!(decide(&p), Decision::Allow("a".into()));
        assert_eq!(
            result_for(&decide(&p)),
            json!({"outcome":{"outcome":"selected","optionId":"a"}})
        );
    }

    #[test]
    fn rejects_other_tools() {
        let p = json!({"toolCall":{"name":"Bash"},"options":opts()});
        assert_eq!(decide(&p), Decision::Reject("r".into()));
        let p = json!({"toolCall":{"name":"mcp__other__x"},"options":[{"optionId":"a","kind":"allow_once"}]});
        assert_eq!(decide(&p), Decision::Cancel);
        assert_eq!(
            result_for(&Decision::Cancel),
            json!({"outcome":{"outcome":"cancelled"}})
        );
    }

    #[test]
    fn codex_and_opencode_shapes() {
        let p = json!({"toolCall":{"rawInput":{"server":"cortex"}},"options":opts()});
        assert!(matches!(decide(&p), Decision::Allow(_)));
        let p = json!({"toolCall":{"name":"cortex_plan_submit"},"options":opts()});
        assert!(matches!(decide(&p), Decision::Allow(_)));
        let p = json!({"toolCall":{"title":"cortexish"},"options":opts()});
        assert!(matches!(decide(&p), Decision::Reject(_)));
    }
}

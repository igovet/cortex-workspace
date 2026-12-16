//! Pure ACP message building and parsing (no IO).
use crate::error::{AcpError, Result};
use crate::events::StopReason;
use crate::launch::EngineKind;
use serde_json::{json, Value};

pub fn request(id: u64, method: &str, params: Value) -> Value {
    json!({"jsonrpc":"2.0","id":id,"method":method,"params":params})
}

pub fn notification(method: &str, params: Value) -> Value {
    json!({"jsonrpc":"2.0","method":method,"params":params})
}

pub fn error_response(id: &Value, code: i64, message: &str) -> Value {
    json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":message}})
}

pub fn result_response(id: &Value, result: Value) -> Value {
    json!({"jsonrpc":"2.0","id":id,"result":result})
}

pub fn initialize_params(engine: EngineKind) -> Value {
    let caps = if engine == EngineKind::CodexAcp {
        json!({"session":{"notices":{}}})
    } else {
        json!({})
    };
    json!({"protocolVersion":1,"clientCapabilities":caps})
}

pub fn check_initialize(r: &Value) -> Result<()> {
    if r["protocolVersion"] != 1 {
        return Err(AcpError::Protocol("unsupported protocolVersion".into()));
    }
    Ok(())
}

/// `(sessionId, configOptions)` from a `session/new` result.
pub fn parse_new_session(r: &Value) -> Result<(String, Value)> {
    let id = r["sessionId"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| AcpError::Protocol("session/new without sessionId".into()))?;
    Ok((id.to_owned(), r.get("configOptions").cloned().unwrap_or(json!([]))))
}

pub fn prompt_params(session: &str, text: &str) -> Value {
    json!({"sessionId":session,"prompt":[{"type":"text","text":text}]})
}

pub fn cancel_params(session: &str) -> Value {
    json!({"sessionId":session})
}

pub fn set_config_params(session: &str, config_id: &str, value: &str) -> Value {
    json!({"sessionId":session,"configId":config_id,"value":value})
}

pub fn parse_prompt_result(r: &Value) -> Result<StopReason> {
    r["stopReason"]
        .as_str()
        .map(StopReason::parse)
        .ok_or_else(|| AcpError::Protocol("prompt reply without stopReason".into()))
}

pub fn check_option_confirmed(r: &Value, id: &str, value: &str) -> Result<()> {
    let ok = r["configOptions"]
        .as_array()
        .is_some_and(|a| a.iter().any(|o| o["id"] == id && o["currentValue"] == value));
    if ok {
        Ok(())
    } else {
        Err(AcpError::Protocol("set_config_option not confirmed".into()))
    }
}

/// Resolve a parameter name to an advertised option id (`effort`/`thought_level`
/// map to the single `thought_level` select option).
pub fn advertised_option(options: &Value, parameter: &str) -> Option<String> {
    let options = options.as_array()?;
    if options.iter().any(|o| o["id"] == parameter) {
        return Some(parameter.to_owned());
    }
    if !matches!(parameter, "thought_level" | "effort") {
        return None;
    }
    let mut it = options
        .iter()
        .filter(|o| o["category"] == "thought_level" && o["type"] == "select");
    match (it.next(), it.next()) {
        (Some(o), None) => o["id"].as_str().map(str::to_owned),
        _ => None,
    }
}

/// Whether `option` offers `value` (flat or grouped options).
pub fn supports(options: &Value, option: &str, value: &str) -> bool {
    options.as_array().is_some_and(|a| {
        a.iter().any(|o| {
            o["id"] == option
                && o["options"].as_array().is_some_and(|a| {
                    a.iter().any(|v| {
                        v["value"] == value
                            || v["options"]
                                .as_array()
                                .is_some_and(|a| a.iter().any(|v| v["value"] == value))
                    })
                })
        })
    })
}

/// The advertised value to send for a requested `value`: the exact value, else the single advertised
/// variant of that family (`opus` -> `opus[1m]`, as claude-agent-acp names its models).
pub fn resolve_value(options: &Value, option: &str, value: &str) -> Option<String> {
    if supports(options, option, value) {
        return Some(value.to_owned());
    }
    let prefix = format!("{value}[");
    let o = options.as_array()?.iter().find(|o| o["id"] == option)?;
    let mut found = o["options"].as_array()?.iter().filter_map(|v| v["value"].as_str()).filter(|v| v.starts_with(&prefix));
    match (found.next(), found.next()) {
        (Some(v), None) => Some(v.to_owned()),
        _ => None,
    }
}

/// An incoming frame from the engine, classified.
#[derive(Debug, Clone, PartialEq)]
pub enum Incoming {
    Request { id: Value, method: String, params: Value },
    Notification { method: String, params: Value },
    Reply { id: u64, result: std::result::Result<Value, (i64, String, Option<Value>)> },
}

pub fn classify(mut v: Value) -> std::result::Result<Incoming, &'static str> {
    if v["jsonrpc"] != "2.0" {
        return Err("not_jsonrpc_2");
    }
    if let Some(method) = v["method"].as_str().map(str::to_owned) {
        let params = v["params"].take();
        return Ok(match v.get("id").cloned() {
            Some(id) => {
                if !(id.is_string() || id.as_i64().is_some()) {
                    return Err("invalid_request_id");
                }
                Incoming::Request { id, method, params }
            }
            None => Incoming::Notification { method, params },
        });
    }
    let id = v["id"].as_u64().ok_or("invalid_reply_id")?;
    if v.get("result").is_some() == v.get("error").is_some() {
        return Err("malformed_reply");
    }
    let result = match v.get("error") {
        Some(e) => Err((
            e["code"].as_i64().unwrap_or(0),
            e["message"].as_str().unwrap_or("").to_owned(),
            e.get("data").cloned(),
        )),
        None => Ok(v["result"].take()),
    };
    Ok(Incoming::Reply { id, result })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_messages() {
        assert_eq!(request(3, "m", json!({})), json!({"jsonrpc":"2.0","id":3,"method":"m","params":{}}));
        assert!(notification("n", json!({})).get("id").is_none());
        assert_eq!(initialize_params(EngineKind::ClaudeAgentAcp)["clientCapabilities"], json!({}));
        assert!(initialize_params(EngineKind::CodexAcp)["clientCapabilities"]["session"].is_object());
        assert_eq!(prompt_params("s", "t")["prompt"][0], json!({"type":"text","text":"t"}));
        assert_eq!(error_response(&json!("q"), -32601, "x")["error"]["code"], -32601);
        assert_eq!(result_response(&json!(1), json!({}))["id"], 1);
    }

    #[test]
    fn parses_results() {
        assert!(check_initialize(&json!({"protocolVersion":2})).is_err());
        assert!(check_initialize(&json!({"protocolVersion":1})).is_ok());
        assert!(parse_new_session(&json!({})).is_err());
        assert_eq!(parse_new_session(&json!({"sessionId":"a"})).unwrap().1, json!([]));
        assert_eq!(parse_prompt_result(&json!({"stopReason":"max_tokens"})).unwrap(), StopReason::MaxTokens);
        assert!(parse_prompt_result(&json!({})).is_err());
        let r = json!({"configOptions":[{"id":"m","currentValue":"x"}]});
        assert!(check_option_confirmed(&r, "m", "x").is_ok());
        assert!(check_option_confirmed(&r, "m", "y").is_err());
    }

    #[test]
    fn option_resolution() {
        let o = json!([{"id":"reasoning_effort","type":"select","category":"thought_level",
            "options":[{"value":"low"},{"group":"g","options":[{"value":"high"}]}]},{"id":"model"}]);
        assert_eq!(advertised_option(&o, "effort").as_deref(), Some("reasoning_effort"));
        assert_eq!(advertised_option(&o, "model").as_deref(), Some("model"));
        assert_eq!(advertised_option(&o, "other"), None);
        assert!(supports(&o, "reasoning_effort", "low"));
        assert!(supports(&o, "reasoning_effort", "high"));
        assert!(!supports(&o, "reasoning_effort", "zzz"));
    }

    #[test]
    fn classifies_incoming() {
        assert!(matches!(classify(json!({"jsonrpc":"2.0","id":"a","method":"m"})), Ok(Incoming::Request { .. })));
        assert!(matches!(classify(json!({"jsonrpc":"2.0","method":"m"})), Ok(Incoming::Notification { .. })));
        assert!(matches!(classify(json!({"jsonrpc":"2.0","id":1,"result":{}})), Ok(Incoming::Reply { id: 1, result: Ok(_) })));
        assert!(matches!(classify(json!({"jsonrpc":"2.0","id":1,"error":{"code":-1,"message":"m"}})), Ok(Incoming::Reply { result: Err((-1, _, None)), .. })));
        assert!(classify(json!({"id":1,"result":{}})).is_err());
        assert!(classify(json!({"jsonrpc":"2.0","id":1})).is_err());
        assert!(classify(json!({"jsonrpc":"2.0","id":1.5,"method":"m"})).is_err());
        assert!(classify(json!({"jsonrpc":"2.0","id":"x","result":1,"error":{}})).is_err());
    }
}

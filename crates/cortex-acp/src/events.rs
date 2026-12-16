use crate::session::SessionId;
use serde_json::Value;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StopReason {
    EndTurn,
    MaxTokens,
    MaxTurnRequests,
    Refusal,
    Cancelled,
    Other(String),
}

impl StopReason {
    pub fn parse(s: &str) -> Self {
        match s {
            "end_turn" => Self::EndTurn,
            "max_tokens" => Self::MaxTokens,
            "max_turn_requests" => Self::MaxTurnRequests,
            "refusal" => Self::Refusal,
            "cancelled" => Self::Cancelled,
            o => Self::Other(o.to_owned()),
        }
    }
}

/// Summary of a `tool_call` / `tool_call_update` session update.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolCallInfo {
    pub id: String,
    pub title: Option<String>,
    pub status: Option<String>,
    pub kind: Option<String>,
    /// Engine-declared tool name (`_meta.claudeCode.toolName`).
    pub tool_name: Option<String>,
    pub is_update: bool,
}

#[derive(Debug, Clone)]
pub enum AcpEvent {
    /// A `session/update` notification (`update` is `params.update`).
    Update { session: SessionId, update: Value },
    /// A permission request was answered.
    Permission {
        session: SessionId,
        tool: Option<String>,
        allowed: bool,
    },
    /// Any other notification from the engine.
    Notice { method: String, params: Value },
    /// The engine connection ended (EOF or protocol failure).
    Closed { reason: String },
}

impl AcpEvent {
    /// Text of an `agent_message_chunk` update.
    pub fn agent_text(&self) -> Option<&str> {
        match self {
            Self::Update { update, .. } if update["sessionUpdate"] == "agent_message_chunk" => {
                update["content"]["text"].as_str()
            }
            _ => None,
        }
    }

    pub fn tool_call(&self) -> Option<ToolCallInfo> {
        let Self::Update { update, .. } = self else {
            return None;
        };
        let is_update = match update["sessionUpdate"].as_str()? {
            "tool_call" => false,
            "tool_call_update" => true,
            _ => return None,
        };
        let s = |k: &str| update[k].as_str().map(str::to_owned);
        Some(ToolCallInfo {
            id: s("toolCallId")?,
            title: s("title"),
            status: s("status"),
            kind: s("kind"),
            tool_name: update["_meta"]["claudeCode"]["toolName"]
                .as_str()
                .map(str::to_owned),
            is_update,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn extracts_text_and_tool_calls() {
        let ev = |u: Value| AcpEvent::Update { session: SessionId("s".into()), update: u };
        let t = ev(json!({"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"hi"}}));
        assert_eq!(t.agent_text(), Some("hi"));
        assert!(t.tool_call().is_none());
        let c = ev(json!({"sessionUpdate":"tool_call_update","toolCallId":"1","status":"completed","title":"x"}));
        let info = c.tool_call().unwrap();
        assert!(info.is_update);
        assert_eq!(info.status.as_deref(), Some("completed"));
        assert!(c.agent_text().is_none());
        assert_eq!(StopReason::parse("end_turn"), StopReason::EndTurn);
    }
}

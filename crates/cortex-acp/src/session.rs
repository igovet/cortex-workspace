//! Per-session configuration and engine-specific `session/new` construction.
use crate::launch::EngineKind;
use serde_json::{json, Value};
use std::path::PathBuf;

/// Native Claude Code tools no Cortex session is offered (all project access goes
/// through Cortex MCP tools).
pub const CLAUDE_DISALLOWED_TOOLS: &[&str] = &[
    "Bash", "BashOutput", "KillShell", "KillBash", "PowerShell", "Edit", "MultiEdit", "Write",
    "NotebookEdit", "Skill", "Agent", "Task", "Workflow", "TeamCreate", "TeamDelete",
    "SendMessage", "ScheduleWakeup", "Monitor", "CronCreate", "CronDelete", "CronList",
    "RemoteTrigger", "EnterWorktree", "ExitWorktree", "PushNotification", "EnterPlanMode",
    "ExitPlanMode", "TaskStop", "Artifact", "SendFeedback",
    // Project reads also go through Cortex tools.
    "Read", "Grep", "Glob",
];

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SessionId(pub String);

impl SessionId {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}
impl std::fmt::Display for SessionId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// An MCP stdio server handed to the engine in `session/new`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpServerEntry {
    pub name: String,
    pub command: String,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
}

impl McpServerEntry {
    /// ACP wire form: `{name, command, args, env:[{name,value}]}`.
    pub fn to_json(&self) -> Value {
        json!({
            "name": self.name,
            "command": self.command,
            "args": self.args,
            "env": self.env.iter().map(|(k, v)| json!({"name":k,"value":v})).collect::<Vec<_>>(),
        })
    }
}

#[derive(Debug, Clone)]
pub struct SessionConfig {
    pub cwd: PathBuf,
    pub system_prompt: String,
    pub mcp_servers: Vec<McpServerEntry>,
    pub model: Option<String>,
    pub effort: Option<String>,
    /// Where `model-instructions.md` is written for Codex/OpenCode.
    pub instructions_dir: PathBuf,
}

impl SessionConfig {
    pub fn new(
        cwd: impl Into<PathBuf>,
        system_prompt: impl Into<String>,
        instructions_dir: impl Into<PathBuf>,
    ) -> Self {
        Self {
            cwd: cwd.into(),
            system_prompt: system_prompt.into(),
            mcp_servers: vec![],
            model: None,
            effort: None,
            instructions_dir: instructions_dir.into(),
        }
    }
}

/// `_meta` for claude-agent-acp (`_meta.claudeCode.options` + `systemPrompt`).
pub fn claude_session_meta(system_prompt: &str) -> Value {
    json!({
        "systemPrompt": system_prompt,
        "claudeCode": {"options": {
            "allowDangerouslySkipPermissions": false,
            "settingSources": ["project"],
            "strictMcpConfig": true,
            "plugins": [],
            "skills": [],
            "settings": {"disableAllHooks": true, "autoMemoryEnabled": false},
            "managedSettings": {"disableAllHooks": true, "autoMemoryEnabled": false},
            "disallowedTools": CLAUDE_DISALLOWED_TOOLS,
        }}
    })
}

/// Params of `session/new` for the engine.
pub fn new_session_params(engine: EngineKind, cfg: &SessionConfig) -> Value {
    let mut p = json!({
        "cwd": cfg.cwd,
        "mcpServers": cfg.mcp_servers.iter().map(McpServerEntry::to_json).collect::<Vec<_>>(),
    });
    if engine == EngineKind::ClaudeAgentAcp {
        p["_meta"] = claude_session_meta(&cfg.system_prompt);
    }
    p
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claude_params_carry_meta_and_servers() {
        let mut cfg = SessionConfig::new("/w", "SYS", "/i");
        cfg.mcp_servers.push(McpServerEntry {
            name: "cortex".into(),
            command: "/bin/cortex".into(),
            args: vec!["mcp".into()],
            env: vec![("CORTEX_HOME".into(), "/h".into())],
        });
        let p = new_session_params(EngineKind::ClaudeAgentAcp, &cfg);
        assert_eq!(p["cwd"], "/w");
        assert_eq!(p["mcpServers"][0]["env"][0], json!({"name":"CORTEX_HOME","value":"/h"}));
        assert_eq!(p["_meta"]["systemPrompt"], "SYS");
        let o = &p["_meta"]["claudeCode"]["options"];
        assert_eq!(o["strictMcpConfig"], true);
        assert!(o["disallowedTools"].as_array().unwrap().contains(&json!("Bash")));
        assert_eq!(o["settingSources"], json!(["project"]));
        assert!(new_session_params(EngineKind::CodexAcp, &cfg).get("_meta").is_none());
    }
}

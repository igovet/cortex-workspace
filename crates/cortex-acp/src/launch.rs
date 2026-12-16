//! Engine launch specification: argv, environment allowlist, engine specifics.
use crate::error::{AcpError, Result};
use crate::session::SessionConfig;
use serde_json::json;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EngineKind {
    ClaudeAgentAcp,
    CodexAcp,
    OpenCode,
}

pub const CODEX_CONFIG: &str = "CODEX_CONFIG";
pub const OPENCODE_AGENT: &str = "cortex";
const CODEX_DISABLED_FEATURES: &[&str] = &[
    "multi_agent",
    "multi_agent_v2",
    "plugins",
    "hooks",
    "apps",
    "shell_tool",
    "view_image",
];
const OPENCODE_DENIED_TOOLS: &[&str] = &[
    "read", "glob", "grep", "edit", "write", "patch", "shell", "task", "question", "skill",
    "opencode_*",
];

#[derive(Debug, Clone)]
pub struct LaunchSpec {
    pub engine: EngineKind,
    pub argv: Vec<String>,
    pub cwd: PathBuf,
    pub env: Vec<(String, String)>,
    pub credential_dir: Option<PathBuf>,
}

fn allowed_inherited(key: &str) -> bool {
    matches!(key, "PATH" | "LANG" | "TZ" | "USER" | "LOGNAME" | "HOME") || key.starts_with("LC_")
}

impl LaunchSpec {
    /// Build a spec from the current process environment, applying the allowlist
    /// (PATH, LANG, LC_*, TZ, USER, LOGNAME, HOME) and the engine credential env.
    pub fn new(
        engine: EngineKind,
        argv: Vec<String>,
        cwd: impl Into<PathBuf>,
        credential_dir: Option<PathBuf>,
    ) -> Self {
        Self::with_base_env(engine, argv, cwd, credential_dir, std::env::vars())
    }

    pub fn with_base_env(
        engine: EngineKind,
        argv: Vec<String>,
        cwd: impl Into<PathBuf>,
        credential_dir: Option<PathBuf>,
        base: impl IntoIterator<Item = (String, String)>,
    ) -> Self {
        let mut env: Vec<(String, String)> = base
            .into_iter()
            .filter(|(k, _)| allowed_inherited(k))
            .collect();
        if let Some(dir) = &credential_dir {
            let (key, path) = match engine {
                EngineKind::CodexAcp => ("CODEX_HOME", Some(dir.as_path())),
                EngineKind::ClaudeAgentAcp => ("CLAUDE_CONFIG_DIR", Some(dir.as_path())),
                EngineKind::OpenCode => {
                    // XDG_DATA_HOME is the parent of an `opencode` directory.
                    let p = if dir.file_name().and_then(|s| s.to_str()) == Some("opencode") {
                        dir.parent()
                    } else {
                        Some(dir.as_path())
                    };
                    ("XDG_DATA_HOME", p)
                }
            };
            if let Some(p) = path {
                set(&mut env, key, p.to_string_lossy().into_owned());
            }
        }
        match engine {
            EngineKind::CodexAcp => {
                set(&mut env, "NO_BROWSER", "1".into());
                set(&mut env, CODEX_CONFIG, codex_config(None, None));
            }
            EngineKind::OpenCode => {
                set(
                    &mut env,
                    "OPENCODE_CONFIG_CONTENT",
                    opencode_config(&[], None),
                );
                set(&mut env, "OPENCODE_DISABLE_PROJECT_CONFIG", "1".into());
                set(&mut env, "OPENCODE_DISABLE_AUTOUPDATE", "1".into());
            }
            EngineKind::ClaudeAgentAcp => {}
        }
        Self {
            engine,
            argv,
            cwd: cwd.into(),
            env,
            credential_dir,
        }
    }

    pub fn with_env(mut self, key: &str, value: &str) -> Self {
        set(&mut self.env, key, value.to_owned());
        self
    }

    pub fn env_get(&self, key: &str) -> Option<&str> {
        self.env
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
    }

    /// Codex/OpenCode read the role instructions from a file named at launch:
    /// write `<instructions_dir>/model-instructions.md` and fold it (and, for
    /// Codex, the model) into the engine configuration. No-op for Claude, whose
    /// system prompt travels in `session/new`. Returns the file written.
    pub fn apply_session(&mut self, cfg: &SessionConfig) -> Result<Option<PathBuf>> {
        if self.engine == EngineKind::ClaudeAgentAcp {
            return Ok(None);
        }
        std::fs::create_dir_all(&cfg.instructions_dir)?;
        let file = cfg.instructions_dir.join("model-instructions.md");
        let file = std::path::absolute(&file).unwrap_or(file);
        std::fs::write(&file, &cfg.system_prompt)?;
        match self.engine {
            EngineKind::CodexAcp => {
                let model = cfg.model.as_deref().filter(|m| valid_model(m));
                set(&mut self.env, CODEX_CONFIG, codex_config(Some(&file), model));
            }
            EngineKind::OpenCode => {
                let names: Vec<&str> = cfg.mcp_servers.iter().map(|s| s.name.as_str()).collect();
                let path = file
                    .to_str()
                    .filter(|p| !p.contains(['{', '}', '\n', '\r']))
                    .ok_or_else(|| AcpError::Invalid("instructions path".into()))?;
                set(
                    &mut self.env,
                    "OPENCODE_CONFIG_CONTENT",
                    opencode_config(&names, Some(path)),
                );
            }
            EngineKind::ClaudeAgentAcp => unreachable!(),
        }
        Ok(Some(file))
    }
}

fn set(env: &mut Vec<(String, String)>, key: &str, value: String) {
    env.retain(|(k, _)| k != key);
    env.push((key.to_owned(), value));
}

pub fn valid_model(m: &str) -> bool {
    !m.is_empty() && m.len() <= 512 && !m.chars().any(|c| c.is_whitespace() || c.is_control())
}

pub fn codex_config(instructions: Option<&Path>, model: Option<&str>) -> String {
    let features: serde_json::Map<String, serde_json::Value> = CODEX_DISABLED_FEATURES
        .iter()
        .map(|n| ((*n).to_owned(), json!(false)))
        .collect();
    let mut c = json!({ "features": features });
    if let Some(p) = instructions {
        c["model_instructions_file"] = json!(p);
    }
    if let Some(m) = model {
        c["model"] = json!(m);
    }
    c.to_string()
}

pub fn opencode_config(servers: &[&str], prompt_file: Option<&str>) -> String {
    let mut permission = serde_json::Map::new();
    permission.insert("*".into(), "deny".into());
    for ask in ["glob", "grep", "webfetch", "websearch", "external_directory"] {
        permission.insert(ask.into(), "ask".into());
    }
    permission.insert("execute".into(), "allow".into());
    for d in OPENCODE_DENIED_TOOLS {
        permission.insert((*d).into(), "deny".into());
    }
    permission.insert("cortex_*".into(), "allow".into());
    for s in servers {
        let name: String = s
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        if !name.is_empty() && name != OPENCODE_AGENT {
            permission.insert(format!("{name}_*"), "allow".into());
        }
    }
    let mut agent = json!({"mode":"primary"});
    if let Some(p) = prompt_file {
        agent["prompt"] = json!(format!("{{file:{p}}}"));
    }
    json!({
        "autoupdate": false,
        "share": "disabled",
        "default_agent": OPENCODE_AGENT,
        "plugin": ["-opencode.agent", "-opencode.plan"],
        "agent": {OPENCODE_AGENT: agent, "build":{"disable":true}, "plan":{"disable":true}, "title":{"disable":true}},
        "permission": permission,
    })
    .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base() -> Vec<(String, String)> {
        [("PATH", "/bin"), ("LC_ALL", "C"), ("SECRET_TOKEN", "x"), ("HOME", "/h"), ("ANTHROPIC_API_KEY", "k")]
            .iter()
            .map(|(a, b)| (a.to_string(), b.to_string()))
            .collect()
    }

    #[test]
    fn env_allowlist_and_credentials() {
        let s = LaunchSpec::with_base_env(
            EngineKind::ClaudeAgentAcp,
            vec!["claude-agent-acp".into()],
            "/w",
            Some("/cred".into()),
            base(),
        );
        assert_eq!(s.env_get("PATH"), Some("/bin"));
        assert_eq!(s.env_get("LC_ALL"), Some("C"));
        assert_eq!(s.env_get("HOME"), Some("/h"));
        assert_eq!(s.env_get("CLAUDE_CONFIG_DIR"), Some("/cred"));
        assert_eq!(s.env_get("SECRET_TOKEN"), None);
        assert_eq!(s.env_get("ANTHROPIC_API_KEY"), None);
    }

    #[test]
    fn opencode_xdg_is_parent_and_config_present() {
        let s = LaunchSpec::with_base_env(
            EngineKind::OpenCode,
            vec!["opencode".into(), "acp".into()],
            "/w",
            Some("/data/opencode".into()),
            base(),
        );
        assert_eq!(s.env_get("XDG_DATA_HOME"), Some("/data"));
        let cfg: serde_json::Value =
            serde_json::from_str(s.env_get("OPENCODE_CONFIG_CONTENT").unwrap()).unwrap();
        assert_eq!(cfg["permission"]["*"], "deny");
        assert_eq!(cfg["default_agent"], "cortex");
    }

    #[test]
    fn codex_session_writes_instructions_and_config() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = LaunchSpec::with_base_env(
            EngineKind::CodexAcp,
            vec!["codex-acp".into()],
            "/w",
            Some("/codex".into()),
            base(),
        );
        assert_eq!(s.env_get("CODEX_HOME"), Some("/codex"));
        let mut cfg = SessionConfig::new("/w", "BE A COORDINATOR", dir.path());
        cfg.model = Some("gpt-5".into());
        let file = s.apply_session(&cfg).unwrap().unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "BE A COORDINATOR");
        let c: serde_json::Value = serde_json::from_str(s.env_get(CODEX_CONFIG).unwrap()).unwrap();
        assert_eq!(c["model"], "gpt-5");
        assert_eq!(c["model_instructions_file"], file.to_str().unwrap());
        assert_eq!(c["features"]["shell_tool"], false);
    }
}

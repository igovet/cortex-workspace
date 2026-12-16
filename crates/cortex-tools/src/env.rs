//! Environment contract between the orchestrator (which launches the engine with an MCP server entry)
//! and the `mcp` process (which authenticates and serves). Single source of truth for the names.
use cortex_domain::{ChannelId, DomainError, ProjectId, TaskId, TaskRef};
use std::path::PathBuf;

pub const ENV_HOME: &str = "CORTEX_HOME";
pub const ENV_PROJECT_ID: &str = "CORTEX_PROJECT_ID";
pub const ENV_TASK_ID: &str = "CORTEX_TASK_ID";
pub const ENV_CHANNEL_ID: &str = "CORTEX_CHANNEL_ID";
pub const ENV_CHANNEL_SECRET: &str = "CORTEX_CHANNEL_SECRET";
/// Optional override of the resources directory.
pub const ENV_RESOURCES: &str = "CORTEX_RESOURCES";

/// Environment pairs for the engine's `mcpServers[].env` entry of one channel.
pub fn mcp_env(home: &std::path::Path, task: &TaskRef, channel: &ChannelId, secret: &str) -> Vec<(String, String)> {
    vec![
        (ENV_HOME.into(), home.to_string_lossy().into_owned()),
        (ENV_PROJECT_ID.into(), task.project.to_string()),
        (ENV_TASK_ID.into(), task.task.to_string()),
        (ENV_CHANNEL_ID.into(), channel.to_string()),
        (ENV_CHANNEL_SECRET.into(), secret.to_string()),
    ]
}

/// Parsed channel environment.
#[derive(Debug, Clone, PartialEq)]
pub struct McpEnv {
    pub home: PathBuf,
    pub task: TaskRef,
    pub channel: ChannelId,
    pub secret: String,
}

#[derive(Debug, PartialEq, Eq)]
pub enum EnvError {
    Missing(&'static str),
    Invalid(String),
}

impl std::fmt::Display for EnvError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            EnvError::Missing(k) => write!(f, "missing environment variable {k}"),
            EnvError::Invalid(m) => write!(f, "invalid channel environment: {m}"),
        }
    }
}

impl McpEnv {
    /// Parse from a lookup function (tests inject a map; production passes `std::env::var`).
    pub fn parse(get: impl Fn(&str) -> Option<String>) -> Result<Self, EnvError> {
        let need = |k: &'static str| get(k).filter(|v| !v.is_empty()).ok_or(EnvError::Missing(k));
        let bad = |e: DomainError| EnvError::Invalid(e.to_string());
        Ok(Self {
            home: PathBuf::from(need(ENV_HOME)?),
            task: TaskRef::new(ProjectId::parse(need(ENV_PROJECT_ID)?).map_err(bad)?, TaskId::parse(need(ENV_TASK_ID)?).map_err(bad)?),
            channel: ChannelId::parse(need(ENV_CHANNEL_ID)?).map_err(bad)?,
            secret: need(ENV_CHANNEL_SECRET)?,
        })
    }
    pub fn from_process_env() -> Result<Self, EnvError> {
        Self::parse(|k| std::env::var(k).ok())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn sample() -> (PathBuf, TaskRef, ChannelId) {
        (
            PathBuf::from("/h"),
            TaskRef::new(ProjectId::parse("p_1").unwrap(), TaskId::parse("t_1").unwrap()),
            ChannelId::parse("ch_abc").unwrap(),
        )
    }

    #[test]
    fn mcp_env_roundtrips_through_parse() {
        let (h, t, c) = sample();
        let pairs = mcp_env(&h, &t, &c, "s3cret");
        let names: Vec<&str> = pairs.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(names, [ENV_HOME, ENV_PROJECT_ID, ENV_TASK_ID, ENV_CHANNEL_ID, ENV_CHANNEL_SECRET]);
        let map: HashMap<_, _> = pairs.into_iter().collect();
        let parsed = McpEnv::parse(|k| map.get(k).cloned()).unwrap();
        assert_eq!(parsed, McpEnv { home: h, task: t, channel: c, secret: "s3cret".into() });
    }

    #[test]
    fn names_are_the_documented_ones() {
        assert_eq!(
            [ENV_HOME, ENV_PROJECT_ID, ENV_TASK_ID, ENV_CHANNEL_ID, ENV_CHANNEL_SECRET, ENV_RESOURCES],
            ["CORTEX_HOME", "CORTEX_PROJECT_ID", "CORTEX_TASK_ID", "CORTEX_CHANNEL_ID", "CORTEX_CHANNEL_SECRET", "CORTEX_RESOURCES"]
        );
    }

    #[test]
    fn missing_and_invalid_values_are_reported() {
        let (h, t, c) = sample();
        let mut map: HashMap<_, _> = mcp_env(&h, &t, &c, "x").into_iter().collect();
        map.remove(ENV_CHANNEL_SECRET);
        assert_eq!(McpEnv::parse(|k| map.get(k).cloned()), Err(EnvError::Missing(ENV_CHANNEL_SECRET)));
        map.insert(ENV_CHANNEL_SECRET.into(), "x".into());
        map.insert(ENV_TASK_ID.into(), "../evil".into());
        assert!(matches!(McpEnv::parse(|k| map.get(k).cloned()), Err(EnvError::Invalid(_))));
    }
}

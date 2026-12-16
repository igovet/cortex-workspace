use serde::{Deserialize, Serialize};
use std::fmt;

use super::error::DomainError;

fn simple_v7() -> String {
    uuid::Uuid::now_v7().simple().to_string()
}
fn hex12() -> String {
    uuid::Uuid::new_v4().simple().to_string()[..12].to_string()
}

/// Ids end up in file names: restrict to `[A-Za-z0-9_-]{1,160}`.
fn check(kind: &str, s: &str) -> Result<(), DomainError> {
    if s.is_empty() || s.len() > 160 || !s.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-') {
        return Err(DomainError::Invalid(format!("invalid {kind} id `{s}`")));
    }
    Ok(())
}

macro_rules! id_type {
    ($name:ident, $prefix:literal, $gen:expr) => {
        #[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
        #[serde(try_from = "String", into = "String")]
        pub struct $name(String);
        impl $name {
            pub const PREFIX: &'static str = $prefix;
            pub fn generate() -> Self {
                Self(format!("{}{}", $prefix, $gen()))
            }
            pub fn parse(s: impl Into<String>) -> Result<Self, DomainError> {
                let s = s.into();
                check(stringify!($name), &s)?;
                Ok(Self(s))
            }
            pub fn as_str(&self) -> &str {
                &self.0
            }
        }
        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.0)
            }
        }
        impl AsRef<str> for $name {
            fn as_ref(&self) -> &str {
                &self.0
            }
        }
        impl TryFrom<String> for $name {
            type Error = DomainError;
            fn try_from(s: String) -> Result<Self, DomainError> {
                Self::parse(s)
            }
        }
        impl From<$name> for String {
            fn from(v: $name) -> String {
                v.0
            }
        }
    };
}

id_type!(ProjectId, "p_", simple_v7);
id_type!(TaskId, "t_", simple_v7);
id_type!(NodeId, "n_", simple_v7);
id_type!(ReportId, "r_", hex12);
id_type!(QuestionId, "q_", hex12);
id_type!(ChannelId, "ch_", hex12);

impl NodeId {
    /// Node id derived from the plan node id: `n_<plan id>`.
    pub fn from_plan(plan_id: &str) -> Result<Self, DomainError> {
        Self::parse(format!("n_{plan_id}"))
    }
    pub fn plan_id(&self) -> &str {
        self.as_str().strip_prefix("n_").unwrap_or(self.as_str())
    }
}

/// Identifies a task inside a project.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct TaskRef {
    pub project: ProjectId,
    pub task: TaskId,
}
impl TaskRef {
    pub fn new(project: ProjectId, task: TaskId) -> Self {
        Self { project, task }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn id_shapes() {
        assert!(ProjectId::generate().as_str().starts_with("p_"));
        assert!(TaskId::generate().as_str().starts_with("t_"));
        let r = ReportId::generate();
        assert_eq!(r.as_str().len(), 14);
        assert!(r.as_str()[2..].chars().all(|c| c.is_ascii_hexdigit()));
        let c = ChannelId::generate();
        assert!(c.as_str().starts_with("ch_") && c.as_str().len() == 15);
        assert_ne!(TaskId::generate(), TaskId::generate());
    }
    #[test]
    fn node_id_from_plan() {
        let n = NodeId::from_plan("explore1").unwrap();
        assert_eq!(n.as_str(), "n_explore1");
        assert_eq!(n.plan_id(), "explore1");
    }
    #[test]
    fn ids_reject_unsafe_values() {
        for bad in ["", "../x", "a/b", "a b", "a.b", &"x".repeat(161)] {
            assert!(TaskId::parse(bad).is_err(), "{bad}");
            assert!(serde_json::from_str::<TaskId>(&serde_json::to_string(bad).unwrap()).is_err());
        }
        assert!(TaskId::parse("t_ok-1").is_ok());
    }
    #[test]
    fn ids_serialize_transparent() {
        let j = serde_json::to_string(&TaskId::parse("t_x").unwrap()).unwrap();
        assert_eq!(j, "\"t_x\"");
    }
}

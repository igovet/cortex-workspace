//! Durable validated workspace choices; temporary sidebar holds are not stored.
use super::storage::Storage;
use serde_json::{json, Value};
use std::io;
pub const SIDEBAR_MIN: u64 = 220;
pub const SIDEBAR_MAX: u64 = 360;
pub const SIDEBAR_DEFAULT: u64 = 272;
pub struct Preferences<S: Storage> {
    pub storage: S,
}
impl<S: Storage> Preferences<S> {
    pub fn new(storage: S) -> Self {
        Self { storage }
    }
    pub fn get(&self, key: &str) -> Value {
        let default = default_value(key);
        self.storage
            .get(key)
            .ok()
            .flatten()
            .and_then(|s| serde_json::from_str::<Value>(&s).ok())
            .filter(|v| valid(key, v))
            .unwrap_or(default)
    }
    pub fn set(&mut self, key: &str, value: &Value) -> io::Result<()> {
        if !valid(key, value) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid preference",
            ));
        }
        self.storage.set(key, &value.to_string())
    }
}
fn default_value(k: &str) -> Value {
    match k {
        "cw.ws.sidebarWidth" => json!(272),
        "cw.ws.rightWidth" => json!(340),
        "cw.ws.sidebarView" => json!("projects"),
        "cw.ws.sort" => json!("default"),
        "cw.ws.machine" => json!(""),
        "cw.ws.notifications" | "cw.ws.streamingText" => json!(true),
        "cw.ws.voice" => json!({"provider":"none","language":"same","microphone":"default"}),
        "cw.ws.expanded" | "cw.ws.advanced" => json!({}),
        "cw.ws.pins" => json!([]),
        "cw.plan.view" => json!("list"),
        "cw.graph.links" => json!("direct"),
        "cw.ws.sideChat" => json!({"x":-1,"y":-1,"w":380,"h":480,"collapsed":false,"open":false}),
        "cw.ws.inspectorHidden" | "cw.graph.minimap" => Value::Null,
        _ => json!(false),
    }
}
fn valid(k: &str, v: &Value) -> bool {
    match k {
        "cw.ws.sidebarWidth" => v.as_f64().is_some_and(|n| (220.0..=360.0).contains(&n)),
        "cw.ws.rightWidth" => v.as_f64().is_some_and(|n| (260.0..=720.0).contains(&n)),
        "cw.ws.sidebarView" => matches!(v.as_str(), Some("projects" | "active")),
        "cw.ws.sort" => matches!(v.as_str(), Some("default" | "name" | "activity")),
        "cw.ws.machine" => v.is_string(),
        "cw.ws.pins" => v.as_array().is_some_and(|a| a.iter().all(Value::is_string)),
        "cw.ws.expanded" | "cw.ws.advanced" | "cw.ws.voice" => v.is_object(),
        "cw.plan.view" => matches!(v.as_str(), Some("list" | "graph")),
        "cw.graph.links" => matches!(v.as_str(), Some("direct" | "chain")),
        "cw.ws.inspectorHidden" | "cw.graph.minimap" => v.is_boolean() || v.is_null(),
        "cw.ws.sideChat" => v.as_object().is_some_and(|o| {
            ["x", "y", "w", "h"].iter().all(|k| {
                o.get(*k)
                    .and_then(Value::as_f64)
                    .is_some_and(f64::is_finite)
            }) && ["collapsed", "open"]
                .iter()
                .all(|k| o.get(*k).is_some_and(Value::is_boolean))
        }),
        "cw.ws.sidebarHidden"
        | "cw.ws.terminalOpen"
        | "cw.ws.notifications"
        | "cw.ws.autosave"
        | "cw.ws.allTools"
        | "cw.ws.streamingText"
        | "cw.sprint.convHidden" => v.is_boolean(),
        _ => false,
    }
}
/// Transient holds never alter the durable sidebar preference.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SidebarYield {
    Full,
    Room,
}
#[derive(Default)]
pub struct SidebarHolds(std::collections::BTreeMap<u64, SidebarYield>);
impl SidebarHolds {
    pub fn set(&mut self, owner: u64, reason: Option<SidebarYield>) {
        if let Some(reason) = reason {
            self.0.insert(owner, reason);
        } else {
            self.0.remove(&owner);
        }
    }
    pub fn held(&self) -> Option<SidebarYield> {
        if self.0.values().any(|r| *r == SidebarYield::Full) {
            Some(SidebarYield::Full)
        } else if self.0.is_empty() {
            None
        } else {
            Some(SidebarYield::Room)
        }
    }
    pub fn shown(&self, hidden: bool) -> bool {
        !hidden && self.held().is_none()
    }
    /// Room holders to notify, or a new durable hidden preference.
    pub fn toggle(&self, hidden: bool) -> SidebarToggle {
        match self.held() {
            Some(SidebarYield::Full) => SidebarToggle::Unchanged,
            Some(SidebarYield::Room) if !hidden => {
                SidebarToggle::MakeRoom(self.0.keys().copied().collect())
            }
            _ => SidebarToggle::SetHidden(!hidden),
        }
    }
}
#[derive(Debug, PartialEq, Eq)]
pub enum SidebarToggle {
    Unchanged,
    MakeRoom(Vec<u64>),
    SetHidden(bool),
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::persist::storage::MemoryStorage;
    #[test]
    fn temporary_holds_do_not_change_owner_preference() {
        let mut holds = SidebarHolds::default();
        assert!(holds.shown(false));
        holds.set(1, Some(SidebarYield::Room));
        assert_eq!(holds.toggle(false), SidebarToggle::MakeRoom(vec![1]));
        holds.set(2, Some(SidebarYield::Full));
        assert_eq!(holds.toggle(false), SidebarToggle::Unchanged);
        holds.set(2, None);
        holds.set(1, None);
        assert!(holds.shown(false));
        assert_eq!(holds.toggle(false), SidebarToggle::SetHidden(true));
    }
    #[test]
    fn validated_defaults() {
        let mut p = Preferences::new(MemoryStorage::default());
        assert_eq!(p.get("cw.ws.sidebarWidth"), json!(272));
        assert!(p.set("cw.ws.sidebarWidth", &json!(500)).is_err());
        p.set("cw.ws.sidebarWidth", &json!(300)).unwrap();
        assert_eq!(p.get("cw.ws.sidebarWidth"), json!(300));
    }
}

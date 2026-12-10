//! Draft and save-flight state shared by settings pages editing the same file.
use serde_json::Value;
use std::collections::{BTreeSet, HashMap};
pub fn diff_count(a: &Value, b: &Value) -> usize {
    if a == b {
        return 0;
    }
    match (a, b) {
        (Value::Array(a), Value::Array(b))
            if a.iter()
                .chain(b)
                .all(|v| !v.is_object() && !v.is_array() && !v.is_null()) =>
        {
            std::cmp::max(
                1,
                a.iter().filter(|x| !b.contains(x)).count()
                    + b.iter().filter(|x| !a.contains(x)).count(),
            )
        }
        (Value::Array(a), Value::Array(b)) => {
            a.len().abs_diff(b.len())
                + a.iter()
                    .zip(b)
                    .map(|(x, y)| diff_count(x, y))
                    .sum::<usize>()
        }
        (Value::Object(a), Value::Object(b)) => {
            let keys: BTreeSet<_> = a.keys().chain(b.keys()).collect();
            keys.into_iter()
                .map(|k| match (a.get(k), b.get(k)) {
                    (Some(x), Some(y)) => diff_count(x, y),
                    _ => 1,
                })
                .sum()
        }
        _ => 1,
    }
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SaveState {
    Conflict,
    Review,
    Unknown,
}
#[derive(Clone, Debug)]
pub struct SettingsDraft {
    pub value: Value,
    pub origin: Value,
    pub base: Option<u64>,
    pub state: Option<SaveState>,
    pub failure: Option<String>,
}
#[derive(Default)]
pub struct SettingsState {
    pub drafts: HashMap<String, SettingsDraft>,
    in_flight: HashMap<String, Value>,
    pub pending: Option<String>,
}
impl SettingsState {
    pub fn set(&mut self, key: &str, saved: &Value, next: Value, revision: Option<u64>) {
        if next == *saved {
            self.drafts.remove(key);
            return;
        }
        let entry = self
            .drafts
            .entry(key.into())
            .or_insert_with(|| SettingsDraft {
                value: next.clone(),
                origin: saved.clone(),
                base: revision,
                state: None,
                failure: None,
            });
        entry.value = next;
        entry.failure = None;
    }
    pub fn begin_save(&mut self, key: &str) -> Option<(Value, Option<u64>)> {
        if self.in_flight.contains_key(key) {
            return None;
        }
        let draft = self.drafts.get(key)?;
        let value = draft.value.clone();
        let base = draft.base;
        self.in_flight.insert(key.into(), value.clone());
        Some((value, base))
    }
    pub fn settle(&mut self, key: &str, ok: bool, outcome: &str, message: Option<String>) -> bool {
        let Some(submitted) = self.in_flight.remove(key) else {
            return false;
        };
        let Some(draft) = self.drafts.get_mut(key) else {
            return ok;
        };
        if !ok {
            draft.failure=Some(message.filter(|x|!x.is_empty()).unwrap_or_else(||"The machine refused this change. Nothing was saved; correct the value and try again.".into()));
            draft.state = match outcome {
                "revision_conflict" | "stale_version" => Some(SaveState::Conflict),
                "unknown" | "unknown_outcome" => Some(SaveState::Unknown),
                _ => None,
            };
            return false;
        }
        if draft.value != submitted {
            return false;
        }
        self.drafts.remove(key);
        true
    }
    /// The caller determines whether the destination remains on the same settings file.
    pub fn request_leave(&mut self, key: &str, destination: String, stays: bool) -> bool {
        if self.drafts.contains_key(key) && !stays {
            self.pending = Some(destination);
            true
        } else {
            false
        }
    }
    pub fn review(&mut self, key: &str) {
        if let Some(d) = self.drafts.get_mut(key) {
            d.state = Some(SaveState::Review);
        }
    }
    pub fn reapply(&mut self, key: &str, revision: Option<u64>) {
        if let Some(d) = self.drafts.get_mut(key) {
            d.base = revision;
            d.state = None;
        }
    }
    pub fn reread(&mut self, key: &str, saved: &Value) {
        if self.drafts.get(key).is_some_and(|d| d.value == *saved) {
            self.drafts.remove(key);
        } else if let Some(d) = self.drafts.get_mut(key) {
            d.state = None;
        }
    }
    pub fn discard(&mut self, key: &str) {
        self.drafts.remove(key);
    }
    pub fn clear_machine(&mut self, machine: &str) {
        let prefix = format!("{machine}:");
        self.drafts.retain(|k, _| !k.starts_with(&prefix));
    }
    pub fn drafts_on(&self, machine: &str) -> usize {
        let prefix = format!("{machine}:");
        self.drafts
            .keys()
            .filter(|k| k.starts_with(&prefix))
            .count()
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn changes_and_flights() {
        assert_eq!(diff_count(&json!([1, 2]), &json!([2])), 1);
        let mut s = SettingsState::default();
        s.set("m:file", &json!({"a":1}), json!({"a":2}), Some(7));
        assert_eq!(s.begin_save("m:file").unwrap().1, Some(7));
        assert!(s.begin_save("m:file").is_none());
        s.set("m:file", &json!({"a":1}), json!({"a":3}), Some(8));
        assert!(!s.settle("m:file", true, "ok", None));
        assert_eq!(s.drafts["m:file"].base, Some(7));
        s.begin_save("m:file");
        assert!(!s.settle("m:file", false, "unknown", None));
        assert_eq!(s.drafts["m:file"].state, Some(SaveState::Unknown));
    }
}

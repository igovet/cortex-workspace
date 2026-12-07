//! Classification identity and cache. A classification is reused for unchanged
//! input: the key covers the normalised description, the attachment names and
//! sizes, the classifier route and the prompt version, never any history.
use super::auto_policy::{Classification, PROMPT_VERSION};
use sha2::{Digest, Sha256};
use std::{collections::VecDeque, sync::Mutex};

const ENTRIES: usize = 256;
static CACHE: Mutex<VecDeque<(String, Classification)>> = Mutex::new(VecDeque::new());

/// `engine/model@effort`, the identity of a classifier route.
pub fn route_label(engine: &str, model: &str, effort: Option<&str>) -> String {
    format!("{engine}/{model}@{}", effort.unwrap_or("-"))
}

pub fn key(description: &str, attachments: &[(String, u64)], route: &str) -> String {
    let text = description.split_whitespace().collect::<Vec<_>>().join(" ");
    let files: Vec<String> = attachments
        .iter()
        .map(|(n, s)| format!("{n}:{s}"))
        .collect();
    let body = format!("v{PROMPT_VERSION}\n{route}\n{}\n{text}", files.join("\n"));
    format!("{:x}", Sha256::digest(body.as_bytes()))
}

/// A cached classification, marked as reused.
pub fn get(key: &str) -> Option<Classification> {
    let cache = CACHE.lock().ok()?;
    cache
        .iter()
        .find(|(k, _)| k == key)
        .map(|(_, c)| c.cached())
}

pub fn put(key: String, classification: Classification) {
    let Ok(mut cache) = CACHE.lock() else { return };
    cache.retain(|(k, _)| *k != key);
    if cache.len() >= ENTRIES {
        cache.pop_front();
    }
    cache.push_back((key, classification));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::native_routes::auto_policy::Origin;

    #[test]
    fn the_key_ignores_whitespace_but_not_content_route_or_files() {
        let files = [("a.png".to_owned(), 10)];
        let base = key("Fix  the\nbug", &files, "codex-acp/luna@low");
        assert_eq!(base, key(" Fix the bug ", &files, "codex-acp/luna@low"));
        assert_ne!(base, key("Fix the other bug", &files, "codex-acp/luna@low"));
        assert_ne!(base, key("Fix the bug", &files, "codex-acp/luna@high"));
        assert_ne!(base, key("Fix the bug", &[], "codex-acp/luna@low"));
        assert_ne!(
            base,
            key("Fix the bug", &[("a.png".into(), 11)], "codex-acp/luna@low")
        );
    }

    #[test]
    fn a_remembered_classification_is_reused_as_cached() {
        let k = key("cache test unique text", &[], "r");
        assert!(get(&k).is_none());
        put(k.clone(), Classification::declared("normal"));
        let hit = get(&k).unwrap();
        assert_eq!(hit.origin, Origin::Cache);
        // An edited description is a different key: the entry is not reused.
        assert!(get(&key("cache test unique text edited", &[], "r")).is_none());
    }
}

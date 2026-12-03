//! Required inputs to a retained visual review.
use crate::{CoreError, CoreResult};
use serde_json::Value;
use std::collections::BTreeSet;

pub const MAX_ITEMS: usize = 8;
const INVALID: CoreError = CoreError::Refused("invalid_visual_evidence");

pub(crate) fn validate(node: &Value) -> CoreResult<()> {
    if node.get("visual_evidence").is_some() && node["read_only"] != true {
        return Err(INVALID);
    }
    paths(node).map(|_| ())
}

pub fn path_is_png(path: &str) -> bool {
    path.rsplit_once('.')
        .is_some_and(|(_, ext)| ext.eq_ignore_ascii_case("png"))
        && path.chars().count() <= 512
        && !path.contains(['\\', ':', '*', '?', '[', ']'])
        && !path.chars().any(char::is_control)
        && !path
            .split('/')
            .any(|p| matches!(p, "" | "." | ".." | ".git" | ".cortex" | ".cortex-dev"))
}

pub fn paths(node: &Value) -> CoreResult<Vec<String>> {
    let Some(entries) = node.get("visual_evidence") else {
        return Ok(Vec::new());
    };
    let entries = entries
        .as_array()
        .filter(|v| !v.is_empty() && v.len() <= MAX_ITEMS)
        .ok_or(INVALID)?;
    let mut seen = BTreeSet::new();
    entries
        .iter()
        .map(|value| {
            let path = value.as_str().filter(|s| path_is_png(s)).ok_or(INVALID)?;
            if !seen.insert(path) {
                return Err(INVALID);
            }
            Ok(path.to_owned())
        })
        .collect()
}

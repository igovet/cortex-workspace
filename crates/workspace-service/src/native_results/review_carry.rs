//! A review finding that a refused submission named must survive the correction
//! retry. A reviewer that receives `review_findings_scope` may resubmit with the
//! finding removed and keep the defect only in its summary; the defect then has no
//! repair route. The runtime keeps a bounded copy of the refused repair findings
//! with the refusal record and, when an accepted resubmission of the same attempt no
//! longer covers one of their files, carries that finding forward as a
//! cross-cutting finding so the lifecycle layer retains it complete and routes it
//! or asks the coordinator to replan. The reviewer's own findings are never changed.
use cortex_core::{channels::Identity, CoreResult, Store};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::sync::Mutex;

const FILES_PER_FINDING: usize = 16;
const KEPT_FINDINGS: usize = 16;

/// Bounded repair findings of the latest refused submission, by channel. Taken once
/// by [`take`] when the refusal is recorded in the same serial publication step.
static REFUSED: Mutex<BTreeMap<String, Vec<Value>>> = Mutex::new(BTreeMap::new());

fn files(finding: &Value) -> Vec<&str> {
    finding["files"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect()
}

/// The part of a repair finding the carry keeps: node, files and fix. Evidence
/// findings and findings without files have no repair scope and are not kept.
fn compact(finding: &Value) -> Option<Value> {
    let node = finding["node"].as_str().filter(|n| !n.trim().is_empty())?;
    if finding["type"].as_str() == Some("evidence") {
        return None;
    }
    let paths: Vec<String> = files(finding)
        .into_iter()
        .take(FILES_PER_FINDING)
        .map(|path| path.chars().take(300).collect())
        .collect();
    if paths.is_empty() {
        return None;
    }
    let fix: String = finding["fix"]
        .as_str()
        .unwrap_or_default()
        .chars()
        .take(1200)
        .collect();
    Some(json!({"node":node,"files":paths,"cross_cutting":true,"fix":fix}))
}

/// Remember the repair findings of a submission refused with `review_findings_scope`.
pub(super) fn stash(channel: &str, findings: &[Value]) {
    let kept: Vec<Value> = findings
        .iter()
        .filter_map(compact)
        .take(KEPT_FINDINGS)
        .collect();
    if let Ok(mut refused) = REFUSED.lock() {
        refused.insert(channel.to_owned(), kept);
    }
}

/// The stashed findings for a refusal record; empty when none were stashed.
pub(super) fn take(channel: &str) -> Vec<Value> {
    REFUSED
        .lock()
        .ok()
        .and_then(|mut refused| refused.remove(channel))
        .unwrap_or_default()
}

/// Findings of earlier scope-refused submissions of this attempt that `submitted`
/// no longer covers by any file. Duplicates collapse to one.
pub(super) fn dropped(prior: &[Value], submitted: &[Value]) -> Vec<Value> {
    let mut seen = Vec::<(String, Vec<String>)>::new();
    let mut out = Vec::new();
    for finding in prior {
        let paths = files(finding);
        if paths.is_empty() || finding["node"].as_str().is_none() {
            continue;
        }
        let covered = submitted
            .iter()
            .any(|new| files(new).iter().any(|path| paths.contains(path)));
        if covered {
            continue;
        }
        let key = (
            finding["node"].as_str().unwrap_or_default().to_owned(),
            paths.iter().map(|p| (*p).to_owned()).collect::<Vec<_>>(),
        );
        if seen.contains(&key) {
            continue;
        }
        seen.push(key);
        out.push(finding.clone());
    }
    out
}

/// The findings to carry into an accepted review submission of this attempt:
/// the repair findings an earlier `review_findings_scope` refusal retained that the
/// submission no longer covers. Only a verdict that asks for repair carries them.
pub(super) fn carried(store: &Store, i: &Identity, args: &Value) -> CoreResult<Vec<Value>> {
    let requests_repair = args["verdict"].as_str().is_some_and(|verdict| {
        ["REQUEST_CHANGES", "BLOCK", "INCOMPLETE"]
            .iter()
            .any(|allowed| verdict.eq_ignore_ascii_case(allowed))
    });
    if i.stage.as_deref() != Some("review") || !requests_repair {
        return Ok(Vec::new());
    }
    let raw: Vec<String> = store.read(|db| {
        Ok(db
            .prepare(
                "SELECT json_extract(payload_json,'$.refused_findings') FROM runtime_events
                 WHERE task_id=? AND type='WORKER_RESULT_REFUSED'
                 AND json_extract(payload_json,'$.attempt')=?
                 AND json_extract(payload_json,'$.code')='review_findings_scope'
                 AND json_extract(payload_json,'$.refused_findings') IS NOT NULL
                 ORDER BY id",
            )?
            .query_map((&i.task, &i.attempt), |row| row.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?)
    })?;
    let prior: Vec<Value> = raw
        .iter()
        .filter_map(|text| serde_json::from_str::<Vec<Value>>(text).ok())
        .flatten()
        .collect();
    let submitted = args["findings"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    Ok(dropped(&prior, submitted))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn finding(node: &str, path: &str) -> Value {
        json!({"node":node,"files":[path],"cross_cutting":false,"fix":"repair it"})
    }

    #[test]
    fn a_retry_that_omits_a_refused_finding_carries_it_as_cross_cutting() {
        let refused = [finding("old", "src/a.rs"), finding("new", "src/b.rs")];
        stash("ch_carry", &refused);
        let prior = take("ch_carry");
        assert_eq!(prior.len(), 2);
        assert!(prior.iter().all(|f| f["cross_cutting"] == true));
        assert!(take("ch_carry").is_empty(), "the stash is taken once");

        // The retry keeps only the finding that matches a current scope.
        let retry = [finding("new", "src/b.rs")];
        let carried = dropped(&prior, &retry);
        assert_eq!(carried.len(), 1);
        assert_eq!(carried[0]["node"], "old");
        assert_eq!(carried[0]["files"], json!(["src/a.rs"]));
        assert_eq!(carried[0]["cross_cutting"], true);
    }

    #[test]
    fn a_retry_that_keeps_or_widens_the_finding_carries_nothing() {
        let prior = vec![compact(&finding("old", "src/a.rs")).unwrap()];
        let kept =
            [json!({"node":"old","files":["src/a.rs","src/c.rs"],"cross_cutting":true,"fix":"x"})];
        assert!(dropped(&prior, &kept).is_empty());
        // A different node that names the same file still covers it.
        assert!(dropped(&prior, &[finding("other", "src/a.rs")]).is_empty());
    }

    #[test]
    fn evidence_findings_and_findings_without_files_are_not_kept() {
        assert!(compact(&json!({"node":"n","type":"evidence","files":[],"fix":"x"})).is_none());
        assert!(compact(&json!({"node":"n","files":[],"fix":"x"})).is_none());
        assert!(compact(&json!({"files":["a"],"fix":"x"})).is_none());
    }

    #[test]
    fn duplicates_collapse_and_the_kept_set_is_bounded() {
        let prior = vec![
            compact(&finding("old", "src/a.rs")).unwrap(),
            compact(&finding("old", "src/a.rs")).unwrap(),
        ];
        assert_eq!(dropped(&prior, &[]).len(), 1);
        let many: Vec<Value> = (0..40).map(|n| finding("n", &format!("f{n}.rs"))).collect();
        stash("ch_bounded", &many);
        assert_eq!(take("ch_bounded").len(), KEPT_FINDINGS);
    }
}

//! Bounded digest of one required report, built by the runtime from retained
//! records: the stored edition, the producing node's recorded result and the
//! report's own headings. No model writes it. Delivered to a worker at dispatch in
//! place of the full report text; the runtime records the delivery as a receipt
//! (`required_reports::DIGEST_EVENT`) that satisfies the whole-report reading
//! requirement except for the sections the digest marks essential.
use crate::CoreResult;
use rusqlite::{Connection, OptionalExtension};
use serde_json::{json, Value};

/// Hard cap of one digest, in characters of its JSON.
pub const DIGEST_CHARS: usize = 1_500;
const MARKER_RESERVE: usize = 300;
const SECTIONS_LISTED: usize = 8;
/// An open-items section longer than this is listed with its range but not marked
/// essential: the worker reads the part it needs.
const ESSENTIAL_SECTION_CHARS: u64 = 6_000;
const ESSENTIAL_SECTIONS: usize = 2;
const OPEN_KEYWORDS: [&str; 5] = [
    "risk",
    "remaining",
    "blocker",
    "open question",
    "limitation",
];

fn cut(text: &str, cap: usize) -> String {
    if text.chars().count() <= cap {
        return text.to_owned();
    }
    let mut kept: String = text.chars().take(cap.saturating_sub(1)).collect();
    kept.push('…');
    kept
}

fn joined(value: &Value) -> Option<String> {
    match value {
        Value::String(text) if !text.trim().is_empty() => Some(text.trim().to_owned()),
        Value::Array(items) => {
            let parts: Vec<String> = items.iter().filter_map(joined).collect();
            (!parts.is_empty()).then(|| parts.join("; "))
        }
        Value::Object(_) => Some(value.to_string()),
        _ => None,
    }
}

fn chars(value: &Value) -> usize {
    value.to_string().chars().count()
}

/// Level-one and level-two sections of a report as `(heading, start, end)` in
/// characters, ignoring fenced code. A section runs to the next such heading.
pub fn section_anchors(markdown: &str) -> Vec<(String, u64, u64)> {
    let mut found: Vec<(String, u64)> = Vec::new();
    let (mut at, mut fenced) = (0u64, false);
    for line in markdown.split_inclusive('\n') {
        let text = line.trim_end_matches(['\n', '\r']);
        if text.trim_start().starts_with("```") || text.trim_start().starts_with("~~~") {
            fenced = !fenced;
        } else if !fenced && (text.starts_with("## ") || text.starts_with("# ")) {
            found.push((text.trim_start_matches('#').trim().to_owned(), at));
        }
        at += line.chars().count() as u64;
    }
    let total = at;
    let starts: Vec<u64> = found.iter().map(|f| f.1).collect();
    found
        .into_iter()
        .enumerate()
        .map(|(index, (heading, start))| {
            (
                heading,
                start,
                starts.get(index + 1).copied().unwrap_or(total),
            )
        })
        .collect()
}

/// The digest of report `report_id` (edition `sha256`) of `task`, with the
/// character ranges it marks essential: the open-items sections (blockers,
/// remaining work, risks) when the recorded result left something open, each small
/// enough to deliver inline. `markdown` is the verified report text, used only for
/// section anchors. A digest that had to drop content says so: `truncated: true`,
/// the original character count, what was dropped and the report to read.
pub fn build(
    db: &Connection,
    task: &str,
    report_id: &str,
    sha256: &str,
    markdown: Option<&str>,
) -> CoreResult<(Value, Vec<(u64, u64)>)> {
    let edition: Option<(String, String, i64)> = db
        .query_row(
            "SELECT e.title,e.summary,e.size_bytes FROM reports r JOIN editions e ON e.report_id=r.id
             WHERE r.task_id=? AND r.id=? AND e.digest=? ORDER BY e.sequence DESC LIMIT 1",
            (task, report_id, sha256),
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    let producer: Option<(String, String, Option<String>, String)> = db
        .query_row(
            "SELECT node_id,role,assignment_ref,result_json FROM runtime_nodes
             WHERE task_id=? AND stage='execution' AND json_extract(result_json,'$.report_ref')=?
             ORDER BY revision DESC LIMIT 1",
            (task, report_id),
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()?;
    let result: Value = producer
        .as_ref()
        .map(|p| serde_json::from_str(&p.3))
        .transpose()?
        .unwrap_or(Value::Null);
    let mut out = json!({"report_id":report_id,"sha256":sha256});
    if let Some((title, summary, bytes)) = &edition {
        out["title"] = json!(cut(title, 120));
        out["size_bytes"] = json!(bytes);
        if result["summary"].as_str().is_none() {
            out["conclusion"] = json!(cut(summary, 400));
        }
    }
    if let Some((node, role, assignment, _)) = &producer {
        out["node"] = json!(node);
        out["role"] = json!(role.trim_start_matches("worker-"));
        if let Some(summary) = result["summary"].as_str() {
            out["conclusion"] = json!(cut(summary, 400));
        }
        let outcome = result["assignment_outcome"]
            .as_str()
            .or(result["objective_status"].as_str());
        if let Some(outcome) = outcome {
            out["outcome"] = json!(cut(outcome, 40));
        }
        if let Some(assignment) = assignment {
            if let Some(paths) =
                crate::lifecycle::reconciliation::outcome_changes(db, task, assignment)?
            {
                out["changed_files"] = json!({"total":paths.len(),
                    "paths":paths.iter().take(6).map(|p| cut(p, 100)).collect::<Vec<_>>()});
            }
        }
    }
    let mut open = serde_json::Map::new();
    if let Some(blocker) = joined(&result["blocker"]) {
        open.insert("blocker".into(), json!(cut(&blocker, 200)));
    }
    if let Some(remaining) = joined(&result["remaining"]) {
        open.insert("remaining".into(), json!(cut(&remaining, 200)));
    }
    let checks = result["checks"].as_array().cloned().unwrap_or_default();
    let (passed, unpassed): (Vec<&Value>, Vec<&Value>) = checks
        .iter()
        .partition(|c| c["outcome"].as_str() == Some("passed"));
    if !unpassed.is_empty() {
        open.insert(
            "checks".into(),
            json!(unpassed
                .iter()
                .take(3)
                .map(
                    |c| json!({"name":cut(c["name"].as_str().unwrap_or_default(), 60),
                    "outcome":c["outcome"]})
                )
                .collect::<Vec<_>>()),
        );
    }
    let has_open = !open.is_empty();
    if has_open {
        out["open"] = Value::Object(open);
    }
    if !checks.is_empty() {
        out["verified_checks"] = json!({"passed":passed.len(),"total":checks.len(),
            "names":passed.iter().take(4)
                .map(|c| cut(c["name"].as_str().unwrap_or_default(), 60)).collect::<Vec<_>>()});
    }
    let mut essential: Vec<(u64, u64)> = Vec::new();
    if let Some(markdown) = markdown {
        let anchors = section_anchors(markdown);
        out["sections"] = json!(anchors
            .iter()
            .take(SECTIONS_LISTED)
            .map(
                |(heading, start, end)| json!({"heading":cut(heading, 50),"start":start,"end":end})
            )
            .collect::<Vec<_>>());
        out["sections_total"] = json!(anchors.len());
        if has_open {
            for (heading, start, end) in &anchors {
                let lower = heading.to_lowercase();
                if essential.len() < ESSENTIAL_SECTIONS
                    && end - start <= ESSENTIAL_SECTION_CHARS
                    && OPEN_KEYWORDS.iter().any(|k| lower.contains(k))
                {
                    essential.push((*start, *end));
                }
            }
        }
    }
    if !essential.is_empty() {
        out["essential"] = json!(essential
            .iter()
            .map(|(start, end)| json!({"start":start,"end":end}))
            .collect::<Vec<_>>());
    }
    out["read_with"] = json!("read_report(report_id, start=<section start>)");
    // Shed the least important content until the digest fits its cap.
    let original = chars(&out);
    let mut dropped = Vec::new();
    // A digest that sheds content also carries the truncation marker: leave room.
    let limit = if original > DIGEST_CHARS {
        DIGEST_CHARS - MARKER_RESERVE
    } else {
        DIGEST_CHARS
    };
    for step in 0..8 {
        if chars(&out) <= limit {
            break;
        }
        match step {
            0 => {
                if let Some(list) = out["sections"].as_array_mut() {
                    list.truncate(4);
                }
                dropped.push("sections beyond 4");
            }
            1 => {
                out["changed_files"]["paths"] = json!([]);
                dropped.push("changed_files.paths");
            }
            2 => {
                out["verified_checks"]["names"] = json!([]);
                dropped.push("verified_checks.names");
            }
            3 => {
                if let Some(text) = out["conclusion"].as_str() {
                    out["conclusion"] = json!(cut(text, 160));
                }
                out["sections"] = json!([]);
                dropped.push("sections, conclusion tail");
            }
            4 => {
                if let Some(text) = out["open"]["remaining"].as_str() {
                    out["open"]["remaining"] = json!(cut(text, 80));
                }
                if let Some(text) = out["open"]["blocker"].as_str() {
                    out["open"]["blocker"] = json!(cut(text, 80));
                }
                if let Some(list) = out["open"]["checks"].as_array_mut() {
                    list.truncate(1);
                }
                dropped.push("open detail");
            }
            5 => {
                if let Some(text) = out["conclusion"].as_str() {
                    out["conclusion"] = json!(cut(text, 80));
                }
                out["title"] = json!(cut(out["title"].as_str().unwrap_or_default(), 40));
                dropped.push("title, conclusion");
            }
            6 => {
                out["verified_checks"] = json!({"passed":out["verified_checks"]["passed"]});
                if out.get("open").is_some() {
                    out["open"] =
                        json!({"present":true,"read_with":"the report's open-items section"});
                }
                dropped.push("verified_checks, open detail");
            }
            _ => {
                out["changed_files"] = json!({"total":out["changed_files"]["total"]});
                out["sections_total"] = json!(out["sections_total"]);
                dropped.push("changed_files");
            }
        }
    }
    if !dropped.is_empty() {
        out["truncated"] = json!(true);
        out["truncated_detail"] = json!({"original_characters":original,"dropped":dropped,
            "source":{"tool":"read_report","report_id":report_id}});
    }
    Ok((out, essential))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn anchors_are_character_ranges_that_skip_fenced_headings() {
        let text = "# T\nintro\n## Changes\nfiles é\n```\n## not a heading\n```\n## Risks and remaining work\nnone\n";
        let anchors = section_anchors(text);
        let names: Vec<_> = anchors.iter().map(|a| a.0.as_str()).collect();
        assert_eq!(names, ["T", "Changes", "Risks and remaining work"]);
        let last = anchors.last().unwrap();
        assert_eq!(last.2, text.chars().count() as u64);
        let chars: Vec<char> = text.chars().collect();
        let slice: String = chars[last.1 as usize..last.2 as usize].iter().collect();
        assert!(slice.starts_with("## Risks"));
        assert_eq!(anchors[1].2, last.1);
    }

    #[test]
    fn cut_marks_the_cut_and_keeps_short_text() {
        assert_eq!(cut("short", 10), "short");
        assert_eq!(cut("abcdefghij", 5).chars().count(), 5);
        assert!(cut("abcdefghij", 5).ends_with('…'));
    }
}

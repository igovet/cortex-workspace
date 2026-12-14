//! Required immutable reading is scoped to the current node and worker attempt.
use crate::{error::refuse, CoreError, CoreResult};
use rusqlite::{Connection, OptionalExtension};
use serde_json::{json, Value};
use std::{collections::BTreeSet, ops::Range};

pub(crate) fn validate(node: &Value, node_index: usize) -> CoreResult<()> {
    let Some(required) = node.get("required_reports") else {
        return Ok(());
    };
    let entries = required
        .as_array()
        .filter(|v| !v.is_empty() && v.len() <= 8)
        .ok_or(CoreError::Refused("invalid_required_reports"))?;
    let mut seen = BTreeSet::new();
    for (entry_index, entry) in entries.iter().enumerate() {
        let fields = entry
            .as_object()
            .ok_or(CoreError::Refused("invalid_required_reports"))?;
        let valid = if let Some(source) = entry["from_node"].as_str() {
            if !node["dependencies"]
                .as_array()
                .is_some_and(|deps| deps.iter().any(|v| v == source))
            {
                return Err(CoreError::IndirectRequiredReport {
                    node: node_index,
                    entry: entry_index,
                });
            }
            fields
                .keys()
                .all(|k| matches!(k.as_str(), "from_node" | "section"))
        } else {
            fields
                .keys()
                .all(|k| matches!(k.as_str(), "report_id" | "sha256" | "section"))
                && entry["report_id"]
                    .as_str()
                    .and_then(|id| id.strip_prefix("r_"))
                    .is_some_and(|id| hex(id, 12))
                && entry["sha256"].as_str().is_some_and(|s| hex(s, 64))
        };
        if !valid || !seen.insert(entry.to_string()) {
            return refuse("invalid_required_reports");
        }
        if let Some(section) = entry.get("section") {
            let valid = section.as_object().is_some_and(|fields| fields.len() == 2)
                && section["start"]
                    .as_u64()
                    .zip(section["end"].as_u64())
                    .is_some_and(|(start, end)| start < end && end <= 1_000_000_000);
            if !valid {
                return refuse("invalid_required_reports");
            }
        }
    }
    Ok(())
}

fn hex(value: &str, len: usize) -> bool {
    value.len() == len
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn edition_size(db: &Connection, task: &str, id: &str, sha: &str) -> CoreResult<Option<u64>> {
    Ok(db
        .query_row(
            "SELECT CASE WHEN count(*)=1 AND min(e.digest)=?3 THEN min(e.size_bytes) END
         FROM reports r JOIN editions e ON e.report_id=r.id
         WHERE r.task_id=?1 AND r.id=?2 AND r.kind='report'",
            (task, id, sha),
            |r| r.get::<_, Option<i64>>(0),
        )?
        .and_then(|bytes| u64::try_from(bytes).ok()))
}

pub(crate) fn validate_existing(db: &Connection, task: &str, plan: &Value) -> CoreResult<()> {
    for node in plan["tasks"].as_array().into_iter().flatten() {
        for entry in node["required_reports"].as_array().into_iter().flatten() {
            if let (Some(id), Some(sha)) = (entry["report_id"].as_str(), entry["sha256"].as_str()) {
                let bytes = edition_size(db, task, id, sha)?
                    .ok_or(CoreError::Refused("required_report_unavailable"))?;
                // A UTF-8 character occupies at least one byte. Reject only a
                // provably impossible range. The reader checks actual characters.
                if entry["section"]["end"]
                    .as_u64()
                    .is_some_and(|end| end > bytes)
                {
                    return refuse("required_report_section_unavailable");
                }
            }
        }
    }
    Ok(())
}

pub fn selected(db: &Connection, task: &str, node: &str) -> CoreResult<Vec<Value>> {
    let (revision, raw): (i64, Option<String>) = db.query_row(
        "SELECT revision,plan_json FROM runtime_tasks WHERE task_id=?",
        [task],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let Some(raw) = raw else {
        return Ok(Vec::new());
    };
    let plan: Value = serde_json::from_str(&raw)?;
    let Some(entries) = plan["tasks"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|item| item["id"] == node)
        .and_then(|item| item["required_reports"].as_array())
    else {
        return Ok(Vec::new());
    };
    let mut result = Vec::with_capacity(entries.len());
    for entry in entries {
        let mut bound = entry.clone();
        let mut after = 0;
        if let Some(source) = entry["from_node"].as_str() {
            let identity: Option<(String, String, i64)> = db.query_row(
                "SELECT json_extract(n.result_json,'$.report_ref'),json_extract(n.result_json,'$.report_digest'),min(e.id)
                 FROM runtime_nodes n JOIN delegation_provisioning p ON p.task_id=n.task_id AND p.idempotency_key=n.assignment_ref
                 JOIN runtime_events e ON e.task_id=n.task_id AND e.type='WORKER_COMPLETED' AND e.actor='runtime'
                   AND json_extract(e.payload_json,'$.assignment_ref')=n.assignment_ref
                   AND json_extract(e.payload_json,'$.attempt_id')=p.attempt_id
                   AND json_extract(e.payload_json,'$.result.report_ref')=json_extract(n.result_json,'$.report_ref')
                   AND json_extract(e.payload_json,'$.result.report_digest')=json_extract(n.result_json,'$.report_digest')
                 WHERE n.task_id=? AND n.revision=? AND n.node_id=? AND n.stage='execution' AND n.status='completed'
                 HAVING count(*)=1",
                (task, revision, source), |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?)),
            ).optional()?;
            let identity = match identity {
                Some(_) => identity,
                None => crate::lifecycle::plan::recovery_execution::retained_dependency(
                    db, task, revision, source,
                )?
                .map(|r| (r.report, r.digest, r.event)),
            };
            if let Some((id, sha, event)) = identity {
                bound["report_id"] = json!(id);
                bound["sha256"] = json!(sha);
                after = event;
            }
        }
        let available = match (bound["report_id"].as_str(), bound["sha256"].as_str()) {
            (Some(id), Some(sha)) => edition_size(db, task, id, sha)?.is_some(),
            _ => false,
        };
        bound["binding_event"] = json!(after);
        bound["available"] = json!(available);
        result.push(bound);
    }
    Ok(result)
}

/// Same assignment, channel and attempt must cover the exact edition.
pub fn unread(
    db: &Connection,
    task: &str,
    assignment: &str,
    channel: &str,
    attempt: &str,
) -> CoreResult<Vec<Value>> {
    let mut missing = Vec::new();
    for required in for_assignment(db, task, assignment)? {
        if required["available"] != true
            || !read_coverage(db, task, assignment, channel, attempt, &required, None)?.complete
        {
            missing.push(required);
        }
    }
    Ok(missing)
}

pub fn for_assignment(db: &Connection, task: &str, assignment: &str) -> CoreResult<Vec<Value>> {
    let node: Option<String> = db.query_row(
        "SELECT n.node_id FROM runtime_nodes n JOIN runtime_tasks t USING(task_id)
         WHERE n.task_id=? AND n.revision=t.revision AND n.assignment_ref=? AND n.stage='execution'",
        (task, assignment), |r| r.get(0),
    ).optional()?;
    node.map(|node| selected(db, task, &node))
        .transpose()
        .map(Option::unwrap_or_default)
}

pub struct ReadCoverage {
    pub complete: bool,
    pub missing: Vec<Range<u64>>,
    pub next_cursor: Option<String>,
    /// A whole report whose delivered digest satisfies it except for the
    /// essential ranges listed in `missing`.
    pub digest: bool,
}

/// Runtime receipt that the digest of one required report was delivered to a
/// worker channel and attempt. Its `essential` ranges (possibly none) are the only
/// parts of a whole-report requirement that still need a full read.
pub const DIGEST_EVENT: &str = "REQUIRED_REPORT_DIGEST_DELIVERED";

/// The essential character ranges recorded by the digest receipt of a whole-report
/// requirement on this assignment, channel and attempt, or `None` without one.
fn digest_receipt(
    db: &Connection,
    task: &str,
    assignment: &str,
    channel: &str,
    attempt: &str,
    required: &Value,
) -> CoreResult<Option<Vec<(u64, u64)>>> {
    let raw: Option<String> = db
        .query_row(
            "SELECT payload_json FROM runtime_events WHERE task_id=?1 AND type=?2 AND actor='runtime' AND id>?3
             AND json_extract(payload_json,'$.assignment_ref')=?4 AND json_extract(payload_json,'$.channel_id')=?5
             AND json_extract(payload_json,'$.attempt')=?6 AND json_extract(payload_json,'$.report_id')=?7
             AND json_extract(payload_json,'$.sha256')=?8 ORDER BY id DESC LIMIT 1",
            (
                task,
                DIGEST_EVENT,
                required["binding_event"].as_i64().unwrap_or(0),
                assignment,
                channel,
                attempt,
                required["report_id"].as_str(),
                required["sha256"].as_str(),
            ),
            |r| r.get(0),
        )
        .optional()?;
    let Some(raw) = raw else {
        return Ok(None);
    };
    let payload: Value = serde_json::from_str(&raw)?;
    Ok(Some(
        payload["essential"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|r| r["start"].as_u64().zip(r["end"].as_u64()))
            .filter(|(start, end)| start < end)
            .collect(),
    ))
}

/// Match receipts from the current channel and attempt. Whole reports retain
/// their linked-cursor requirement unless the runtime delivered the report digest
/// on this channel and attempt: that satisfies everything but the digest's
/// essential sections. Sections may combine positioned pages.
pub fn read_coverage(
    db: &Connection,
    task: &str,
    assignment: &str,
    channel: &str,
    attempt: &str,
    required: &Value,
    verified_total: Option<u64>,
) -> CoreResult<ReadCoverage> {
    let section = required["section"]["start"]
        .as_u64()
        .zip(required["section"]["end"].as_u64());
    // A delivered digest turns a whole-report requirement into one over the ranges
    // it marked essential (none: satisfied).
    let sections: Vec<(u64, u64)> = match section {
        Some(one) => vec![one],
        None => match digest_receipt(db, task, assignment, channel, attempt, required)? {
            Some(essential) if essential.is_empty() => {
                return Ok(ReadCoverage {
                    complete: true,
                    missing: Vec::new(),
                    next_cursor: None,
                    digest: true,
                })
            }
            Some(essential) => essential,
            None => Vec::new(),
        },
    };
    let section_end = sections.iter().map(|s| s.1).max();
    let mut statement = db.prepare(
        "SELECT payload_json FROM runtime_events WHERE task_id=?1 AND type='REPORT_PAGE_READ' AND actor='runtime' AND id>?2
         AND json_extract(payload_json,'$.assignment_ref')=?3 AND json_extract(payload_json,'$.channel_id')=?4
         AND json_extract(payload_json,'$.attempt')=?5 AND json_extract(payload_json,'$.report_id')=?6
         AND json_extract(payload_json,'$.sha256')=?7
         AND json_extract(payload_json,'$.required_inline')=1 ORDER BY id LIMIT 10001",
    )?;
    let mut rows = statement.query((
        task,
        required["binding_event"].as_i64().unwrap_or(0),
        assignment,
        channel,
        attempt,
        required["report_id"].as_str(),
        required["sha256"].as_str(),
    ))?;
    let mut ranges = Vec::new();
    let mut whole_pages = Vec::new();
    let mut count = 0;
    while let Some(row) = rows.next()? {
        count += 1;
        if count > 10000 {
            break;
        }
        let raw: String = row.get(0)?;
        let page: Value = serde_json::from_str(&raw)?;
        let Some((start, end)) = page["start_character"]
            .as_u64()
            .zip(page["end_character"].as_u64())
        else {
            continue;
        };
        let Some(total) = page["total_characters"].as_u64() else {
            continue;
        };
        if start >= end || end > total || verified_total.is_some_and(|expected| total != expected) {
            continue;
        }
        if let Some(required_end) = section_end {
            if required_end <= total {
                ranges.push((start, end));
            }
        } else {
            whole_pages.push((
                start,
                end,
                total,
                page["cursor"].as_str().map(str::to_owned),
                page["next_cursor"].as_str().map(str::to_owned),
            ));
        }
    }

    // A deduplicated continuation may have been recorded before its predecessor.
    // Valid pages advance strictly, so sorting by start visits every possible
    // predecessor before the page it links to, regardless of insertion order.
    whole_pages.sort_unstable_by_key(|page| page.0);
    let mut linked_end = 0;
    let mut resume_cursor = None;
    let mut cursors = BTreeSet::new();
    for (start, end, total, cursor, next_cursor) in whole_pages {
        let linked = match cursor {
            Some(cursor) => cursors.contains(&(cursor, start, total)),
            None => start == 0,
        };
        if linked {
            if let Some(next) = next_cursor {
                if end < total && end > linked_end {
                    linked_end = end;
                    resume_cursor = Some(next.clone());
                }
                cursors.insert((next, end, total));
            } else if end == total {
                return Ok(ReadCoverage {
                    complete: true,
                    missing: Vec::new(),
                    next_cursor: None,
                    digest: false,
                });
            }
        }
    }
    if count > 10000 {
        return refuse("required_report_read_limit");
    }
    if section_end.is_some() {
        ranges.sort_unstable();
        let mut missing = Vec::new();
        for (from, required_end) in sections {
            let mut covered = from;
            for &(start, end) in &ranges {
                if covered >= required_end {
                    break;
                }
                if end <= covered {
                    continue;
                }
                if start > covered {
                    missing.push(covered..start.min(required_end));
                }
                covered = covered.max(end);
            }
            if covered < required_end {
                missing.push(covered..required_end);
            }
        }
        return Ok(ReadCoverage {
            complete: missing.is_empty(),
            missing,
            next_cursor: None,
            digest: section.is_none(),
        });
    }
    let missing = verified_total
        .filter(|&total| linked_end < total)
        .map(|total| linked_end..total)
        .into_iter()
        .collect();
    Ok(ReadCoverage {
        complete: false,
        missing,
        next_cursor: resume_cursor,
        digest: false,
    })
}

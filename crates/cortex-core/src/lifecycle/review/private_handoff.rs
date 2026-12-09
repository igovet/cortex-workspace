use crate::{error::refuse, CoreResult, TaskState};
use rusqlite::{Connection, OptionalExtension, Transaction};
use serde_json::{json, Value};
use std::collections::BTreeMap;

use super::{domain, event_tx};
use crate::lifecycle::{question_routing, waits::option_label};

const CHECK_ID: &str = "private_handoff_transcript";
const HANDOFF: &str = "private_handoff_review";
const DECISION: &str = "PRIVATE_HANDOFF_REVIEW_DECIDED";

pub(in crate::lifecycle) fn validate_plan(plan: &Value) -> CoreResult<()> {
    let Some(check) = plan.get(HANDOFF) else {
        return Ok(());
    };
    let valid_path = |value: &Value| {
        value.as_str().is_some_and(|path| {
            path.len() <= 512
                && !path.contains(['\\', '*', '?', '[', ']', '`'])
                && !path.chars().any(char::is_control)
                && path.split('/').all(|segment| {
                    !segment.is_empty() && segment != "." && segment != ".." && segment != ".git"
                })
        })
    };
    if check.as_object().is_none_or(|fields| fields.len() != 2)
        || !valid_path(&check["audio"])
        || !valid_path(&check["transcript"])
        || check["audio"] == check["transcript"]
    {
        return refuse("invalid_private_handoff_review");
    }
    Ok(())
}

pub fn packet_check(
    db: &Connection,
    task: &str,
    manifest_complete: bool,
    hashes: &BTreeMap<String, String>,
    digest: Option<&str>,
) -> CoreResult<Option<Value>> {
    let Some(plan) = crate::lifecycle::plan::plan_in_force(db, task)? else {
        return Ok(None);
    };
    let check = &plan[HANDOFF];
    if !manifest_complete
        || !["audio", "transcript"].iter().all(|field| {
            check[field]
                .as_str()
                .and_then(|path| hashes.get(path))
                .is_some_and(|hash| hash.len() == 64)
        })
    {
        return Ok(None);
    }
    let Some(digest) = digest.filter(|digest| digest.len() == 64) else {
        return Ok(None);
    };
    let (_, revision) = domain::task_tx(db, task)?;
    let excluded = decision(db, task, &scope(revision, digest, check))? == Some(true);
    Ok(Some(json!({"id":CHECK_ID,"purpose":"private_handoff",
    "audio":check["audio"],"transcript":check["transcript"],
    "owner_excluded":excluded,
    "description":if excluded {
        "The owner excluded this word-for-word check for this private handoff. Keep the exclusion separate from the rest of the review, including these files and any publication restrictions."
    } else {
        "Compare the recording against the transcript word for word. Report this check ID as both item and check_id if this check alone cannot run; name any unread files separately."
    }})))
}

pub(in crate::lifecycle) fn valid_gap(gap: &Value, packet: &Value) -> bool {
    gap["check_id"] == CHECK_ID
        && gap["item"] == CHECK_ID
        && gap["blocker"] == "tool_unavailable"
        && packet[HANDOFF]["id"] == CHECK_ID
}

pub(super) fn is_check(gap: &Value) -> bool {
    gap["check_id"] == CHECK_ID && gap["item"] == CHECK_ID
}

pub(super) fn binding(
    db: &Connection,
    task: &str,
    revision: i64,
    node: &str,
    result: &Value,
) -> CoreResult<Option<Value>> {
    let Some(digest) = result["project_digest"]
        .as_str()
        .filter(|digest| digest.len() == 64 && result["review_binding"] == "checkout")
    else {
        return Ok(None);
    };
    let check: Option<String> = db
        .query_row(
            "SELECT json_extract(packet.payload_json,'$.packet.private_handoff_review')
         FROM runtime_nodes n
         JOIN runtime_events packet ON packet.task_id=n.task_id AND packet.actor='runtime'
             AND packet.type='REVIEW_PACKET'
             AND json_extract(packet.payload_json,'$.assignment_ref')=n.assignment_ref
         JOIN runtime_events started ON started.task_id=n.task_id AND started.actor='runtime'
             AND started.type='REVIEW_STARTED' AND started.id>packet.id
             AND json_extract(started.payload_json,'$.assignment_ref')=n.assignment_ref
             AND json_extract(started.payload_json,'$.binding')='checkout'
             AND json_extract(started.payload_json,'$.revision_digest')=?4
         WHERE n.task_id=?1 AND n.revision=?2 AND n.node_id=?3
         ORDER BY packet.id DESC LIMIT 1",
            (task, revision, node, digest),
            |row| row.get::<_, Option<String>>(0),
        )
        .optional()?
        .flatten();
    let Some(check) = check else {
        return Ok(None);
    };
    let check: Value = serde_json::from_str(&check)?;
    if check["id"] != CHECK_ID || check["purpose"] != "private_handoff" {
        return Ok(None);
    }
    let Some(plan) = crate::lifecycle::plan::plan_in_force(db, task)? else {
        return Ok(None);
    };
    if check["audio"] != plan[HANDOFF]["audio"]
        || check["transcript"] != plan[HANDOFF]["transcript"]
    {
        return Ok(None);
    }
    Ok(Some(scope(revision, digest, &check)))
}

fn scope(revision: i64, digest: &str, check: &Value) -> Value {
    json!({"revision":revision,"checkout_digest":digest,"check_id":CHECK_ID,
        "purpose":"private_handoff","audio":check["audio"],"transcript":check["transcript"]})
}

/// None means no decision for these exact inputs.
pub(super) fn decision(db: &Connection, task: &str, binding: &Value) -> CoreResult<Option<bool>> {
    Ok(db
        .query_row(
            "SELECT json_extract(payload_json,'$.excluded') FROM runtime_events
         WHERE task_id=?1 AND actor='runtime' AND type=?2
           AND json_extract(payload_json,'$.binding')=?3
           AND id>coalesce((SELECT max(id) FROM runtime_events WHERE task_id=?1
               AND type IN ('TASK_REOPENED','USER_STEERING','PLAN_AMENDED')),0)
         ORDER BY id DESC LIMIT 1",
            (task, DECISION, binding.to_string()),
            |row| row.get(0),
        )
        .optional()?)
}

pub(super) fn ask_tx(db: &Transaction<'_>, task: &str, binding: &Value) -> CoreResult<()> {
    let paths = ["audio", "transcript"]
        .into_iter()
        .map(|field| {
            binding[field]
                .as_str()
                .map(str::to_owned)
                .ok_or(crate::CoreError::Refused("invalid_private_handoff_review"))
        })
        .collect::<CoreResult<Vec<_>>>()?;
    question_routing::stage(db, task, question_routing::Request {
        kind: HANDOFF,
        facts: json!({"binding":binding,"check_unavailable":true,
            "instruction":"Explain that the word-for-word recording and transcript comparison could not run. Name both paths. This decision covers these exact materials and this check only; independent review and any publication restrictions continue."}),
        ordered_actions: &[
            ("keep_word_for_word_check", "Keep the check required for this exact private handoff."),
            ("exclude_word_for_word_check", "Omit only the word-for-word check for this exact private handoff and disclose it as not run."),
        ],
        required_literals: paths,
        opening: json!({"private_handoff_review":binding}),
        retry: false,
    })
}

pub(in crate::lifecycle) fn record_answer_tx(
    db: &Transaction<'_>,
    task: &str,
    saved: &Value,
    question: &str,
    text: &str,
    selected: Option<usize>,
) -> CoreResult<()> {
    let binding = &saved[HANDOFF];
    if binding.is_null() || saved["question_id"] != question {
        return Ok(());
    }
    let (state, revision) = domain::task_tx(db, task)?;
    if state != TaskState::WaitingUser || binding["revision"] != revision {
        return refuse("private_handoff_review_binding_changed");
    }
    let excluded = if saved["technical_recovery_request"].is_string() {
        selected.is_some_and(|index| {
            saved["option_actions"][index] == "exclude_word_for_word_check"
                && option_label(&saved["options"][index]) == Some(text)
        })
    } else {
        selected == Some(1) && saved["options"][1].as_str() == Some(text)
    };
    event_tx(
        db,
        task,
        DECISION,
        json!({
            "question_id":question,"binding":binding,
            "excluded":excluded,
        }),
    )?;
    Ok(())
}

pub(super) fn limit(binding: &Value) -> Value {
    json!({"name":"Word-for-word recording and transcript check","outcome":"not_run",
        "source":"runtime","blocker":"The owner excluded this check from the private handoff of these materials.",
        "check_id":CHECK_ID,"private_handoff_scope":binding})
}

/// Retain the old receipt in history without presenting it as a decision about
/// the current revision, checkout, or later independent review.
pub fn current_limit(
    db: &Connection,
    task: &str,
    result: &Value,
    check: &Value,
) -> CoreResult<bool> {
    let Some(scope) = check.get("private_handoff_scope") else {
        return Ok(true);
    };
    let (_, revision) = domain::task_tx(db, task)?;
    if check["source"] != "runtime"
        || scope["revision"] != revision
        || result["project_digest"] != scope["checkout_digest"]
        || decision(db, task, scope)? != Some(true)
    {
        return Ok(false);
    }
    let current = crate::lifecycle::completion::completion_review(db, task)?
        .and_then(|review| review.result)
        .map(|report| serde_json::from_str::<Value>(&report))
        .transpose()?;
    Ok(current.is_some_and(|current| current["report_ref"] == result["report_ref"]))
}

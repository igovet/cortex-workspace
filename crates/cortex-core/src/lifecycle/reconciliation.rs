//! Coordinator proposals after runtime verification. No model pass flag is evidence.
use super::{domain, event_tx, plan, request_tx};
use crate::{error::refuse, CoreError, CoreResult, TaskState};
use rusqlite::{Connection, OptionalExtension, Transaction};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};

fn normalized(s: &str) -> String {
    s.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}
fn results(db: &Connection, task: &str) -> CoreResult<Vec<Value>> {
    Ok(db
        .prepare(
            "SELECT n.result_json FROM runtime_nodes n JOIN runtime_tasks t USING(task_id)
             WHERE n.task_id=?1 AND n.revision=t.revision AND n.result_json IS NOT NULL
             UNION ALL
             SELECT json_extract(e.payload_json,'$.previous_result') FROM runtime_events e
             JOIN runtime_tasks t USING(task_id)
             WHERE e.task_id=?1 AND e.type='REVIEW_EVIDENCE_RETURNED' AND e.actor='runtime'
               AND json_extract(e.payload_json,'$.revision')=t.revision",
        )?
        .query_map([task], |r| r.get::<_, String>(0))?
        .map(|r| Ok(serde_json::from_str(&r?)?))
        .collect::<CoreResult<Vec<_>>>()?)
}
/// A runtime pass closes a declared-command gap only on the current reviewed
/// revision. Command-less gaps remain disclosed; unrelated passes cannot hide them.
pub fn gaps(db: &Connection, task: &str) -> CoreResult<BTreeMap<String, String>> {
    gaps_with_reviewed_pass(db, task, true)
}

/// The current reviewed runtime pass, with its exact retained command receipts.
/// A reopened task or a newer verification decision invalidates the old pass.
pub fn current_reviewed_verification(db: &Connection, task: &str) -> CoreResult<Option<Value>> {
    Ok(super::completion::current_reviewed_pass(db, task)?.map(|(_, pass)| pass))
}

/// A worker's prospective declaration is covered by the accepted plan command
/// on the same reviewed contents. A claimed execution with unknown evidence
/// and an actual failure are separate observations.
pub fn covered_by_reviewed_verification(
    pass: &Value,
    project_digest: Option<&str>,
    revision: i64,
    check: &Value,
) -> bool {
    let Some(project) = project_digest else {
        return false;
    };
    check["outcome"] == "not_run"
        && check["source"] != "runtime"
        && check["tool_call_ref"].is_null()
        && check["evidence_gap"].is_null()
        && pass["revision"] == revision
        && check["command"]
            .as_array()
            .is_some_and(|argv| !argv.is_empty())
        && pass["checks"].as_array().is_some_and(|checks| {
            checks.iter().any(|receipt| {
                if receipt["argv"] != check["command"] {
                    return false;
                }
                // retained_verification_pass already binds every receipt to the
                // current review. A scoped review digest is not a checkout hash.
                // In that case the same full checkout must be evidenced both
                // for this particular command and at final verification.
                let observed = pass["observed_checkout_digest"].as_str();
                if pass["revision_digest"] == project {
                    return pass["observed_checkout_digest"].is_null() || observed == Some(project);
                }
                if observed != Some(project) || !pass["reviewed_task_files"].is_object() {
                    return false;
                }
                let source = &receipt["source_evidence"];
                match source["kind"].as_str() {
                    Some("live_checkout") => {
                        source["before_checkout_digest"] == project
                            && source["after_checkout_digest"] == project
                            && source["preflight_checkout_digest"] == project
                    }
                    Some("immutable_snapshot") => source["source_digest"] == project,
                    Some("npm_source_snapshot") => {
                        source["source_digest"] == project
                            && source["preflight_checkout_digest"] == project
                            && source["after_checkout_digest"] == project
                            && source["cleanup_confirmed"] == true
                            && source["dependency_directories_stable"] == true
                    }
                    _ => false,
                }
            })
        })
}

fn gaps_with_reviewed_pass(
    db: &Connection,
    task: &str,
    use_pass: bool,
) -> CoreResult<BTreeMap<String, String>> {
    let verified = if use_pass {
        current_reviewed_verification(db, task)?
    } else {
        None
    };
    gaps_with_verification(db, task, verified.as_ref())
}

fn gaps_with_verification(
    db: &Connection,
    task: &str,
    verified: Option<&Value>,
) -> CoreResult<BTreeMap<String, String>> {
    let current: i64 = db.query_row(
        "SELECT revision FROM runtime_tasks WHERE task_id=?",
        [task],
        |r| r.get(0),
    )?;
    let mut gaps = BTreeMap::new();
    for result in results(db, task)? {
        for check in result["checks"].as_array().into_iter().flatten() {
            if !matches!(check["outcome"].as_str(), Some("not_run" | "unverified")) {
                continue;
            }
            if !super::review::private_handoff::current_limit(db, task, &result, check)? {
                continue;
            }
            let closed = verified.is_some_and(|pass| {
                covered_by_reviewed_verification(
                    pass,
                    result["project_digest"].as_str(),
                    current,
                    check,
                )
            });
            if !closed {
                let name = check["name"]
                    .as_str()
                    .ok_or(CoreError::Refused("invalid_worker_check"))?;
                gaps.insert(normalized(name), name.into());
            }
        }
    }
    // A limit the runtime disclosed when it broke a loop (`LOOP_BROKEN.limits`, for
    // example on a node of an earlier plan revision) stays a gap of the final result
    // until the task is reopened, so it reaches Not verified after a replan too.
    let broken = db
        .prepare(
            "SELECT payload_json FROM runtime_events WHERE task_id=?1 AND type='LOOP_BROKEN'
             AND id>coalesce((SELECT max(id) FROM runtime_events WHERE task_id=?1 AND type='TASK_REOPENED'),0)
             ORDER BY id",
        )?
        .query_map([task], |r| r.get::<_, String>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    for raw in broken {
        let v: Value = serde_json::from_str(&raw)?;
        for limit in v["limits"].as_array().into_iter().flatten() {
            if !matches!(limit["outcome"].as_str(), Some("not_run" | "unverified")) {
                continue;
            }
            if let Some(name) = limit["name"].as_str().filter(|n| !n.trim().is_empty()) {
                gaps.insert(normalized(name), name.into());
            }
        }
    }
    Ok(gaps)
}
fn authored_disclosure(text: &str) -> bool {
    const HEADINGS: &[&str] = &[
        "not verified",
        "what is not verified",
        "what was not verified",
        "what was not checked",
        "what was not tested",
        "unverified",
        "unverified checks",
        "unverified items",
        "verification gaps",
        "not checked",
        "not tested",
        "checks not run",
        "tests not run",
        "skipped checks",
        "skipped tests",
        "не проверено",
        "что не проверено",
        "что не было проверено",
        "что осталось непроверенным",
        "непроверенное",
        "непроверенные проверки",
        "непроверенные пункты",
        "не выполнено",
        "невыполненные проверки",
        "не запускалось",
    ];
    let reserved = |line: &str| {
        HEADINGS.contains(
            &normalized(
                &line
                    .replace(['*', '_', '`'], "")
                    .trim_matches([' ', '\t', ':', '#']),
            )
            .as_str(),
        )
    };
    let mut fence: Option<(char, usize)> = None;
    let mut previous = "";
    for line in text.lines() {
        let trimmed = line.trim_start_matches(' ');
        let indentation = line.len() - trimmed.len();
        let marker = trimmed.chars().next().filter(|c| matches!(c, '`' | '~'));
        let count = marker.map_or(0, |c| trimmed.chars().take_while(|v| *v == c).count());
        if let Some((c, n)) = fence {
            if indentation <= 3
                && marker == Some(c)
                && count >= n
                && trimmed[count..].trim().is_empty()
            {
                fence = None;
            }
            continue;
        }
        if indentation <= 3 && count >= 3 {
            fence = Some((marker.unwrap(), count));
            previous = "";
            continue;
        }
        if indentation >= 4 || line.starts_with(['\t', '>']) {
            previous = "";
            continue;
        }
        let hash = trimmed.chars().take_while(|c| *c == '#').count();
        if indentation <= 3
            && (1..=6).contains(&hash)
            && trimmed[hash..].starts_with([' ', '\t'])
            && reserved(&trimmed[hash..])
        {
            return true;
        }
        if indentation <= 3
            && !trimmed.is_empty()
            && (trimmed.trim_end().chars().all(|c| c == '=')
                || trimmed.trim_end().chars().all(|c| c == '-'))
            && reserved(previous)
        {
            return true;
        }
        previous = line;
    }
    false
}
/// The names a `not_verified` item may carry: a recorded check of the task (any
/// revision since it was last reopened) that did not pass, or a limit the runtime
/// itself recorded. Anything else (a deliverable that was not made, a step that was
/// skipped) is not a check gap: it is goal work, refused `not_verified_not_a_check`.
fn check_names(
    db: &Connection,
    task: &str,
    verified: Option<&Value>,
    mut names: BTreeSet<String>,
) -> CoreResult<BTreeSet<String>> {
    let rows = db
        .prepare(
            "WITH results AS (
               SELECT revision,result_json FROM runtime_nodes WHERE task_id=?1
               UNION ALL
               SELECT json_extract(payload_json,'$.revision'),json_extract(payload_json,'$.previous_result')
               FROM runtime_events WHERE task_id=?1 AND type='REVIEW_EVIDENCE_RETURNED' AND actor='runtime'
             ) SELECT n.revision,json_extract(n.result_json,'$.project_digest'),c.value
             FROM results n, json_each(n.result_json,'$.checks') c
             WHERE n.result_json IS NOT NULL AND json_valid(n.result_json)
             AND n.revision>=coalesce((SELECT json_extract(payload_json,'$.revision')+1 FROM runtime_events
               WHERE task_id=?1 AND type='TASK_REOPENED' ORDER BY id DESC LIMIT 1),0)",
        )?
        .query_map([task], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, Option<String>>(1)?,
                r.get::<_, String>(2)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    for (revision, digest, raw) in rows {
        let check: Value = serde_json::from_str(&raw).unwrap_or(Value::Null);
        if check["outcome"] != "passed"
            && !verified.is_some_and(|pass| {
                covered_by_reviewed_verification(pass, digest.as_deref(), revision, &check)
            })
        {
            if let Some(name) = check["name"].as_str() {
                names.insert(normalized(name));
            }
        }
    }
    let limits = db
        .prepare(
            "SELECT payload_json FROM runtime_events WHERE task_id=?1 AND type IN
               ('LOOP_BROKEN','REVIEW_LIMIT_DISCLOSED','REVIEW_CHANGE_SET_LIMITED','PRIOR_WORKER_CHECK_DISCLOSED')
             AND id>coalesce((SELECT max(id) FROM runtime_events WHERE task_id=?1 AND type='TASK_REOPENED'),0)",
        )?
        .query_map([task], |r| r.get::<_, String>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    for raw in limits {
        let event: Value = serde_json::from_str(&raw).unwrap_or(Value::Null);
        for limit in event["limits"].as_array().into_iter().flatten() {
            if let Some(name) = limit["name"].as_str().or(limit.as_str()) {
                names.insert(normalized(name));
            }
        }
    }
    // The runtime's own verification commands, named by their argv.
    let failed = db
        .prepare(
            "SELECT c.value FROM runtime_events e, json_each(e.payload_json,'$.checks') c
             WHERE e.task_id=? AND e.type IN ('VERIFICATION_FAILED','VERIFICATION_PASSED')",
        )?
        .query_map([task], |r| r.get::<_, String>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    for raw in failed {
        let check: Value = serde_json::from_str(&raw).unwrap_or(Value::Null);
        if let Some(argv) = check["argv"].as_array() {
            let words: Vec<&str> = argv.iter().filter_map(Value::as_str).collect();
            names.insert(normalized(&words.join(" ")));
            names.insert(normalized(&check["argv"].to_string()));
        }
    }
    Ok(names)
}
/// How a final result reports each goal outcome. `allow_not_done` is the owner's
/// decision to close the task as is (an answer to a question asked after
/// verification or after a runtime stop): only then may an outcome stay not done,
/// and the returned list keeps it for the disclosure.
///
/// - Plan outcomes in force: every id exactly once, no unknown id.
/// - A plan accepted before plans named outcomes (legacy): the coordinator names
///   the goal's outcomes here instead; at least one.
/// - No plan (a direct informational answer): optional.
pub fn final_outcomes(
    db: &Connection,
    task: &str,
    submitted: &Value,
    allow_not_done: bool,
) -> CoreResult<Vec<Value>> {
    let revision: i64 = db.query_row(
        "SELECT revision FROM runtime_tasks WHERE task_id=?",
        [task],
        |r| r.get(0),
    )?;
    let planned = plan::task_outcomes(db, task)?;
    let list = match submitted {
        Value::Null => Vec::new(),
        Value::Array(list) => list.clone(),
        _ => return refuse("invalid_final_outcomes"),
    };
    if list.is_empty() && (planned.is_some() || revision > 0) {
        return refuse("final_outcomes_required");
    }
    let mut seen = BTreeSet::new();
    for item in &list {
        let id =
            plan::outcome_id(&item["id"]).ok_or(CoreError::Refused("invalid_final_outcomes"))?;
        if !seen.insert(id.to_owned()) {
            return refuse("invalid_final_outcomes");
        }
        match item["status"].as_str() {
            Some("done") => {
                if item["evidence"]
                    .as_str()
                    .is_none_or(|e| e.trim().is_empty())
                {
                    return refuse("final_outcome_evidence_required");
                }
            }
            Some("not_done") => {}
            _ => return refuse("invalid_final_outcomes"),
        }
    }
    if let Some(planned) = &planned {
        let ids: BTreeSet<String> = planned
            .iter()
            .filter_map(|o| o["id"].as_str().map(str::to_owned))
            .collect();
        if seen.iter().any(|id| !ids.contains(id)) {
            return refuse("final_outcome_unknown");
        }
        if ids.iter().any(|id| !seen.contains(id)) {
            return refuse("final_outcomes_required");
        }
    }
    if !allow_not_done && list.iter().any(|o| o["status"] != "done") {
        return refuse("completion_goal_not_met");
    }
    Ok(list)
}
/// The plan outcomes a final result left out or did not do (for refusals).
pub fn unmet_outcomes(db: &Connection, task: &str, submitted: &Value) -> CoreResult<Vec<Value>> {
    let planned = plan::task_outcomes(db, task)?.unwrap_or_default();
    let list = submitted.as_array().cloned().unwrap_or_default();
    let mut out: Vec<Value> = planned
        .iter()
        .filter(|o| {
            !list
                .iter()
                .any(|s| s["id"] == o["id"] && s["status"] == "done")
        })
        .map(|o| json!({"id":o["id"],"statement":o["statement"]}))
        .collect();
    for s in &list {
        if s["status"] != "done" && !out.iter().any(|o| o["id"] == s["id"]) {
            out.push(json!({"id":s["id"]}));
        }
    }
    Ok(out)
}
/// Whether the recorded final result of `kind` (`SYNTHESIS_SUBMITTED`,
/// `SYNTHESIS_RUNTIME_COMPOSED` or `ANSWER_SUBMITTED`) reports every goal outcome
/// done, or not done only by the owner's close-as-is decision. A plan and final
/// result both recorded before outcomes existed (legacy) pass unchanged.
pub fn goal_met(db: &Connection, task: &str, payload: &Value) -> CoreResult<bool> {
    let planned = plan::task_outcomes(db, task)?;
    let Some(list) = payload["outcomes"].as_array() else {
        return Ok(planned.is_none());
    };
    let owner = payload["owner_closed_as_is"] == true;
    if list.iter().any(|o| o["status"] != "done") && !owner {
        return Ok(false);
    }
    Ok(planned.unwrap_or_default().iter().all(|o| {
        list.iter()
            .any(|s| s["id"] == o["id"] && (s["status"] == "done" || owner))
    }))
}
pub fn disclosed(db: &Connection, task: &str, text: &str, entries: &Value) -> CoreResult<String> {
    disclosed_with_reviewed_pass(db, task, text, entries, true)
}

/// Render the runtime's failure disposition after certification, so the final
/// result names each failing command even if it failed after answer submission.
pub(super) fn record_verification_disclosure(
    db: &Transaction<'_>,
    task: &str,
    failure: &Value,
    disposition: &Value,
) -> CoreResult<()> {
    let ru = domain::task_language_tx(db, task)? == "ru";
    let intro = if disposition["handoffs"].is_array() {
        if ru {
            "Эти команды завершились с ошибкой. Их исправление и повторная проверка переданы указанным задачам."
        } else {
            "These commands failed. The listed tasks received responsibility for fixing and rerunning them."
        }
    } else if ru {
        "По вашему решению задача закрыта с неуспешной повторной проверкой."
    } else {
        "You chose to close the task with these failed checks."
    };
    let commands = failure["unresolved_commands"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|argv| {
            let command = escape_markdown(&argv.to_string());
            match disposition["handoffs"]
                .as_array()
                .into_iter()
                .flatten()
                .find(|h| h["argv"] == *argv)
                .and_then(|h| h["recipient_task"].as_str())
            {
                Some(recipient) => format!("- {command} → {}", escape_markdown(recipient)),
                None => format!("- {command}"),
            }
        })
        .collect::<Vec<_>>()
        .join("\n");
    let text: String = db.query_row(
        "UPDATE runtime_tasks SET synthesis=rtrim(synthesis)||? WHERE task_id=? RETURNING synthesis",
        (format!("\n\n{intro}\n\n{commands}"), task), |r| r.get(0),
    )?;
    let synthesis_event: Option<i64> = db.query_row(
        "SELECT max(id) FROM runtime_events WHERE task_id=? AND type IN (
            'ANSWER_SUBMITTED','SYNTHESIS_RUNTIME_COMPOSED','SYNTHESIS_SUBMITTED')",
        [task],
        |r| r.get(0),
    )?;
    event_tx(
        db,
        task,
        "SYNTHESIS_VERIFICATION_DISCLOSED",
        json!({"synthesis_event":synthesis_event,"text":text,"revision":disposition["revision"],
            "verification_event":disposition["verification_event"]}),
    )?;
    Ok(())
}

fn disclosed_with_reviewed_pass(
    db: &Connection,
    task: &str,
    text: &str,
    entries: &Value,
    use_pass: bool,
) -> CoreResult<String> {
    disclosed_with_gaps(db, task, text, entries, use_pass, BTreeSet::new())
}

/// Each failed or unstarted node needs its own exact, case-sensitive ID.
/// Only check names use normalized matching.
fn disclosed_with_gaps(
    db: &Connection,
    task: &str,
    text: &str,
    entries: &Value,
    use_pass: bool,
    mut missing_nodes: BTreeSet<String>,
) -> CoreResult<String> {
    if text.trim().is_empty() {
        return refuse("synthesis_text_required");
    }
    let empty = vec![];
    let entries = if entries.is_null() {
        &empty
    } else {
        entries
            .as_array()
            .ok_or(CoreError::Refused("invalid_not_verified"))?
    };
    let mut listed = BTreeMap::new();
    // Keep the first blocker spelling and order without rescanning a large list.
    let mut group_by_blocker = BTreeMap::new();
    let mut groups: Vec<(&str, Vec<&str>)> = Vec::new();
    for item in entries {
        let blocker = item["blocker"]
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .ok_or(CoreError::Refused("synthesis_blocker_required"))?;
        let name = item["item"]
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .ok_or(CoreError::Refused("invalid_not_verified"))?;
        if !missing_nodes.remove(name) {
            listed.insert(normalized(name), name);
        }
        let label = item["description"]
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(name);
        let group = group_by_blocker
            .entry(normalized(blocker))
            .or_insert_with(|| {
                groups.push((blocker, Vec::new()));
                groups.len() - 1
            });
        groups[*group].1.push(label);
    }
    let verified = if use_pass {
        current_reviewed_verification(db, task)?
    } else {
        None
    };
    let required = gaps_with_verification(db, task, verified.as_ref())?;
    let missing: Vec<_> = required
        .iter()
        .filter(|(key, _)| !listed.contains_key(*key))
        .map(|(_, name)| name.clone())
        .chain(missing_nodes)
        .collect();
    let mut unknown = Vec::new();
    if !listed.is_empty() {
        let known = check_names(db, task, verified.as_ref(), required.into_keys().collect())?;
        unknown.extend(
            listed
                .into_iter()
                .filter(|(key, _)| !known.contains(key))
                .map(|(_, name)| name.to_owned()),
        );
    }
    if !missing.is_empty() || !unknown.is_empty() {
        return Err(CoreError::SynthesisCheckNames {
            code: if missing.is_empty() {
                "not_verified_not_a_check"
            } else {
                "synthesis_gaps_undisclosed"
            },
            missing,
            unknown,
        });
    }
    if entries.is_empty() {
        return Ok(text.into());
    }
    if authored_disclosure(text) {
        return refuse("synthesis_disclosure_in_text");
    }
    let (heading, label) = if domain::task_language_tx(db, task)? == "ru" {
        ("Не проверено", "причина")
    } else {
        ("Not verified", "blocker")
    };
    Ok(format!(
        "{}\n\n## {heading}\n\n{}",
        text.trim_end(),
        groups
            .into_iter()
            .map(|(blocker, names)| format!("- {} — {label}: {blocker}", names.join("; ")))
            .collect::<Vec<_>>()
            .join("\n")
    ))
}

/// Older synthesis records omitted empty lists.
fn same_synthesis_items(saved: &Value, submitted: &[Value]) -> bool {
    match saved {
        Value::Null => submitted.is_empty(),
        Value::Array(items) => items == submitted,
        _ => false,
    }
}

pub fn submit_synthesis_tx(db: &Transaction<'_>, task: &str, args: &Value) -> CoreResult<Value> {
    if domain::task_tx(db, task)?.0 != TaskState::Reconciling {
        return refuse("synthesis_not_expected");
    }
    if !super::sprint_planning::completion_ready(db, task)? {
        return refuse("sprint_plan_completion_required");
    }
    super::outcome_readiness::require_provider_confirmation(db, task, &[])?;
    let text = disclosed(
        db,
        task,
        args["text"]
            .as_str()
            .ok_or(CoreError::Refused("synthesis_text_required"))?,
        &args["not_verified"],
    )?;
    // A final result only for a met goal: an outcome not done is continued
    // (replan_request) or put to the owner (user_question_request), never synthesized.
    let outcomes = final_outcomes(db, task, &args["outcomes"], false)?;
    let previous: Option<String> = db.query_row(
        "SELECT synthesis FROM runtime_tasks WHERE task_id=?",
        [task],
        |r| r.get(0),
    )?;
    if let Some(previous) = previous {
        if previous != text {
            return refuse("synthesis_conflict");
        }
        let raw: Option<String> = db
            .query_row(
                "SELECT payload_json FROM runtime_events WHERE task_id=?
             AND type IN ('SYNTHESIS_SUBMITTED','SYNTHESIS_RUNTIME_COMPOSED')
             ORDER BY id DESC LIMIT 1",
                [task],
                |row| row.get(0),
            )
            .optional()?;
        let entries = args["not_verified"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default();
        let same = if let Some(raw) = raw {
            let saved: Value = serde_json::from_str(&raw)?;
            saved["text"].as_str() == Some(previous.as_str())
                && same_synthesis_items(&saved["not_verified"], entries)
                && same_synthesis_items(&saved["outcomes"], &outcomes)
        } else {
            // A legacy text-only record can acknowledge only that text.
            entries.is_empty() && outcomes.is_empty()
        };
        if !same {
            return refuse("synthesis_conflict");
        }
    } else {
        db.execute(
            "UPDATE runtime_tasks SET synthesis=? WHERE task_id=?",
            (&text, task),
        )?;
        event_tx(
            db,
            task,
            "SYNTHESIS_SUBMITTED",
            json!({"text":text,"not_verified":args["not_verified"],"outcomes":outcomes}),
        )?;
    }
    Ok(json!({"recorded":true,"state":"RECONCILING"}))
}
const MAX_MANIFEST_FILES: usize = 20_000;
/// Final text of a runtime-composed synthesis never exceeds this many bytes.
pub const SYNTHESIS_BYTE_LIMIT: usize = 48 * 1024;
/// Total characters of quoted execution summaries.
pub const SUMMARY_CHAR_LIMIT: usize = 1_600;
const BASELINE_PHASE: &str = "execution_baseline";
fn baseline_attempt(task: &str) -> String {
    format!("baseline:{task}")
}

/// Compare a fresh, complete Git checkout observation with the immutable first
/// execution baseline and the current verified completion. Replans and rework
/// cannot replace the baseline. This establishes no net change in the observed
/// Git HEAD, index and deliverable contents; it does not attribute any writes.
pub fn first_baseline_matches_verified_checkout(
    db: &Connection,
    task: &str,
    checkout_digest: &str,
) -> CoreResult<bool> {
    let (state, _) = domain::task_tx(db, task)?;
    if state != TaskState::Completed
        || checkout_digest.len() != 64
        || !checkout_digest.bytes().all(|byte| byte.is_ascii_hexdigit())
        || !crate::workspace::worktrees::receipt_matches(db, task, &Value::Null, true)?
    {
        return Ok(false);
    }
    let baseline: Option<(i64, String)> = db.query_row(
        "SELECT id,payload_json FROM runtime_events WHERE task_id=? AND type='EXECUTION_BASELINE'
         ORDER BY id LIMIT 1",
        [task], |r| Ok((r.get(0)?, r.get(1)?)),
    ).optional()?;
    let Some((first, raw)) = baseline else {
        return Ok(false);
    };
    let baseline: Value = serde_json::from_str(&raw)?;
    if baseline["kind"] != "observed"
        || baseline["revision_digest"] != checkout_digest
        || baseline["metadata_only"] != false
        || baseline["cap_reached"] != false
        || baseline["incomplete"] != false
        || baseline.get("checkout").is_some()
        || !baseline["head"].as_str().is_some_and(|head| {
            matches!(head.len(), 40 | 64) && head.bytes().all(|byte| byte.is_ascii_hexdigit())
        })
    {
        return Ok(false);
    }
    let last: Option<(i64, String, String)> = db.query_row(
        "SELECT id,type,payload_json FROM runtime_events WHERE task_id=?1
         AND type IN ('VERIFICATION_PASSED','VERIFICATION_FAILED','VERIFICATION_REVISED','VERIFICATION_REVISION_CHANGED')
         AND id > max(?2,coalesce((SELECT max(id) FROM runtime_events WHERE task_id=?1
            AND type IN ('TASK_REOPENED','PLAN_ACCEPTED','PLAN_AMENDED')),0))
         ORDER BY id DESC LIMIT 1",
        (task, first), |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    ).optional()?;
    let Some((passed, kind, raw)) = last else {
        return Ok(false);
    };
    let verification: Value = serde_json::from_str(&raw)?;
    // This compares the review checkout observation with the first baseline
    // solely to determine net Git changes.
    let observed = verification["observed_checkout_digest"]
        .as_str()
        .or(verification["checkout_digest"].as_str());
    if kind != "VERIFICATION_PASSED"
        || observed != Some(checkout_digest)
        || verification.get("checkout").is_some()
        || !super::completion::retained_verification_pass(db, task, passed, &verification)?
    {
        return Ok(false);
    }
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM runtime_events WHERE task_id=?1 AND id>?2
         AND type='TASK_STATE_CHANGED' AND json_extract(payload_json,'$.state')='COMPLETED')",
        (task, passed),
        |r| r.get(0),
    )?)
}

/// Retain the per-file content manifest observed with the execution baseline, so
/// the files changed by the work can later be listed. A project too large to keep
/// stores no manifest, and the fast path then stays with the coordinator.
pub fn record_baseline_manifest_tx(
    db: &Transaction<'_>,
    task: &str,
    project_digest: &str,
    manifest: &BTreeMap<String, String>,
) -> CoreResult<()> {
    let attempt = baseline_attempt(task);
    // The reference is the first baseline since the task was last reopened, so a
    // later baseline (after a resume or a replan) never replaces it.
    let first: Option<String> = db
        .query_row(
            "SELECT json_extract(payload_json,'$.revision_digest') FROM runtime_events WHERE task_id=? AND type='EXECUTION_BASELINE'
            AND id>coalesce((SELECT max(id) FROM runtime_events WHERE task_id=? AND type='TASK_REOPENED'),0)
            ORDER BY id LIMIT 1",
            (task, task),
            |r| r.get(0),
        )
        .optional()?
        .flatten();
    if first.as_deref() != Some(project_digest) {
        return Ok(());
    }
    db.execute(
        "DELETE FROM attempt_revisions WHERE attempt_id=? AND phase=?",
        (&attempt, BASELINE_PHASE),
    )?;
    if manifest.len() > MAX_MANIFEST_FILES {
        return Ok(());
    }
    db.execute(
        "INSERT INTO attempt_revisions(attempt_id,captured_at,phase,kind,dirty_digest,manifest_json) VALUES (?,?,?,'native',?,?)",
        (&attempt, crate::now(), BASELINE_PHASE, project_digest, serde_json::to_string(manifest)?),
    )?;
    Ok(())
}
/// How Git-ignored files compare with the execution baseline. They are not
/// deliverable content (build outputs, dependency folders, caches), so this never
/// decides whether the deliverable change set is complete; it only adds a note.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum IgnoredChange {
    Unchanged,
    Changed,
    Unobserved,
}
/// The deliverable files that differ from the execution baseline, and how the
/// ignored files compare.
struct ChangeSet {
    files: Vec<String>,
    ignored: IgnoredChange,
}
/// Files whose content differs from the first execution baseline since the task was
/// last reopened. None when that baseline metadata is missing or not that baseline.
fn changed_files(
    db: &Connection,
    task: &str,
    current: Option<&BTreeMap<String, String>>,
    current_ignored: Option<&str>,
) -> CoreResult<Option<ChangeSet>> {
    // No trustworthy manifest of the project now (incomplete or metadata-only
    // observation): the changed-file list cannot be built.
    let Some(current) = current else {
        return Ok(None);
    };
    let baseline: Option<String> = db
        .query_row(
            "SELECT payload_json FROM runtime_events WHERE task_id=? AND type='EXECUTION_BASELINE'
            AND id>coalesce((SELECT max(id) FROM runtime_events WHERE task_id=? AND type='TASK_REOPENED'),0)
            ORDER BY id LIMIT 1",
            (task, task),
            |r| r.get(0),
        )
        .optional()?;
    let Some(baseline) = baseline else {
        return Ok(None);
    };
    let baseline: Value = serde_json::from_str(&baseline)?;
    let Some(digest) = baseline["revision_digest"]
        .as_str()
        .filter(|_| baseline["kind"] == "observed")
    else {
        return Ok(None);
    };
    let stored: Option<(Option<String>, Option<String>)> = db
        .query_row(
            "SELECT dirty_digest,manifest_json FROM attempt_revisions WHERE attempt_id=? AND phase=? ORDER BY rowid DESC LIMIT 1",
            (baseline_attempt(task), BASELINE_PHASE),
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let Some((Some(stored_digest), Some(manifest))) = stored else {
        return Ok(None);
    };
    if stored_digest != digest {
        return Ok(None);
    }
    // Both manifests list every deliverable path (tracked and untracked, not ignored),
    // so their difference is the complete deliverable change set. Ignored files are
    // not deliverable: their metadata digest only says whether they changed. Writes
    // the task's own tools made under ignored paths are still listed by the packet
    // from their write receipts.
    let ignored = match (baseline["ignored_digest"].as_str(), current_ignored) {
        (Some(before), Some(now)) if before == now => IgnoredChange::Unchanged,
        (Some(_), Some(_)) => IgnoredChange::Changed,
        _ => IgnoredChange::Unobserved,
    };
    let before: BTreeMap<String, String> = serde_json::from_str(&manifest)?;
    let names: BTreeSet<&String> = before.keys().chain(current.keys()).collect();
    Ok(Some(ChangeSet {
        files: names
            .into_iter()
            .filter(|n| before.get(*n) != current.get(*n))
            .cloned()
            .collect(),
        ignored,
    }))
}
/// Changed files listed in a review brief; the rest are counted by folder.
pub const REVIEW_PACKET_FILES: usize = 200;
/// A review binds at most this many task files by their bytes; a larger change set
/// binds the whole checkout instead (the same bound as a check's work set).
pub const REVIEW_BINDING_FILES: usize = 20_000;

#[derive(Clone, Default)]
struct ChangeOrigin {
    node: Option<String>,
    assignment: Option<String>,
    scope: Option<String>,
    private: bool,
}

type HistoricalScopes = BTreeMap<String, (i64, String, String)>;

// A retry replaces runtime_nodes.assignment_ref, but the original channel and
// grants still belong to the old assignment. Index its creation once per review,
// never joining the full event stream to every command. Only additive amendments
// are safe here. A handoff or replacement can change the scope in place.
fn historical_execution_scopes(db: &Connection, task: &str) -> CoreResult<HistoricalScopes> {
    let mut statement = db.prepare(
        "WITH created AS (
           SELECT json_extract(payload_json,'$.assignment_ref') AS assignment, min(id) AS birth,
                  json_extract(payload_json,'$.revision') AS revision,
                  json_extract(payload_json,'$.node') AS node
           FROM runtime_events WHERE task_id=?1 AND actor='runtime' AND type='ASSIGNMENT_CREATED'
           GROUP BY assignment HAVING count(*)=1 AND typeof(assignment)='text'
         ), amended AS (
           SELECT json_extract(payload_json,'$.revision') AS revision, max(id) AS latest
           FROM runtime_events WHERE task_id=?1 AND actor='runtime' AND
             ((type='PLAN_AMENDED' AND
               (json_extract(payload_json,'$.nodes.changed') IS NOT '[]'
                OR json_extract(payload_json,'$.nodes.cancelled') IS NOT '[]'))
              OR (type='ASSIGNMENT_RETRIED' AND json_extract(payload_json,'$.handoff')=1))
           GROUP BY revision
         )
         SELECT c.assignment,c.birth,n.node_id,n.scope_json FROM created c
         JOIN runtime_nodes n ON n.task_id=?1 AND n.revision=c.revision AND n.node_id=c.node
         LEFT JOIN amended a ON a.revision=c.revision
         WHERE n.stage='execution' AND typeof(c.revision)='integer' AND typeof(c.node)='text'
           AND c.birth>coalesce(a.latest,0)",
    )?;
    let rows = statement.query_map([task], |row| {
        Ok((row.get(0)?, (row.get(1)?, row.get(2)?, row.get(3)?)))
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

// A checkout listing observes every concurrent writer. Restrict its evidence to
// the originating assignment, including any grants. Private checkouts and direct
// write receipts do not need this inference.
fn observation_scope(
    db: &Connection,
    task: &str,
    origin: &ChangeOrigin,
) -> CoreResult<Option<Vec<String>>> {
    if origin.private {
        return Ok(None);
    }
    let Some(scope) = &origin.scope else {
        return Ok(None);
    };
    let scopes = crate::scheduler::policy::effective_scope_tx(
        db,
        task,
        origin.assignment.as_deref(),
        scope,
    )?;
    Ok((!scopes.is_empty()
        && !scopes
            .iter()
            .any(|s| matches!(s.as_str(), "." | "**" | "**/*")))
    .then_some(scopes))
}

// A broad write allowance cannot identify the author of a shared checkout
// delta. Exclude concrete concurrent writes on this checkout only. A receipt
// from this task, an integration or another independent observation still
// contributes the same path through its own record.
fn concurrent_writes(
    db: &Connection,
    task: &str,
    start: i64,
    finish: i64,
    hashes: &BTreeMap<String, String>,
) -> CoreResult<BTreeSet<String>> {
    let mut statement = db.prepare(
        "SELECT e.type,e.payload_json
         FROM runtime_events e
         JOIN tasks t ON t.id=e.task_id LEFT JOIN task_workspaces w ON w.task_id=t.id
         WHERE e.id>?1 AND e.id<?2 AND e.task_id!=?3 AND e.actor='runtime'
           AND ((e.type IN ('NATIVE_PROJECT_WRITTEN','NATIVE_PROJECT_CHANGED')
             AND json_type(e.payload_json,'$.checkout') IS NULL
             AND coalesce(w.workspace_root,t.project_root)=?4)
           OR (e.type IN ('ASSIGNMENT_WORKTREE_INTEGRATED','ASSIGNMENT_WORKTREE_PARTIALLY_INTEGRATED')
             AND json_extract(e.payload_json,'$.ordinary_target')=?5))
         ORDER BY e.id",
    )?;
    let root = crate::scheduler::policy::root_tx(db, task)?;
    let mut rows = statement.query((start, finish, task, &root, crate::digest(root.as_bytes())))?;
    let mut foreign = BTreeSet::new();
    let mut record = |path: &str, hash: Option<&str>| {
        if hash.is_some_and(|h| {
            h.len() == 64
                && h.bytes().all(|b| b.is_ascii_hexdigit())
                && hashes.get(path).is_some_and(|current| current == h)
        }) {
            foreign.insert(path.to_owned());
        } else {
            foreign.remove(path);
        }
    };
    while let Some(row) = rows.next()? {
        let kind: String = row.get(0)?;
        let event: Value = serde_json::from_str(&row.get::<_, String>(1)?)?;
        if matches!(
            kind.as_str(),
            "NATIVE_PROJECT_WRITTEN" | "NATIVE_PROJECT_CHANGED"
        ) {
            if let Some(path) = event["path"].as_str() {
                record(path, event["sha256"].as_str());
            }
            continue;
        }
        // A private copy's receipt alone proves nothing about this checkout.
        // Only a completed transfer to this root can identify the writer.
        // A merge can include our own edits, and already-present paths were
        // never transferred. Ambiguous later records invalidate older proof.
        let direct = kind == "ASSIGNMENT_WORKTREE_INTEGRATED"
            && event["three_way"] == false
            && event["conflict_id"].is_null()
            && event.get("reconciled_intent").is_none();
        let present = event["already_present"].as_array().and_then(|paths| {
            paths
                .iter()
                .map(Value::as_str)
                .collect::<Option<BTreeSet<_>>>()
        });
        for path in event["paths"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
        {
            let transferred = direct && present.as_ref().is_some_and(|set| !set.contains(path));
            record(
                path,
                event["path_hashes"][path].as_str().filter(|_| transferred),
            );
        }
    }
    Ok(foreign)
}

#[derive(Default)]
struct ReviewObservations<'a> {
    hashes: Option<&'a BTreeMap<String, String>>,
    unresolved: BTreeSet<String>,
}

// A shared checkout listing can include a sibling's changes. A node reviewer
// has no manifest yet, so only discount out-of-scope paths with a direct write
// inside this observation. Use immutable channel bindings: a sibling can retry
// and lose its current runtime_nodes.assignment_ref before the next queue pass.
fn sibling_writes(
    db: &Connection,
    task: &str,
    producer: &str,
    start: i64,
    finish: i64,
) -> CoreResult<BTreeSet<String>> {
    let mut statement = db.prepare(
        "SELECT json_extract(e.payload_json,'$.path') AS path
         FROM runtime_events e LEFT JOIN trusted_channels c
           ON c.task_id=e.task_id AND c.channel_id=json_extract(e.payload_json,'$.channel_id')
         WHERE e.task_id=?1 AND e.id>?2 AND e.id<?3 AND e.actor='runtime'
           AND e.type IN ('NATIVE_PROJECT_WRITTEN','NATIVE_PROJECT_CHANGED')
           AND json_type(e.payload_json,'$.checkout') IS NULL
           AND json_type(e.payload_json,'$.path')='text'
         GROUP BY path
         HAVING count(DISTINCT c.assignment_id)=1 AND count(*)=sum(CASE WHEN
           c.role='worker' AND c.assignment_id!=?4 AND length(c.assignment_id)>0
           AND length(json_extract(e.payload_json,'$.sha256'))=64
           AND json_extract(e.payload_json,'$.sha256') NOT GLOB '*[^a-fA-F0-9]*'
           THEN 1 ELSE 0 END)",
    )?;
    let rows = statement.query_map((task, start, finish, producer), |row| row.get(0))?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// Whether the task recorded every path its own commands and writing turns changed,
/// and those paths with the plan node that changed them. A file a gateway tool
/// wrote has a write receipt; the host also lists the checkout's dirty paths around
/// each command (`NATIVE_COMMAND_FINISHED`, `changed_paths`) and around each turn of
/// a writing worker whose engine could change files without a receipt
/// (`NATIVE_WRITER_TURN_CHANGES`, `native_mutation`: an engine that writes inside
/// its own sandbox, or a native or external tool the runtime allowed in that turn).
/// A record counts from its start or finish after `since` (the execution baseline):
/// earlier changes are part of the baseline itself. `Err` names why attribution is
/// incomplete: a command or writing turn without a complete change record (an
/// earlier build, a recovered or unknown outcome, a failed or oversized listing),
/// or one started but never settled.
fn recorded_changes(
    db: &Connection,
    task: &str,
    since: Option<i64>,
    assignment: Option<&str>,
    mut review: Option<&mut ReviewObservations<'_>>,
    node_scope: Option<&[String]>,
) -> CoreResult<(BTreeMap<String, BTreeSet<String>>, Result<(), String>)> {
    let mut statement = db.prepare(
        "SELECT e.id,e.type,e.payload_json,coalesce(n.node_id,json_extract(returned.payload_json,'$.node')),
                coalesce(n.stage,CASE WHEN returned.id IS NOT NULL THEN 'execution' END),
                c.assignment_id,coalesce(n.scope_json,prior.scope_json)
         FROM runtime_events e
         LEFT JOIN trusted_channels c ON c.task_id=e.task_id AND c.channel_id=json_extract(e.payload_json,'$.channel_id')
         LEFT JOIN runtime_nodes n ON n.task_id=c.task_id AND n.assignment_ref=c.assignment_id
         LEFT JOIN runtime_events returned ON returned.task_id=e.task_id AND returned.type='REVIEW_EVIDENCE_RETURNED'
           AND returned.actor='runtime' AND json_extract(returned.payload_json,'$.previous_assignment')=c.assignment_id
         LEFT JOIN runtime_nodes prior ON prior.task_id=e.task_id
           AND prior.revision=json_extract(returned.payload_json,'$.revision')
           AND prior.node_id=json_extract(returned.payload_json,'$.node')
         WHERE e.task_id=?1 AND (?2 IS NULL OR c.assignment_id=?2 OR e.type='NATIVE_COMMAND_FINISHED') AND e.type IN ('NATIVE_COMMAND_STARTED','NATIVE_COMMAND_FINISHED',
           'NATIVE_WRITER_TURN_STARTED','NATIVE_WRITER_TURN_CHANGES','NATIVE_TURN_SETTLED') ORDER BY e.id",
    )?;
    let mut rows = statement.query((task, assignment))?;
    let since = since.unwrap_or(0);
    // A record's plan node comes from its start event, which names the channel.
    let mut started: BTreeMap<(bool, String), (i64, ChangeOrigin)> = BTreeMap::new();
    let mut historical = None;
    let mut restore_scope = |origin: &mut ChangeOrigin, start: i64| -> CoreResult<()> {
        let Some(assignment) = &origin.assignment else {
            return Ok(());
        };
        if historical.is_none() {
            historical = Some(historical_execution_scopes(db, task)?);
        }
        if let Some((_, node, scope)) = historical
            .as_ref()
            .and_then(|map| map.get(assignment))
            .filter(|(birth, _, _)| *birth < start)
        {
            origin.node = Some(node.clone());
            origin.scope = Some(scope.clone());
        }
        Ok(())
    };
    let mut finished: BTreeSet<(bool, String)> = BTreeSet::new();
    let mut paths: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut complete = Ok(());
    let mut fail = |id: i64, reason: &str| {
        if id > since && complete.is_ok() {
            complete = Err(reason.to_owned());
        }
    };
    while let Some(row) = rows.next()? {
        let id: i64 = row.get(0)?;
        let kind: String = row.get(1)?;
        let payload: Value = serde_json::from_str(&row.get::<_, String>(2)?)?;
        let mut origin = ChangeOrigin {
            node: row.get(3)?,
            assignment: row.get(5)?,
            scope: row.get(6)?,
            private: payload["checkout"]["id"].is_string(),
        };
        let stage: Option<String> = row.get(4)?;
        let (turn, reference, observation) = match kind.as_str() {
            "NATIVE_COMMAND_STARTED" | "NATIVE_WRITER_TURN_STARTED" => {
                let turn = kind == "NATIVE_WRITER_TURN_STARTED";
                let key = if turn {
                    &payload["turn"]
                } else {
                    &payload["ref"]
                };
                if let Some(reference) = key.as_str() {
                    if review.is_some() && !origin.private && origin.node.is_none() {
                        restore_scope(&mut origin, id)?;
                    }
                    started.insert((turn, reference.to_owned()), (id, origin));
                }
                continue;
            }
            // A turn of an execution worker settled by an earlier build, which kept
            // no record of whether its engine changed files.
            "NATIVE_TURN_SETTLED" => {
                if payload.get("writer").is_none() && stage.as_deref() == Some("execution") {
                    fail(id, "turn_without_change_record");
                }
                continue;
            }
            "NATIVE_WRITER_TURN_CHANGES" => (true, payload["turn"].as_str(), &payload),
            _ => (
                false,
                payload["receipt"]["tool_call_ref"].as_str(),
                &payload["receipt"]["observation"],
            ),
        };
        let reference = reference.map(|r| (turn, r.to_owned()));
        let (start, origin) = reference
            .as_ref()
            .and_then(|r| started.get(r))
            .cloned()
            .unwrap_or((id, origin));
        if assignment.is_some() && origin.assignment.as_deref() != assignment {
            continue;
        }
        if let Some(reference) = reference {
            finished.insert(reference);
        }
        // A writing turn whose engine could not change files without a receipt.
        if turn && observation["native_mutation"] == false {
            continue;
        }
        let changed = observation["changed_paths"].as_array();
        if observation["changed_paths_complete"] != true || changed.is_none() {
            let reason = observation["changed_paths_reason"]
                .as_str()
                .unwrap_or(if turn {
                    "turn_without_change_record"
                } else {
                    "command_without_change_record"
                });
            fail(id.max(start), reason);
            continue;
        }
        let Some(changed) = changed.filter(|paths| !paths.is_empty()) else {
            continue;
        };
        // Handoff and outcome evidence retain the full observation. A node
        // review must not claim a sibling's own writes as the producer's.
        let mut sibling = None;
        let scopes = if review.is_some() {
            observation_scope(db, task, &origin)?
        } else {
            None
        };
        let foreign = if let Some(hashes) = review
            .as_ref()
            .and_then(|r| r.hashes)
            .filter(|_| !origin.private && start < id)
        {
            concurrent_writes(db, task, start, id, hashes)?
        } else {
            BTreeSet::new()
        };
        for value in changed {
            let Some(path) = value.as_str() else {
                fail(id, "invalid_task_path");
                continue;
            };
            if crate::store::owner_file_leases::RelativePath::new(path).is_err() {
                fail(id, "invalid_task_path");
                continue;
            }
            if let (Some(producer), Some(scope)) = (assignment, node_scope) {
                if !origin.private
                    && start < id
                    && matches!(
                        observation["changed_paths_source"].as_str(),
                        Some("listing" | "listing_after_engine_exit" | "listing_recovered")
                    )
                    && !scope
                        .iter()
                        .any(|s| crate::scheduler::policy::scope_covers(s, path))
                {
                    if sibling.is_none() {
                        sibling = Some(sibling_writes(db, task, producer, start, id)?);
                    }
                    if sibling.as_ref().is_some_and(|paths| paths.contains(path)) {
                        continue;
                    }
                }
            }
            if scopes.as_ref().is_some_and(|scopes| {
                !scopes
                    .iter()
                    .any(|scope| crate::scheduler::policy::scope_covers(scope, path))
            }) {
                if !foreign.contains(path) {
                    if let Some(review) = review.as_mut() {
                        review.unresolved.insert(path.to_owned());
                    }
                }
                continue;
            }
            if scopes.is_none() && foreign.contains(path) {
                continue;
            }
            let entry = paths.entry(path.to_owned()).or_default();
            entry.extend(origin.node.clone());
        }
    }
    for ((turn, reference), (id, _)) in &started {
        if !finished.contains(&(*turn, reference.clone())) {
            fail(
                *id,
                if *turn {
                    "turn_unsettled"
                } else {
                    "command_unsettled"
                },
            );
        }
    }
    Ok((paths, complete))
}
fn review_baseline_event(db: &Connection, task: &str) -> CoreResult<Option<i64>> {
    Ok(db.query_row(
        "SELECT min(id) FROM runtime_events WHERE task_id=?1 AND type='EXECUTION_BASELINE'
         AND id>coalesce((SELECT max(id) FROM runtime_events WHERE task_id=?1 AND type='TASK_REOPENED'),0)",
        [task], |r| r.get(0))?)
}

pub(super) struct HandoffChanges {
    pub baseline: i64,
    pub changed: BTreeSet<String>,
    pub owned: BTreeSet<String>,
}

pub(super) fn handoff_changes(
    db: &Connection,
    task: &str,
    manifest: &BTreeMap<String, String>,
) -> CoreResult<Option<HandoffChanges>> {
    let Some(baseline) = review_baseline_event(db, task)? else {
        return Ok(None);
    };
    let Some(changes) = changed_files(db, task, Some(manifest), None)? else {
        return Ok(None);
    };
    let (observed, complete) = recorded_changes(db, task, Some(baseline), None, None, None)?;
    if complete.is_err() {
        return Ok(None);
    }
    let mut owned: BTreeSet<_> = observed.into_keys().collect();
    let mut writes = db.prepare(REVIEW_WRITES)?;
    for row in writes.query_map([task], |row| {
        Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
    })? {
        let (event, path) = row?;
        if event > baseline {
            owned.insert(path);
        }
    }
    Ok(Some(HandoffChanges {
        baseline,
        changed: changes.files.into_iter().collect(),
        owned,
    }))
}

const REVIEW_WRITES: &str = "WITH assignments AS (
            SELECT task_id,assignment_ref,node_id,revision FROM runtime_nodes WHERE task_id=?1
            UNION ALL
            SELECT task_id,json_extract(payload_json,'$.previous_assignment'),
                json_extract(payload_json,'$.node'),json_extract(payload_json,'$.revision')
            FROM runtime_events WHERE task_id=?1 AND type='REVIEW_EVIDENCE_RETURNED' AND actor='runtime'
         )
         SELECT e.id, json_extract(e.payload_json,'$.path'), coalesce(json_extract(e.payload_json,'$.operation'),'written'),
                json_extract(e.payload_json,'$.sha256'), n.node_id, n.revision
         FROM runtime_events e LEFT JOIN trusted_channels c ON c.task_id=e.task_id
           AND c.channel_id=json_extract(e.payload_json,'$.channel_id')
         LEFT JOIN assignments n ON n.task_id=c.task_id AND n.assignment_ref=c.assignment_id
         WHERE e.task_id=?1 AND e.type IN ('NATIVE_PROJECT_WRITTEN','NATIVE_PROJECT_CHANGED')
           AND length(json_extract(e.payload_json,'$.path'))>0
         UNION ALL
         SELECT e.id, p.value, 'modified', NULL, n.node_id, n.revision
         FROM runtime_events e JOIN json_each(e.payload_json,'$.paths') p
         JOIN assignments n ON n.task_id=e.task_id
           AND n.assignment_ref=json_extract(e.payload_json,'$.assignment_ref')
         WHERE e.task_id=?1 AND e.type='ASSIGNMENT_WORKTREE_INTEGRATED' AND p.type='text'
         ORDER BY 1";

/// Exact file paths whose effects the runtime observed for this assignment.
pub(crate) fn outcome_changes(
    db: &Connection,
    task: &str,
    assignment: &str,
) -> CoreResult<Option<Vec<String>>> {
    assignment_changes(db, task, assignment, None)
}

pub(super) fn node_review_changes(
    db: &Connection,
    task: &str,
    assignment: &str,
    scope: &str,
) -> CoreResult<Option<Vec<String>>> {
    let scopes = crate::scheduler::policy::effective_scope_tx(db, task, Some(assignment), scope)?;
    let bounded = !scopes.is_empty()
        && !scopes.iter().any(|s| {
            matches!(s.as_str(), "." | "**" | "**/*")
                || s.starts_with('/')
                || s.split('/').any(|p| p == "..")
        });
    assignment_changes(db, task, assignment, bounded.then_some(scopes.as_slice()))
}

fn assignment_changes(
    db: &Connection,
    task: &str,
    assignment: &str,
    node_scope: Option<&[String]>,
) -> CoreResult<Option<Vec<String>>> {
    let (observed, complete) =
        recorded_changes(db, task, None, Some(assignment), None, node_scope)?;
    if complete.is_err() {
        return Ok(None);
    }
    let mut paths: BTreeSet<_> = observed.into_keys().collect();
    let mut writes = db.prepare(
        "SELECT json_extract(e.payload_json,'$.path') FROM runtime_events e
         JOIN trusted_channels c ON c.task_id=e.task_id AND c.channel_id=json_extract(e.payload_json,'$.channel_id')
         WHERE e.task_id=?1 AND c.assignment_id=?2
           AND e.type IN ('NATIVE_PROJECT_WRITTEN','NATIVE_PROJECT_CHANGED')
           AND json_type(e.payload_json,'$.path')='text'
         UNION
         SELECT file.value FROM runtime_events e, json_each(e.payload_json,'$.paths') file
         WHERE e.task_id=?1 AND e.actor='runtime' AND e.type='ASSIGNMENT_WORKTREE_INTEGRATED'
           AND json_extract(e.payload_json,'$.assignment_ref')=?2 AND file.type='text'",
    )?;
    for path in writes.query_map((task, assignment), |row| row.get::<_, String>(0))? {
        paths.insert(path?);
    }
    if paths.len() > REVIEW_PACKET_FILES
        || paths
            .iter()
            .any(|path| crate::store::owner_file_leases::RelativePath::new(path).is_err())
    {
        return Ok(None);
    }
    Ok(Some(paths.into_iter().collect()))
}

fn review_attribution(
    db: &Connection,
    task: &str,
    baseline: Option<i64>,
    observations: &mut ReviewObservations<'_>,
) -> CoreResult<(BTreeMap<String, BTreeSet<String>>, Result<(), String>)> {
    let (paths, mut attribution) =
        recorded_changes(db, task, baseline, None, Some(observations), None)?;
    if attribution.is_ok()
        && db.query_row(
            "SELECT EXISTS(SELECT 1 FROM runtime_events WHERE task_id=? AND id>?
         AND type='RUNTIME_UNCERTAINTY_RECORDED')",
            (task, baseline.unwrap_or(0)),
            |row| row.get::<_, bool>(0),
        )?
    {
        attribution = Err("effects_unconfirmed".into());
    }
    Ok((paths, attribution))
}

fn review_binding(paths: impl IntoIterator<Item = String>) -> Result<BTreeSet<String>, String> {
    let mut bound = BTreeSet::new();
    for path in paths {
        if crate::store::owner_file_leases::RelativePath::new(&path).is_err() {
            return Err("invalid_task_path".into());
        }
        bound.insert(path);
        if bound.len() > REVIEW_BINDING_FILES {
            return Err("too_many_task_files".into());
        }
    }
    Ok(bound)
}

/// Derive the pre-claim lease from the same authoritative records as the packet.
/// Command paths are reserved even when they currently match the baseline.
pub(crate) fn review_lease_files(
    db: &Connection,
    task: &str,
) -> CoreResult<Option<BTreeSet<String>>> {
    if investigation_only(db, task)?
        || super::completion::historical_commands_need_review(db, task)?
        || plan::plan_in_force(db, task)?
            .is_some_and(|plan| plan.get("private_handoff_review").is_some())
    {
        return Ok(None);
    }
    let (commanded, attribution) = review_attribution(
        db,
        task,
        review_baseline_event(db, task)?,
        &mut ReviewObservations::default(),
    )?;
    if attribution.is_err() {
        return Ok(None);
    }
    recorded_review_paths(db, task, commanded.into_keys())
}

/// Even when attribution is incomplete and no exact lease is possible, the
/// packet still includes concrete writes from earlier revisions. This subset
/// can rule out a snapshot, never authorize one or grant a lease.
pub(crate) fn review_snapshot_candidates(
    db: &Connection,
    task: &str,
) -> CoreResult<Option<BTreeSet<String>>> {
    let (commanded, _) = review_attribution(
        db,
        task,
        review_baseline_event(db, task)?,
        &mut ReviewObservations::default(),
    )?;
    recorded_review_paths(db, task, commanded.into_keys())
}

fn recorded_review_paths(
    db: &Connection,
    task: &str,
    commanded: impl Iterator<Item = String>,
) -> CoreResult<Option<BTreeSet<String>>> {
    let paths = db
        .prepare(REVIEW_WRITES)?
        .query_map([task], |row| row.get::<_, String>(1))?
        .collect::<Result<Vec<_>, _>>()?;
    let dependencies = super::completion::review_dependencies(db, task)?;
    Ok(review_binding(paths.into_iter().chain(commanded).chain(dependencies)).ok())
}

/// The stored per-file manifest of the task's execution baseline, empty when none.
fn baseline_manifest(db: &Connection, task: &str) -> CoreResult<BTreeMap<String, String>> {
    let stored: Option<String> = db
        .query_row(
            "SELECT manifest_json FROM attempt_revisions WHERE attempt_id=? AND phase=? ORDER BY rowid DESC LIMIT 1",
            (baseline_attempt(task), BASELINE_PHASE),
            |r| r.get(0),
        )
        .optional()?;
    Ok(stored
        .map(|s| serde_json::from_str(&s))
        .transpose()?
        .unwrap_or_default())
}

/// The `scope` of a task-file review binding derived from the task's declared
/// execution scopes (`declared_scope_binding`). A binding without `scope` binds
/// exactly the task's attributed files.
pub const DECLARED_SCOPES: &str = "declared_scopes";

/// The canonical write scopes every execution node of the task declared, across
/// its plans. `None` when a node declared no scope, the whole project (`.`), an
/// absolute path or a path leaving the checkout, so no narrower set than the
/// whole checkout exists. Review bindings with incomplete attribution and the
/// scheduler's review hold both derive their narrowest set from it.
pub(crate) fn declared_execution_scopes(
    db: &Connection,
    task: &str,
) -> CoreResult<Option<BTreeSet<String>>> {
    let mut scopes = BTreeSet::new();
    let rows = db
        .prepare("SELECT scope_json,assignment_ref FROM runtime_nodes WHERE task_id=? AND stage='execution'")?
        .query_map([task], |row| Ok((row.get::<_, String>(0)?,row.get::<_, Option<String>>(1)?)))?
        .collect::<Result<Vec<_>, _>>()?;
    for (raw, assignment) in rows {
        let declared =
            crate::scheduler::policy::effective_scope_tx(db, task, assignment.as_deref(), &raw)?;
        if declared.is_empty() {
            return Ok(None);
        }
        for scope in declared {
            let scope = crate::scheduler::policy::canonical(&scope);
            if matches!(scope.as_str(), "." | "**" | "**/*")
                || scope.starts_with('/')
                || scope.split('/').any(|part| part == "..")
            {
                return Ok(None);
            }
            scopes.insert(scope);
        }
    }
    Ok((!scopes.is_empty()).then_some(scopes))
}

/// What a review binds when the task's own changes cannot be fully attributed (a
/// command or turn without a complete change record): the attributed files plus
/// every file under a write scope its execution nodes declared, as present now or
/// at the execution baseline. Files of other actors outside those scopes are not
/// what the verdict depends on, so a change to them no longer invalidates the
/// review; a change to any bound file still does. `None` (the whole checkout stays
/// bound) when there is no current manifest, when a node declared no scope or the
/// whole project, or when the set exceeds `REVIEW_BINDING_FILES`.
fn declared_scope_binding<'a>(
    db: &Connection,
    task: &str,
    attributed: impl Iterator<Item = &'a String>,
    current: Option<&BTreeMap<String, String>>,
    audit: bool,
) -> CoreResult<Option<(BTreeSet<String>, Vec<String>)>> {
    let Some(current) = current else {
        return Ok(None);
    };
    let Some(scopes) = declared_execution_scopes(db, task)? else {
        return Ok(None);
    };
    // Verdict submission and completion re-observe only the frozen path list.
    // An audit of a directory or pattern also covers newly added files, so
    // only existing literal files can safely use that list.
    if audit
        && scopes
            .iter()
            .any(|scope| scope.contains(['*', '?', '[']) || !current.contains_key(scope))
    {
        return Ok(None);
    }
    let before = baseline_manifest(db, task)?;
    let mut bound = BTreeSet::new();
    for path in attributed.cloned().chain(
        current
            .keys()
            .chain(before.keys())
            .filter(|path| {
                scopes
                    .iter()
                    .any(|scope| crate::scheduler::policy::scope_covers(scope, path))
            })
            .cloned(),
    ) {
        if crate::store::owner_file_leases::RelativePath::new(&path).is_err() {
            return Ok(None);
        }
        bound.insert(path);
        if bound.len() > REVIEW_BINDING_FILES {
            return Ok(None);
        }
    }
    if bound.is_empty() {
        return Ok(None);
    }
    Ok(Some((bound, scopes.into_iter().collect())))
}

#[test]
fn directory_audit_cannot_freeze_its_dispatch_inventory() -> CoreResult<()> {
    let db = Connection::open_in_memory()?;
    db.execute_batch(crate::store::schema::SQL)?;
    db.execute_batch(
        "INSERT INTO tasks VALUES ('t','/project','0');
         INSERT INTO runtime_tasks(task_id,state,revision,goal,created_at,updated_at)
           VALUES ('t','REVIEWING',1,'goal','0','0');
         INSERT INTO runtime_nodes VALUES
           ('t',1,'audit','worker-explorer','inspect','[]','[]','execution','completed','a','{}');",
    )?;
    let files = BTreeMap::from([("src/a.rs".to_owned(), crate::digest(b"original"))]);
    for (scope, kind) in [
        ("src", "checkout"),
        ("src/**", "checkout"),
        ("src/missing.rs", "checkout"),
        ("src/a.rs", "task_files"),
    ] {
        db.execute(
            "UPDATE runtime_nodes SET scope_json=? WHERE assignment_ref='a'",
            [json!([scope]).to_string()],
        )?;
        let packet = review_packet_tx(&db, "t", "_review_1", Some(&files), None, &files)?;
        assert_eq!(packet["review_binding"]["kind"], kind, "{scope}");
    }
    Ok(())
}

/// `read_report` characters per page.
const REPORT_PAGE_CHARS: i64 = crate::store::documents::REPORT_PAGE_CHARS as i64;
/// What a reviewer is handed besides its objective: the files the work under review
/// changed, the predecessor reports with their size, and its read scope.
///
/// The change list joins two runtime records: the difference between the per-file
/// manifest of the first execution baseline since the task was last reopened and
/// `current` (complete, including changes made by commands, when both manifests are
/// trustworthy), and the file writes and changes the task's sessions recorded across all
/// plans, including work preceding a recheck (`NATIVE_PROJECT_WRITTEN`, `NATIVE_PROJECT_CHANGED`), which also
/// name the plan node that made them. Git is not used: project files may be
/// untracked, or the project may have no repository. Without a usable manifest the
/// list is the recorded writes only and says so (`complete: false`).
///
/// A listed file is `required` (the review must read it) when this task wrote it:
/// a write receipt, or a path one of the task's commands changed while it ran
/// (`changed_paths` of `NATIVE_COMMAND_FINISHED`). Other changed files are listed
/// as context only: a shared checkout holds other actors' uncommitted work. When a
/// command since the baseline has no complete change record, attribution is
/// incomplete: the required set stays the task's recorded changes, other files stay
/// context, and the approval discloses the gap as an unverified limit. The packet's
/// `review_binding` names what the review binds: the task's own files
/// (`task_files`, their paths) or the whole checkout when attribution is uncertain
/// or there are too many paths. The host keeps it with the recorded packet, not in the
/// reviewer's brief.
/// The parallel slice a review node covers: `(index, size)` of its group at the
/// task's current revision (`review::slice_group`).
fn review_slice(db: &Connection, task: &str, node: &str) -> CoreResult<Option<(i64, i64)>> {
    let revision: i64 = db.query_row(
        "SELECT revision FROM runtime_tasks WHERE task_id=?",
        [task],
        |r| r.get(0),
    )?;
    Ok(super::review::slice_group(db, task, revision, node)?
        .map(|(_, index, size)| (index, size))
        .filter(|(index, size)| *size > 1 && (0..*size).contains(index)))
}
/// The parallel slice (of `size`) whose share a changed file is: a stable hash of
/// its path, independent of which slices already finished.
pub(crate) fn slice_share(path: &str, size: i64) -> i64 {
    let digest = crate::digest(path.as_bytes());
    i64::from_str_radix(&digest[..8], 16).unwrap_or(0) % size.max(1)
}
pub fn review_packet_tx(
    db: &Connection,
    task: &str,
    review_node: &str,
    current: Option<&BTreeMap<String, String>>,
    current_ignored: Option<&str>,
    content_hashes: &BTreeMap<String, String>,
) -> CoreResult<Value> {
    let baseline_event = review_baseline_event(db, task)?;
    let mut files: BTreeMap<String, (String, BTreeSet<String>)> = BTreeMap::new();
    let mut last_writes = BTreeMap::new();
    let manifest = changed_files(db, task, current, current_ignored)?;
    if let (Some(ChangeSet { files: changed, .. }), Some(current)) = (&manifest, current) {
        let before = baseline_manifest(db, task)?;
        for path in changed {
            let kind = match (before.contains_key(path), current.contains_key(path)) {
                (false, true) => "added",
                (true, false) => "deleted",
                _ => "modified",
            };
            files.insert(path.clone(), (kind.into(), BTreeSet::new()));
        }
    }
    // A reopened task can ask for fresh review of work from earlier plans.
    // Keep the latest concrete write per path alongside the current baseline delta.
    let mut statement = db.prepare(REVIEW_WRITES)?;
    let mut rows = statement.query([task])?;
    while let Some(row) = rows.next()? {
        let path: String = row.get(1)?;
        let operation: String = row.get(2)?;
        let sha256: Option<String> = row.get(3)?;
        let node: Option<String> = row.get(4)?;
        let revision: Option<i64> = row.get(5)?;
        let matches_current = sha256
            .as_ref()
            .zip(content_hashes.get(&path))
            .map(|(written, observed)| written == observed);
        let entry = files
            .entry(path.clone())
            .or_insert_with(|| (operation, BTreeSet::new()));
        if let Some(author) = &node {
            entry.1.insert(author.clone());
        }
        last_writes.insert(
            path,
            json!({"event_id":row.get::<_,i64>(0)?, "node":node,
            "revision":revision,"sha256":sha256,"matches_current":matches_current}),
        );
    }
    // Paths the task's own commands changed while they ran. With a complete
    // baseline comparison they only name the writer of a listed change (a path a
    // command touched and that now equals the baseline has nothing to review);
    // without one they are listed like recorded writes.
    let mut observations = ReviewObservations {
        hashes: Some(content_hashes),
        ..Default::default()
    };
    let (commanded, attribution) = review_attribution(db, task, baseline_event, &mut observations)?;
    for (path, nodes) in &commanded {
        let entry = match files.get_mut(path) {
            Some(entry) => entry,
            None if manifest.is_none() => files
                .entry(path.clone())
                .or_insert_with(|| ("modified".into(), BTreeSet::new())),
            None => continue,
        };
        entry.1.extend(nodes.iter().cloned());
    }
    let attributed = |path: &str| last_writes.contains_key(path) || commanded.contains_key(path);
    observations
        .unresolved
        .retain(|p| !attributed(p) && (manifest.is_none() || files.contains_key(p)));
    let attribution_complete = attribution.is_ok() && observations.unresolved.is_empty();
    // Only the task's own changes are required, whatever else is uncommitted in the
    // checkout. An incomplete record (a command or turn whose changes could not be
    // listed) never turns other actors' files into this task's review obligation:
    // they stay context, and the gap is disclosed as an unverified limit.
    let required = |path: &str| attributed(path);
    let dependencies = super::completion::review_dependencies(db, task)?;
    let audit = investigation_only(db, task)?;
    let binding_paths = || {
        last_writes
            .keys()
            .chain(commanded.keys())
            .chain(dependencies.iter())
    };
    let binding = if super::completion::historical_commands_need_review(db, task)? {
        json!({"kind":"checkout","reason":"effects_unconfirmed"})
    } else if audit || attribution.is_err() {
        let reason = attribution
            .as_ref()
            .err()
            .map(String::as_str)
            .unwrap_or("read_only_investigation");
        match declared_scope_binding(db, task, binding_paths(), current, audit)? {
            Some((paths, scopes)) => json!({"kind":"task_files","paths":paths,
                "scope":DECLARED_SCOPES,"scopes":scopes,"reason":reason}),
            None => json!({"kind":"checkout","reason":reason}),
        }
    } else {
        match review_binding(binding_paths().cloned()) {
            Ok(paths) => json!({"kind":"task_files","paths":paths}),
            Err(reason) => json!({"kind":"checkout","reason":reason}),
        }
    };
    // Drop unrelated manifest deltas before counting, slicing or asking the
    // host to reopen files. Even optional packet entries participate in its
    // metadata freshness check. Keep audit and incomplete-attribution context.
    if binding["kind"] == "task_files" {
        let bound: BTreeSet<_> = binding["paths"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect();
        files.retain(|path, _| bound.contains(path.as_str()));
    }
    let total = files.len();
    let mut ordered: Vec<_> = files.iter().collect();
    // Files an earlier completed review of this task already read at these exact
    // bytes. A change set larger than one packet is reviewed in slices: the follow-up
    // review lists the files not yet read first, so what an earlier slice could not
    // list is no longer beyond the list.
    let mut done: BTreeSet<&str> = BTreeSet::new();
    // A parallel coverage slice (`review::coverage_chunk_tx`) lists only its own
    // share of the required files not yet reviewed: the share is fixed by a stable
    // hash of the path, so the slices' lists are disjoint whichever finishes first.
    let slice = review_slice(db, task, review_node)?;
    if total > REVIEW_PACKET_FILES || slice.is_some() {
        for path in files.keys() {
            if let Some(sha) = content_hashes.get(path) {
                if super::completion::reviewed_before(db, task, "", path, sha, None)? {
                    done.insert(path.as_str());
                }
            }
        }
        // Keep the task's own changes in view when the baseline delta is large.
        ordered.sort_by_key(|(path, _)| {
            (
                !attributed(path),
                done.contains(path.as_str()),
                !last_writes.contains_key(*path),
            )
        });
    }
    let mut foreign = 0;
    if let Some((index, size)) = slice {
        let before = ordered.len();
        ordered.retain(|(path, _)| {
            !required(path) || done.contains(path.as_str()) || slice_share(path, size) == index
        });
        foreign = before - ordered.len();
    }
    let listed: Vec<Value> = ordered
        .iter()
        .copied()
        .take(REVIEW_PACKET_FILES)
        .map(|(path, (change, by))| {
            let mut file = json!({"path":path,"change":change,"by":by,"required":required(path)});
            file["provenance"] = json!(if last_writes.contains_key(path) {
                "write_receipt"
            } else if commanded.contains_key(path) {
                "observed_during_execution"
            } else if dependencies.contains(path) {
                "execution_input"
            } else {
                "scope_context"
            });
            // Bind the review obligation to the host's current manifest.  The
            // reviewer still has to read the bytes through the channel; this
            // value is only used by the runtime to reject stale/partial reads.
            if let Some(current_sha256) = content_hashes.get(path) {
                file["current_sha256"] = json!(current_sha256);
            }
            if let Some(last) = last_writes.get(path) {
                file["last_write"] = last.clone();
            }
            file
        })
        .collect();
    let mut folders: BTreeMap<String, usize> = BTreeMap::new();
    for (path, _) in ordered.iter().skip(REVIEW_PACKET_FILES) {
        let folder = path.rsplit_once('/').map_or(".", |(d, _)| d);
        *folders.entry(folder.to_owned()).or_default() += 1;
    }
    let complete = manifest.is_some();
    let required_total = files.keys().filter(|p| required(p)).count();
    let mut changed = json!({"files":listed,"total":total,"complete":complete,
        "required":required_total,"attribution_complete":attribution_complete,
        "source":if complete {"execution baseline manifest and recorded writes"} else {"recorded writes only"}});
    if !complete {
        changed["note"] = json!(if attribution_complete {
            "The folder could not be compared with the execution baseline, so only this task's recorded writes and the files its own commands changed are listed; inspect the predecessor reports for other changes."
        } else {
            "The folder could not be compared with the execution baseline, so files changed by commands are not listed; inspect the predecessor reports and the folder for them."
        });
    }
    if !observations.unresolved.is_empty() {
        changed["unresolved_observations"] = json!(observations.unresolved.len());
        changed["attribution"] = json!({"reason":"outside_assignment_scope",
            "note":"Shared checkout changes outside the originating assignment scopes have no confirmed author. Check predecessor reports for unexpected outputs. Their review remains unverified."});
    }
    if let Err(reason) = &attribution {
        changed["attribution"] = json!({"reason":reason,
            "note":"Some of this task's commands or turns have no complete record of the files they changed. Files with a write receipt or a recorded command change are required; other changed files are context only. Inspect them if the objective or predecessor reports point there."});
    }
    match manifest.as_ref().map(|m| m.ignored) {
        Some(IgnoredChange::Changed) => {
            changed["ignored_files"] = json!("Build outputs and other git-ignored files changed; they are not deliverable and are not listed.");
        }
        Some(IgnoredChange::Unobserved) => {
            changed["ignored_files"] = json!("Git-ignored files (build outputs and the like) could not be compared with the execution baseline; they are not deliverable and are not listed.");
        }
        _ => {}
    }
    if let Some((index, size)) = slice {
        changed["parallel_slice"] = json!({"slice":index + 1,"of":size,"other_slices_files":foreign,
            "note":"This review is one of several parallel slices; the required files not yet reviewed are shared out between them, and the other slices review the files not listed here. Review only the files listed here, then judge the work as a whole."});
    }
    if total > listed.len() + foreign {
        let unlisted_required = ordered
            .iter()
            .skip(REVIEW_PACKET_FILES)
            .filter(|(p, _)| required(p) && !done.contains(p.as_str()))
            .count();
        changed["more"] = json!({"count":total - listed.len() - foreign,"required":unlisted_required,
            "by_folder":folders.iter().map(|(f, n)| json!({"folder":f,"files":n})).collect::<Vec<_>>(),
            "how":"read these folders with project_read to see the rest"});
    }
    let boundary = json!({"baseline_event":baseline_event,
        "recorded_task_paths":last_writes.len(),
        "command_changed_paths":commanded.len(),
        "guidance":"Check required changes against the objective and predecessor reports. Read outstanding portions only. Skip files marked reviewed_before or current_read at the same bytes. A write_receipt records this task's write or integration. An observed_during_execution path is a candidate from a command or writing turn. Timing alone cannot establish authorship in a shared checkout. Distinguish unrelated edits from this task's effects, including edits to the same file. Other entries provide context only. A matching hash confirms the latest recorded bytes."});
    let reports = db
        .prepare(
            "SELECT n.node_id,n.role,json_extract(n.result_json,'$.report_ref'),
                (SELECT size_bytes FROM editions d WHERE d.report_id=json_extract(n.result_json,'$.report_ref') ORDER BY d.sequence DESC LIMIT 1),
                (SELECT substr(title,1,200) FROM editions d WHERE d.report_id=json_extract(n.result_json,'$.report_ref') ORDER BY d.sequence DESC LIMIT 1),
                json_extract(n.result_json,'$.report_structure.status')
             FROM runtime_nodes n JOIN runtime_tasks t USING(task_id)
             WHERE n.task_id=? AND n.revision=t.revision AND n.stage!='review' AND n.status='completed'
             AND json_type(n.result_json,'$.report_ref')='text' ORDER BY n.rowid",
        )?
        .query_map([task], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, Option<i64>>(3)?,
                r.get::<_, Option<String>>(4)?, r.get::<_, Option<String>>(5)?))
        })?
        .collect::<Result<Vec<_>, _>>()?
        .into_iter()
        .map(|(node, role, report, bytes, title, structure)| {
            let bytes = bytes.unwrap_or(0);
            let mut entry = json!({"report_id":report,"node":node,"role":role.trim_start_matches("worker-"),"title":title,"size_bytes":bytes,
                "pages_at_most":((bytes + REPORT_PAGE_CHARS - 1) / REPORT_PAGE_CHARS).max(1),"page_characters":REPORT_PAGE_CHARS});
            // A report accepted without its required sections is marked for the reviewer.
            if let Some(structure) = structure {
                entry["report_structure"] = json!(structure);
            }
            entry
        })
        .collect::<Vec<_>>();
    let scope: Option<String> = db
        .query_row(
            "SELECT n.scope_json FROM runtime_nodes n JOIN runtime_tasks t USING(task_id) WHERE n.task_id=? AND n.revision=t.revision AND n.node_id=?",
            (task, review_node),
            |r| r.get(0),
        )
        .optional()?;
    let scope: Vec<String> = scope
        .map(|s| serde_json::from_str(&s))
        .transpose()?
        .unwrap_or_default();
    // The read scope must cover what the review is required to read.
    let outside: Vec<&String> = files
        .keys()
        .filter(|p| required(p))
        .filter(|p| {
            !scope
                .iter()
                .any(|s| crate::scheduler::policy::overlaps(s, p))
        })
        .collect();
    let (_, revision) = super::domain::task_tx(db, task)?;
    let mut packet = json!({"changed_files":changed,"change_boundary":boundary,"predecessor_reports":reports,"read_scope":scope,
        "read_scope_covers_change":outside.is_empty(),"outside_read_scope":outside,"review_binding":binding,
        "goal":review_goal(db, task)?});
    super::node_review::annotate_packet(db, task, content_hashes, &mut packet)?;
    if let Some(accepted) = super::plan::plan_in_force(db, task)? {
        if let Some(retained) = accepted[super::plan::recovery_execution::KEY].as_object() {
            packet["retained_execution"] = json!(retained.iter().map(|(node, source)| {
                json!({"node":node,"plan_revision":source["revision"],"report_event":source["event"]})
            }).collect::<Vec<_>>());
            packet["retained_execution_guidance"] = json!("These execution reports were accepted on an earlier plan. Verify their material claims against the present project and goal before approval. Use an evidence finding for an unclear report, or a repair finding when the work needs to change. Current-plan verification still runs.");
        }
    }
    let previous: Option<(i64, String, String, Option<String>)> = db.query_row(
        "SELECT n.revision,n.node_id,n.result_json,n.assignment_ref FROM runtime_nodes n JOIN runtime_tasks t USING(task_id)
         WHERE n.task_id=? AND n.revision<=t.revision AND n.stage='review'
         AND n.status='completed' AND n.result_json IS NOT NULL
         AND NOT (n.revision=t.revision AND n.node_id=?)
         AND instr(n.node_id,'_plan_review_')!=1 AND instr(n.node_id,'_sprint_revision_review_')!=1
         ORDER BY n.revision DESC,n.rowid DESC LIMIT 1",
        (task, review_node),
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
    ).optional()?;
    if let Some((source_revision, source_review, previous, source_assignment)) = previous {
        let previous: Value = serde_json::from_str(&previous)?;
        let has_findings = previous["findings"]
            .as_array()
            .is_some_and(|items| !items.is_empty());
        let has_gaps = previous["not_covered"]
            .as_array()
            .is_some_and(|items| !items.is_empty());
        if previous["verdict"] != "APPROVE" && (has_findings || has_gaps) {
            let finding_routes = super::review::finding_routes(
                db,
                task,
                source_revision,
                revision,
                previous["findings"].as_array().map_or(&[], Vec::as_slice),
            )?;
            let scheduled_routes: Option<String> = db.query_row(
                "SELECT json_extract(payload_json,'$.finding_routes') FROM runtime_events
                 WHERE task_id=? AND type='REVIEW_CHANGES_REQUESTED'
                 AND json_extract(payload_json,'$.review')=? AND json_extract(payload_json,'$.revision')=?
                 ORDER BY id DESC LIMIT 1",
                (task, &source_review, source_revision),
                |r| r.get(0),
            ).optional()?.flatten();
            let scheduled_routes = scheduled_routes
                .as_deref()
                .map(serde_json::from_str::<Value>)
                .transpose()?;
            packet["previous_review"] = json!({
                "review_node":source_review,"revision":source_revision,
                "assignment_ref":source_assignment,
                "report_id":previous["report_ref"],
                "findings":previous["findings"],
                "finding_routes":finding_routes,
                "scheduled_routes":scheduled_routes,
                "not_covered":previous["not_covered"],
                "guidance":"Start with the repair reports, previous findings and outstanding coverage. Confirm the fixes and check required files without verified prior coverage at their current bytes (the rereview section lists them as the repair delta). Judge that delta independently against the original goal; files an earlier review covered at the same bytes are not reopened."
            });
        }
    }
    if !super::sprint_planning::is_plan_review(review_node) {
        let scopes = super::review::effective_repair_scopes(db, task, revision)?;
        let references =
            super::review::packet_finding_references(db, task, revision, &packet, &scopes)?;
        packet["evidence_finding_revision"] = json!(revision);
        packet["evidence_finding_targets"] = json!(super::review::evidence_finding_targets(
            db,
            task,
            revision,
            &scopes,
            &references,
            &packet,
        )?);
        packet["evidence_finding_guidance"] = json!("For type=evidence, choose a node in evidence_finding_targets, which maps each eligible execution node in this revision to its report. Describe unfinished goals in your report. If missing work prevents coverage, use INCOMPLETE with not_covered and its actual blocker and reason.");
        packet["finding_references"] = json!(references);
        packet["repair_scopes"] = json!(scopes);
    }
    if let Some(plan) = super::plan::plan_in_force(db, task)? {
        let mut decisions = super::plan::plan_competency_decisions(&plan);
        let mut repairs = db.prepare(
            "SELECT n.node_id, n.role, n.objective FROM runtime_nodes r
             JOIN runtime_tasks t ON t.task_id=r.task_id AND t.revision=r.revision
             JOIN json_each(r.dependencies_json) dep
             JOIN runtime_nodes n ON n.task_id=r.task_id AND n.revision=r.revision AND n.node_id=dep.value
             WHERE r.task_id=? AND r.node_id=? AND n.stage='execution'
             ORDER BY n.rowid",
        )?;
        let rows = repairs.query_map((task, review_node), |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })?;
        for row in rows {
            let (node, role, objective) = row?;
            if let Some(mut decision) = super::plan::competency_decision(&plan["routing"][&node]) {
                decision["node"] = json!(node);
                decision["role"] = json!(role);
                decision["objective_excerpt"] =
                    json!(objective.chars().take(500).collect::<String>());
                decisions.push(decision);
            }
        }
        if !decisions.is_empty() {
            packet["competency_decisions"] = json!(decisions);
            packet["competency_review_guidance"] = json!("Assess whether each specialist selection or base-only rationale fits its work. Use the relevant node, predecessor report and goal as context. Treat a material mismatch as a finding when it affected correctness, safety or evidence.");
        }
    }
    packet["review_strategy"]["path_risk"] = json!(crate::strategy::path_risk(
        files.keys().filter(|p| required(p)).map(String::as_str),
    )
    .name());
    let outstanding = super::completion::unaccepted_commands(db, task)?;
    if !outstanding.is_empty() {
        packet["outstanding_verification_commands"] = json!(outstanding);
    }
    Ok(packet)
}
/// Most characters of the goal and of each owner message in a review packet.
const GOAL_CHARS: usize = 12_000;
const OWNER_MESSAGE_CHARS: usize = 2_000;
const OWNER_MESSAGES: usize = 12;
/// What the review judges the work against: the task's original goal verbatim, the
/// owner's messages and answers since (newest last), and the plan's goal outcomes.
/// The review precedes final runtime checks. Only the runtime can certify them.
fn review_goal(db: &Connection, task: &str) -> CoreResult<Value> {
    let goal: String = db.query_row(
        "SELECT goal FROM runtime_tasks WHERE task_id=?",
        [task],
        |r| r.get(0),
    )?;
    let clip = |s: &str, n: usize| -> Value {
        let count = s.chars().count();
        if count <= n {
            json!({"text":s})
        } else {
            json!({"text":s.chars().take(n).collect::<String>(),"truncated":true,"characters":count,
                "source":"read_capsule constraints"})
        }
    };
    let mut messages = db
        .prepare(
            "SELECT * FROM (SELECT id,'steering',json_extract(payload_json,'$.text'),NULL FROM runtime_events
               WHERE task_id=?1 AND type='USER_STEERING' AND json_type(payload_json,'$.text')='text'
             UNION ALL SELECT e.id,'answer',q.answer_text,q.text FROM runtime_events e
               JOIN pending_questions q ON q.task_id=e.task_id AND q.id=json_extract(e.payload_json,'$.question_id')
               WHERE e.task_id=?1 AND e.type='USER_ANSWER_RECEIVED' AND q.answer_text IS NOT NULL)
             ORDER BY 1 DESC LIMIT ?2",
        )?
        .query_map((task, OWNER_MESSAGES as i64), |r| {
            Ok((
                r.get::<_, String>(1)?,
                r.get::<_, Option<String>>(2)?,
                r.get::<_, Option<String>>(3)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    messages.reverse();
    let messages: Vec<Value> = messages
        .into_iter()
        .filter_map(|(kind, text, question)| {
            let mut m = clip(&text?, OWNER_MESSAGE_CHARS);
            m["kind"] = json!(kind);
            if let Some(q) = question {
                m["question"] = json!(q.chars().take(500).collect::<String>());
            }
            Some(m)
        })
        .collect();
    let accepted = plan::plan_in_force(db, task)?.unwrap_or(Value::Null);
    let outcomes = plan::stored_outcomes(&accepted);
    // Project active bindings onto the IDs already visible in the packet.
    // Command arguments can contain private values. A binding proves no result.
    let checks = accepted["verification"].as_array();
    let scheduled: BTreeSet<_> = accepted[super::scope_reduction::CHECK_BINDINGS]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|binding| checks.is_some_and(|list| list.contains(&binding["argv"])))
        .flat_map(|binding| binding["outcomes"].as_array().into_iter().flatten())
        .filter_map(Value::as_str)
        .filter(|id| {
            outcomes
                .iter()
                .flatten()
                .any(|outcome| outcome["id"].as_str() == Some(*id))
        })
        .collect();
    let mut out = json!({"original":clip(&goal, GOAL_CHARS),"owner_messages":messages,
    "outcomes":outcomes,
    "guidance":concat!(
        "Judge each outcome against the original goal, later owner messages and the work you independently reviewed. ",
        "Final runtime verification follows approval. Outcome IDs linked to scheduled checks indicate planned coverage only. If the reviewed work meets the outcome and only final runtime checks remain, ",
        "report the work as delivered and describe the checks as pending. Never report a pending check as passed. ",
        "Missing implementation, required measurements or other missing evidence of delivery leave the outcome undelivered. ",
        "Keep deferred outcomes undelivered. Outcomes marked after_verification can remain pending while the runtime verifies the prepared work."
    )});
    if !scheduled.is_empty() {
        out["scheduled_check_outcome_ids"] = json!(scheduled);
    }
    let exclusions = super::scope_reduction::review_exclusions(db, task)?;
    if !exclusions.is_empty() {
        out["owner_scope_exclusions"] = json!(exclusions);
        out["scope_guidance"] = json!("Judge the current outcomes in light of the confirmed owner exclusions. Check every remaining required action against evidence of its actual result.");
    }
    if out["outcomes"].is_null() {
        out["outcomes_note"] = json!("This plan was accepted before plans named goal outcomes; judge against the original goal and the owner's messages.");
    }
    Ok(out)
}
/// Characters that are control or invisible formatting (Unicode Cc/Cf) but not
/// ordinary whitespace.
fn hidden_character(c: char) -> bool {
    (c.is_control() && !c.is_whitespace())
        || matches!(c, '\u{00AD}' | '\u{061C}' | '\u{180E}' | '\u{200B}'..='\u{200F}'
            | '\u{202A}'..='\u{202E}' | '\u{2060}'..='\u{2064}' | '\u{2066}'..='\u{206F}'
            | '\u{FEFF}' | '\u{FFF9}'..='\u{FFFB}' | '\u{E0001}' | '\u{E0020}'..='\u{E007F}')
}
fn escape_markdown(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if "\\`*_{}[]<>#|~&".contains(c) {
            out.push('\\');
        }
        out.push(c);
    }
    out
}
/// Whether the current revision's executed plan only investigated: every
/// execution node is a read-only role. Its result is findings, not the change a
/// task may ask for, so the coordinator (not the runtime) decides what follows
/// (owner store 2026-11-23: a task that had to agree and implement a change was
/// closed after its read-only inspection).
pub fn investigation_only(db: &rusqlite::Connection, task: &str) -> CoreResult<bool> {
    let roles = db
        .prepare(
            "SELECT n.role,n.stage,n.revision,n.node_id FROM runtime_nodes n JOIN runtime_tasks t USING(task_id)
             WHERE n.task_id=? AND n.revision=t.revision AND n.stage='execution'",
        )?
        .query_map([task], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?,
            r.get::<_, i64>(2)?, r.get::<_, String>(3)?)))?
        .collect::<Result<Vec<_>, _>>()?;
    if roles.is_empty() {
        return Ok(false);
    }
    for (role, stage, revision, node) in roles {
        if !crate::scheduler::policy::node_read_only(db, task, revision, &node, &role, &stage)? {
            return Ok(false);
        }
    }
    Ok(true)
}
/// Compose the final text without a coordinator turn on the clean first-review
/// path, record it and `SYNTHESIS_RUNTIME_COMPOSED`. Returns None, changing
/// nothing, whenever any condition of that path does not hold; the coordinator
/// then reconciles. `current` is the manifest of the project at this moment and
/// `current_ignored` its ignored-files digest.
pub fn compose_runtime_synthesis_tx(
    db: &Transaction<'_>,
    task: &str,
    current: Option<&BTreeMap<String, String>>,
    current_ignored: Option<&str>,
) -> CoreResult<Option<String>> {
    if domain::task_tx(db, task)?.0 != TaskState::Reconciling {
        return Ok(None);
    }
    if !super::sprint_planning::completion_ready(db, task)? {
        return Ok(None);
    }
    let (review_cycle, existing): (i64, Option<String>) = db.query_row(
        "SELECT review_cycle,synthesis FROM runtime_tasks WHERE task_id=?",
        [task],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    // A repair path, any replan, a waived or repeated review, or open owner input
    // keeps the coordinator.
    let blocked: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM runtime_events WHERE task_id=?
            AND (type IN ('REPLAN_REQUEST_ACCEPTED','RETURNED_TO_COORDINATOR','TASK_REOPENED',
                'VERIFICATION_REVISED','REVIEW_CHANGES_REQUESTED','REVIEW_NOT_REQUIRED',
                'REVIEW_LATE_FINDINGS')
              OR type='VERIFICATION_FAILED' AND NOT EXISTS(SELECT 1 FROM runtime_events h
                WHERE h.task_id=runtime_events.task_id AND h.type='VERIFICATION_HANDOFF_RECORDED'
                AND json_extract(h.payload_json,'$.verification_event')=runtime_events.id)))
         OR EXISTS(SELECT 1 FROM pending_questions WHERE task_id=? AND status='open')",
        (task, task),
        |r| r.get(0),
    )?;
    if existing.is_some()
        || blocked
        || review_cycle != 1
        || !super::steering::undelivered(db, task)?.is_empty()
        || !gaps(db, task)?.is_empty()
        || investigation_only(db, task)?
    {
        return Ok(None);
    }
    // The goal outcomes are done only on the approving reviewer's goal coverage;
    // anything less keeps the coordinator.
    let mut outcomes = Vec::new();
    if let Some(planned) = plan::task_outcomes(db, task)? {
        let review: Option<String> = db
            .query_row(
                "SELECT n.result_json FROM runtime_nodes n JOIN runtime_tasks t USING(task_id)
                 WHERE n.task_id=? AND n.revision=t.revision AND n.stage='review' AND n.status='completed'
                 ORDER BY n.rowid DESC LIMIT 1",
                [task],
                |r| r.get(0),
            )
            .optional()?
            .flatten();
        let review: Value = review
            .and_then(|r| serde_json::from_str(&r).ok())
            .unwrap_or(Value::Null);
        for outcome in planned {
            let delivered = review["goal_coverage"].as_array().is_some_and(|c| {
                c.iter()
                    .any(|g| g["id"] == outcome["id"] && g["delivered"] == true)
            });
            if review["verdict"] != "APPROVE" || !delivered {
                return Ok(None);
            }
            outcomes.push(json!({"id":outcome["id"],"status":"done",
                "evidence":review["report_ref"].as_str().unwrap_or("approving review")}));
        }
    }
    let rows = db
        .prepare(
            "SELECT n.result_json FROM runtime_nodes n JOIN runtime_tasks t USING(task_id)
        WHERE n.task_id=? AND n.revision=t.revision AND n.stage='execution' AND n.result_json IS NOT NULL ORDER BY n.rowid",
        )?
        .query_map([task], |r| r.get::<_, String>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    let mut summaries = Vec::new();
    let mut total = 0;
    for row in rows {
        let result: Value = serde_json::from_str(&row)?;
        let flat = result["summary"]
            .as_str()
            .map(|s| s.split_whitespace().collect::<Vec<_>>().join(" "))
            .unwrap_or_default();
        if flat.is_empty() || flat.chars().any(hidden_character) {
            return Ok(None);
        }
        total += flat.chars().count();
        summaries.push(escape_markdown(&flat));
    }
    if summaries.is_empty() || total > SUMMARY_CHAR_LIMIT {
        return Ok(None);
    }
    // Ignored files are not deliverable: whether they changed never keeps the
    // coordinator, and they are not listed as changed files.
    let Some(ChangeSet {
        files: mut changed, ..
    }) = changed_files(db, task, current, current_ignored)?
    else {
        return Ok(None);
    };
    let handoff: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM runtime_events WHERE task_id=? AND type='VERIFICATION_HANDOFF_RECORDED')",
        [task], |r| r.get(0),
    )?;
    if handoff {
        let files = super::completion::bound_files_tx(db, task)?;
        if files.is_empty() {
            return Ok(None);
        }
        changed.retain(|file| files.contains(file));
    }
    if changed.iter().any(|f| {
        f.contains('`')
            || f.chars()
                .any(|c| hidden_character(c) || matches!(c, '\n' | '\r' | '\u{2028}' | '\u{2029}'))
    }) {
        return Ok(None);
    }
    let mut text = String::new();
    for s in &summaries {
        text += &format!("- {s}\n");
    }
    if !changed.is_empty() {
        let files_label = if domain::task_language_tx(db, task)? == "ru" {
            "Изменённые файлы:"
        } else {
            "Changed files:"
        };
        text += &format!("\n{files_label}\n");
        for f in &changed {
            text += &format!("- `{f}`\n");
        }
    }
    let text = text.trim_end().to_owned();
    if text.len() > SYNTHESIS_BYTE_LIMIT {
        return Ok(None);
    }
    db.execute(
        "UPDATE runtime_tasks SET synthesis=? WHERE task_id=?",
        (&text, task),
    )?;
    event_tx(
        db,
        task,
        "SYNTHESIS_RUNTIME_COMPOSED",
        json!({"text":text,"source":"retained-worker-summaries","summaries":summaries.len(),"changed_files":changed.len(),
            "outcomes":if outcomes.is_empty() { Value::Null } else { json!(outcomes) }}),
    )?;
    Ok(Some(text))
}
pub fn direct_answer_allowed(db: &Connection, task: &str) -> CoreResult<bool> {
    Ok(answer_grounds(db, task)?.is_some())
}
pub(super) fn planless_read_only(db: &Connection, task: &str) -> CoreResult<bool> {
    Ok(db.query_row(
        "SELECT revision=0 AND plan_json IS NULL
         AND NOT EXISTS(SELECT 1 FROM runtime_nodes WHERE task_id=?1)
         AND NOT EXISTS(SELECT 1 FROM delegation_provisioning WHERE task_id=?1 AND role_id!='orchestrator')
         AND NOT EXISTS(SELECT 1 FROM runtime_events WHERE task_id=?1
            AND type IN ('PLAN_ACCEPTED','PLAN_AMENDED','ASSIGNMENT_CREATED','NATIVE_PROJECT_WRITTEN','NATIVE_PROJECT_CHANGED'))
         FROM runtime_tasks WHERE task_id=?1",
        [task], |r| r.get(0),
    )?)
}

/// Rework can clarify an earlier Direct answer. The owner reopen must retain the
/// exact closed answer and there must be no planned, delegated or attributed work.
pub(super) fn informational_grounds(
    db: &Connection,
    task: &str,
) -> CoreResult<Option<&'static str>> {
    if super::sprint_planning::enabled(db, task)?
        || super::automatic::enabled(db, task)?
        || !planless_read_only(db, task)?
    {
        return Ok(None);
    }
    let Some(rework) = crate::workspace::control::owner_rework_event(db, task)? else {
        return Ok(Some("informational"));
    };
    let exact: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM runtime_events r JOIN runtime_events a ON a.id=(
             SELECT max(p.id) FROM runtime_events p WHERE p.task_id=r.task_id AND p.id<r.id
             AND p.type IN ('ANSWER_SUBMITTED','SYNTHESIS_SUBMITTED','SYNTHESIS_RUNTIME_COMPOSED'))
         WHERE r.task_id=? AND r.id=? AND a.type='ANSWER_SUBMITTED'
         AND json_extract(r.payload_json,'$.previous')='COMPLETED'
         AND json_extract(r.payload_json,'$.revision')=0
         AND json_type(a.payload_json,'$.text')='text'
         AND json_extract(r.payload_json,'$.closed.synthesis')=json_extract(a.payload_json,'$.text'))",
        (task,rework), |r| r.get(0),
    )?;
    Ok(exact.then_some("informational_followup"))
}

/// Marker of a task that delivered an answer and stays open: `WAITING_USER` with this
/// blocker, nothing scheduled, until the owner writes again.
pub const ANSWERED: &str = "answer_delivered";
/// The runtime's record that an answer reached the owner and the task now waits for them.
pub const TASK_ANSWERED: &str = "TASK_ANSWERED";

/// Whether the task is in its open, idle answered state.
pub fn answered(db: &Connection, task: &str) -> CoreResult<bool> {
    Ok(db
        .query_row(
            "SELECT state='WAITING_USER' AND blocker=?2 FROM runtime_tasks WHERE task_id=?1",
            (task, ANSWERED),
            |r| r.get::<_, Option<bool>>(0),
        )?
        .unwrap_or(false))
}

/// An answer the task delivers without ending: the answer to a question that needed no
/// plan, the answer composed from an answer plan's findings, or the answer to a follow-up
/// of either. The task then waits for the owner instead of closing.
fn holds_open(grounds: Option<&str>) -> bool {
    matches!(
        grounds,
        Some(
            "informational"
                | "informational_followup"
                | "answer_plan"
                | "answer_plan_partial"
                | "answered_followup"
        )
    )
}

/// Include the unstarted work cancelled when a prerequisite failed.
fn answer_plan_missing_nodes(db: &Connection, task: &str) -> CoreResult<BTreeSet<String>> {
    let rows = db
        .prepare(
            "SELECT node_id FROM runtime_nodes WHERE task_id=?1 AND status IN ('failed','cancelled')
             AND stage='execution' AND revision=(SELECT revision FROM runtime_tasks WHERE task_id=?1)",
        )?
        .query_map([task], |r| r.get::<_, String>(0))?
        .collect::<Result<BTreeSet<_>, _>>()?;
    Ok(rows)
}

/// The coordinator may answer after an answer plan: every worker finished, nothing runs,
/// and either the findings just came back or the owner wrote after the last answer.
fn answer_plan_grounds(db: &Connection, task: &str) -> CoreResult<Option<&'static str>> {
    if super::sprint_planning::enabled(db, task)? || super::automatic::enabled(db, task)? {
        return Ok(None);
    }
    let (state, revision): (String, i64) = db.query_row(
        "SELECT state,revision FROM runtime_tasks WHERE task_id=?",
        [task],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    if state != "PLANNING" || revision == 0 || !plan::answer_plan(db, task)? {
        return Ok(None);
    }
    let settled: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM runtime_nodes WHERE task_id=?1 AND revision=?2 AND stage='execution')
         AND NOT EXISTS(SELECT 1 FROM runtime_nodes WHERE task_id=?1 AND revision=?2
           AND status!='completed' AND NOT (stage='execution' AND
             (status='failed' OR (status='cancelled' AND assignment_ref IS NULL))))
         AND NOT EXISTS(SELECT 1 FROM capacity_reservations
           WHERE task_id=?1 AND kind='worker' AND state!='released')",
        (task, revision),
        |r| r.get(0),
    )?;
    if !settled {
        return Ok(None);
    }
    let boundary: i64 = db.query_row(
        "SELECT coalesce(max(id),0) FROM runtime_events WHERE task_id=? AND type='PLAN_ACCEPTED'",
        [task],
        |r| r.get(0),
    )?;
    let answered: Option<i64> = db.query_row(
        "SELECT max(id) FROM runtime_events WHERE task_id=? AND type=? AND id>?",
        (task, TASK_ANSWERED, boundary),
        |r| r.get(0),
    )?;
    // A follow-up resets the investigation budget but can be answered from
    // the same reports, including the limits of an earlier partial answer.
    Ok(match answered {
        Some(answered) => db
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM runtime_events WHERE task_id=? AND type='USER_STEERING' AND id>?)",
                (task, answered),
                |r| r.get::<_, bool>(0),
            )?
            .then_some("answered_followup"),
        None if !answer_plan_missing_nodes(db, task)?.is_empty() => {
            let failed: bool = db.query_row(
                "SELECT EXISTS(SELECT 1 FROM runtime_nodes WHERE task_id=? AND revision=?
                 AND stage='execution' AND status='failed')",
                (task, revision),
                |r| r.get(0),
            )?;
            (failed && plan::answer_plans_since_owner_input(db, task)? >= plan::MAX_ANSWER_PLANS)
                .then_some("answer_plan_partial")
        }
        None => db
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM runtime_events WHERE task_id=? AND type=? AND id>?)",
                (task, plan::ANSWER_PLAN_FINISHED, boundary),
                |r| r.get::<_, bool>(0),
            )?
            .then_some("answer_plan"),
    })
}

/// Why a direct answer is allowed. Only a close decision or the runtime's
/// existing stop-release path allows the answer to leave goal outcomes unfinished.
pub fn answer_grounds(db: &Connection, task: &str) -> CoreResult<Option<&'static str>> {
    let allowed = |v: bool, why: &'static str| Ok(v.then_some(why));
    if let Some(grounds) = informational_grounds(db, task)? {
        return Ok(Some(grounds));
    }
    if let Some(grounds) = answer_plan_grounds(db, task)? {
        return Ok(Some(grounds));
    }
    if super::automatic::enabled(db, task)? || domain::owner_rework_needs_plan(db, task)? {
        return Ok(None);
    }
    let revision: i64 = db.query_row(
        "SELECT revision FROM runtime_tasks WHERE task_id=?",
        [task],
        |r| r.get(0),
    )?;
    if revision == 0 {
        return Ok(None);
    }
    let active:bool=db.query_row("SELECT EXISTS(SELECT 1 FROM runtime_nodes WHERE task_id=? AND status IN ('pending','running'))",[task],|r|r.get(0))?;
    if active {
        return Ok(None);
    }
    let boundary:i64=db.query_row("SELECT coalesce(max(id),0) FROM runtime_events WHERE task_id=?
        AND type IN ('PLAN_ACCEPTED','ASSIGNMENT_CREATED','REPLAN_REQUEST_ACCEPTED','VERIFICATION_REVISED')",[task],|r|r.get(0))?;
    // A runtime stop question releases the answer only by its structured Finish
    // selection (the option's recorded action at `selected_option_index`); the words of
    // a free-text answer, in any language, never do.
    let stopped_release:bool=db.query_row("SELECT EXISTS(SELECT 1 FROM runtime_events q JOIN pending_questions a
        ON a.task_id=q.task_id AND a.id=json_extract(q.payload_json,'$.question_id') AND a.status='answered'
        AND a.answer_source IN ('text','elicitation')
        JOIN runtime_events r ON r.task_id=q.task_id AND r.id>q.id AND r.type='USER_ANSWER_RECEIVED'
        AND json_extract(r.payload_json,'$.question_id')=a.id
        WHERE q.task_id=? AND q.type='USER_QUESTION_REQUESTED' AND q.id>? AND json_extract(q.payload_json,'$.revision')=?
        AND json_extract(q.payload_json,'$.runtime_stop')=1
        AND json_type(r.payload_json,'$.selected_option_index')='integer'
        AND json_extract(q.payload_json,'$.option_details['||json_extract(r.payload_json,'$.selected_option_index')||'].action')
            IN ('finish','close_as_is'))",
        (task,boundary,revision),|r|r.get(0))?;
    let release:bool=db.query_row("SELECT EXISTS(SELECT 1 FROM runtime_events q JOIN runtime_events a ON a.task_id=q.task_id
        AND a.type='USER_ANSWER_RECEIVED' AND json_extract(a.payload_json,'$.question_id')=json_extract(q.payload_json,'$.question_id')
        WHERE q.task_id=? AND q.type='USER_QUESTION_REQUESTED' AND q.id>? AND json_extract(q.payload_json,'$.revision')=?
        AND json_extract(q.payload_json,'$.after_verification')=1)",(task,boundary,revision),|r|r.get(0))?;
    let steered:bool=db.query_row("SELECT EXISTS(SELECT 1 FROM runtime_events v JOIN runtime_events s ON s.task_id=v.task_id AND s.id>v.id
        AND s.type='STEERING_APPLIED' AND json_type(s.payload_json,'$.channel_id') IS NULL
        WHERE v.task_id=? AND v.type='VERIFICATION_PASSED' AND v.id>?
        AND json_extract(v.payload_json,'$.revision')=? AND NOT EXISTS(SELECT 1 FROM runtime_events f
            WHERE f.task_id=v.task_id AND f.id>v.id AND f.type='VERIFICATION_FAILED'))",(task,boundary,revision),|r|r.get(0))?;
    if stopped_release || (release && owner_finish_answer(db, task, boundary)?.is_some()) {
        return allowed(true, "owner_closed");
    }
    if release {
        return allowed(true, "answered_after_verification");
    }
    allowed(steered, "steered")
}
pub(crate) fn close_choice(s: &str) -> bool {
    matches!(
        s,
        "close the task"
            | "close task"
            | "finish the task"
            | "finish task"
            | "close this task"
            | "finish this task"
            | "close as is"
            | "закрыть задачу"
            | "завершить задачу"
            | "закрыть как есть"
    )
}

fn close_as_is_choice(s: &str) -> bool {
    matches!(
        s,
        "close as is"
            | "close task as is"
            | "close the task as is"
            | "закрыть как есть"
            | "закрыть задачу как есть"
            | "не трогать статьи, закрыть задачу"
    )
}

pub(crate) fn close_normalized(text: &str) -> String {
    normalized(text.trim().trim_end_matches(['.', '!', '?']))
}

fn close_question(question: &str) -> bool {
    close_choice(question)
        || matches!(
            question,
            "should i close the task"
                | "should i finish the task"
                | "закрываем задачу"
                | "завершаем задачу"
        )
}

/// An ordinary answer after verification allows explanation, not skipping
/// independent review. Only an unambiguous owner choice to close qualifies.
fn owner_finish_answer(db: &Connection, task: &str, after: i64) -> CoreResult<Option<i64>> {
    owner_finish_decision(db, task, after, false)
}

fn owner_finish_decision(
    db: &Connection,
    task: &str,
    after: i64,
    already_submitted: bool,
) -> CoreResult<Option<i64>> {
    let row: Option<(i64, String, String, String)> = db.query_row(
        "SELECT e.id,q.payload_json,a.text,a.answer_text FROM runtime_events q
         JOIN pending_questions a ON a.task_id=q.task_id AND a.id=json_extract(q.payload_json,'$.question_id')
         JOIN runtime_events e ON e.task_id=q.task_id AND e.id>q.id
           AND e.type='USER_ANSWER_RECEIVED' AND e.actor='runtime'
           AND json_extract(e.payload_json,'$.question_id')=a.id
           AND json_extract(e.payload_json,'$.answer_source')=a.answer_source
         WHERE q.task_id=?1 AND q.type='USER_QUESTION_REQUESTED' AND q.id>?2
           AND q.actor='runtime'
           AND q.id=(SELECT max(id) FROM runtime_events WHERE task_id=?1 AND type='USER_QUESTION_REQUESTED')
           AND json_extract(q.payload_json,'$.after_verification')=1
           AND json_extract(q.payload_json,'$.revision')=(SELECT revision FROM runtime_tasks WHERE task_id=?1)
           AND json_extract(q.payload_json,'$.skill_proposal') IS NULL
           AND json_extract(q.payload_json,'$.batch_id') IS NULL
           AND a.status='answered' AND a.answer_source IN ('text','elicitation')
           AND NOT EXISTS(SELECT 1 FROM runtime_events newer WHERE newer.task_id=e.task_id AND newer.id>e.id
             AND (newer.type IN ('USER_STEERING','TASK_REOPENED',
               'PLAN_ACCEPTED','PLAN_AMENDED','VERIFICATION_REVISED','REPLAN_REQUEST_ACCEPTED','ASSIGNMENT_CREATED')
               OR (newer.type='ANSWER_SUBMITTED' AND NOT ?3)))",
        (task, after, already_submitted),
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
    ).optional()?;
    let Some((event, raw, question, saved_answer)) = row else {
        return Ok(None);
    };
    let saved: Value = serde_json::from_str(&raw)?;
    let norm = close_normalized;
    let short = |s: &str| matches!(s, "close" | "finish" | "закрыть" | "завершить");
    let question = norm(&question);
    let asks_to_close = close_question(&question);
    let options = saved["options"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(norm)
        .collect::<Vec<_>>();
    let answer_choice = norm(&saved_answer);
    let binary_confirmation = asks_to_close
        && (options == ["yes", "no"]
            || options == ["no", "yes"]
            || options == ["да", "нет"]
            || options == ["нет", "да"]);
    let explicit_confirmation = asks_to_close
        && matches!(
            answer_choice.as_str(),
            "да, закрыть" | "да закрыть" | "yes, close it"
        );
    let explicitly_chose_close = close_choice(&answer_choice)
        && (asks_to_close || options.contains(&answer_choice))
        || close_as_is_choice(&answer_choice) && options.contains(&answer_choice)
        || asks_to_close && short(&answer_choice)
        || binary_confirmation
            && matches!(answer_choice.as_str(), "yes" | "да")
            && options.contains(&answer_choice)
        || explicit_confirmation;
    Ok(explicitly_chose_close.then_some(event))
}

/// Close consent has already been resolved for this plan. This guards creation
/// of another close request without supplying an answer to a different form.
pub(super) fn close_decision_already_recorded(
    db: &Connection,
    task: &str,
    form: &super::waits::QuestionForm,
) -> CoreResult<bool> {
    let labels: Vec<_> = form
        .options
        .iter()
        .filter_map(super::waits::option_label)
        .map(close_normalized)
        .collect();
    let as_is = labels.iter().any(|label| close_as_is_choice(label));
    if !as_is
        && !close_question(&close_normalized(&form.question))
        && !labels.iter().any(|label| close_choice(label))
    {
        return Ok(false);
    }
    let Some(answer) = owner_finish_decision(db, task, 0, true)? else {
        return Ok(false);
    };
    // Permission to finish with incomplete checks is a distinct decision.
    Ok(!as_is || owner_close_as_is(db, task, answer)?)
}

/// Closing despite a failing recheck requires an explicitly offered as-is choice.
pub(super) fn owner_close_as_is(db: &Connection, task: &str, answer: i64) -> CoreResult<bool> {
    let row: Option<(String, String, String)> = db.query_row(
        "SELECT a.answer_text,q.payload_json,e.payload_json FROM runtime_events e JOIN pending_questions a
            ON a.task_id=e.task_id AND a.id=json_extract(e.payload_json,'$.question_id')
         JOIN runtime_events q ON q.task_id=e.task_id AND q.id<e.id
            AND q.type='USER_QUESTION_REQUESTED' AND json_extract(q.payload_json,'$.question_id')=a.id
         WHERE e.task_id=? AND e.id=? AND e.type='USER_ANSWER_RECEIVED'",
        (task, answer), |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    ).optional()?;
    let Some((answer, question, answer_event)) = row else {
        return Ok(false);
    };
    let question: Value = serde_json::from_str(&question)?;
    let answer_event: Value = serde_json::from_str(&answer_event)?;
    let answer = close_normalized(&answer);
    let typed_selection = (question["runtime_stop"] == true
        || question["owner_action"] == "close_as_is")
        && (answer_event["selected_option_index"]
            .as_u64()
            .and_then(|index| question["options"].as_array()?.get(index as usize))
            .and_then(|option| option["action"].as_str())
            .is_some_and(|action| action == "finish" || action == "close_as_is")
            || answer_event["selected_option_index"]
                .as_u64()
                .and_then(|index| question["option_details"].as_array()?.get(index as usize))
                .and_then(|option| option["action"].as_str())
                .is_some_and(|action| action == "finish" || action == "close_as_is"));
    Ok(typed_selection
        || close_as_is_choice(&answer)
            && question["options"].as_array().is_some_and(|options| {
                options
                    .iter()
                    .filter_map(Value::as_str)
                    .any(|s| close_normalized(s) == answer)
            }))
}

fn exact_reviewed_pass(db: &Connection, task: &str) -> CoreResult<Option<i64>> {
    let prior: Option<(i64, String, String, String)> = db
        .query_row(
            "SELECT id,type,actor,payload_json FROM runtime_events WHERE task_id=? AND type IN
         ('VERIFICATION_PASSED','VERIFICATION_FAILED','VERIFICATION_REVISED')
         AND id>coalesce((SELECT max(id) FROM runtime_events WHERE task_id=?
             AND type IN ('TASK_REOPENED','PLAN_ACCEPTED','PLAN_AMENDED')),0)
         ORDER BY id DESC LIMIT 1",
            (task, task),
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()?;
    let Some((pass, kind, actor, raw)) = prior else {
        return Ok(None);
    };
    if kind != "VERIFICATION_PASSED"
        || actor != "runtime"
        || !super::completion::retained_verification_pass(
            db,
            task,
            pass,
            &serde_json::from_str(&raw)?,
        )?
    {
        return Ok(None);
    }
    Ok(Some(pass))
}

/// The previous reviewed pass remains history. If the bound bytes changed,
/// authorize a new runtime verification, but do not renew the review binding.
fn fast_close_binding(
    db: &Connection,
    task: &str,
    evidence: &super::completion::EvidenceSnapshot,
    current: &str,
) -> CoreResult<Option<Value>> {
    let (review, reviewed) = super::completion::review_binding_tx(db, task)?;
    if evidence.metadata_only || evidence.incomplete || evidence.cap_reached {
        return Ok(None);
    }
    let Some(pass) = exact_reviewed_pass(db, task)? else {
        return Ok(None);
    };
    let Some(owner_answer) = owner_finish_answer(db, task, pass)? else {
        return Ok(None);
    };
    let independently_approved: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM runtime_events e JOIN runtime_nodes n ON n.task_id=e.task_id
         AND n.revision=(SELECT revision FROM runtime_tasks WHERE task_id=e.task_id)
         AND json_extract(n.result_json,'$.report_ref')=json_extract(e.payload_json,'$.result.report_ref')
         WHERE e.task_id=? AND e.id=? AND e.actor='runtime' AND e.type='WORKER_COMPLETED'
         AND n.stage='review' AND n.role='worker-code-reviewer' AND n.status='completed'
         AND json_extract(n.result_json,'$.verdict')='APPROVE'
         AND json_extract(e.payload_json,'$.result.verdict')='APPROVE'
         AND json_extract(e.payload_json,'$.result.review_digest')=?
         AND length(trim(n.assignment_ref))>0
         AND n.assignment_ref=json_extract(e.payload_json,'$.assignment_ref'))",
        (task, review, &reviewed), |r| r.get(0),
    )?;
    let raw: String = db.query_row(
        "SELECT payload_json FROM runtime_events WHERE task_id=? AND id=?",
        (task, pass),
        |r| r.get(0),
    )?;
    let prior: Value = serde_json::from_str(&raw)?;
    let checkout_changed = prior["observed_checkout_digest"]
        .as_str()
        .is_some_and(|prior| Some(prior) != evidence.project_digest.as_deref());
    let comparison_changed = prior["checks"]
        .as_array()
        .into_iter()
        .flatten()
        .any(|check| {
            check["comparison_inputs"].is_object()
                && !super::completion::reused_comparison(check, evidence, &[])
        });
    if current == reviewed && !checkout_changed && !comparison_changed {
        return Ok(None);
    }
    if !independently_approved {
        return refuse("answer_project_revision_changed");
    }
    let peer = super::peer_verification::outstanding(db, task)?;
    let (reused, invalidated): (Vec<_>, Vec<_>) = prior["checks"]
        .as_array()
        .into_iter()
        .flatten()
        .enumerate()
        .partition(|(_, check)| super::completion::reused_comparison(check, evidence, &peer));
    let references = |checks: &[(usize, &Value)]| {
        checks
            .iter()
            .map(|(_, check)| json!({"argv":check["argv"],"receipt_ref":check["receipt_ref"]}))
            .collect::<Vec<_>>()
    };
    let changed_paths = prior["reviewed_task_files"]
        .as_object()
        .into_iter()
        .chain(
            prior["checks"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|check| check["comparison_inputs"].as_object()),
        )
        .flatten()
        .filter_map(|(path, previous)| {
            let current = evidence
                .task_files
                .get(path)
                .filter(|s| !s.starts_with("meta:") && *s != "unobservable")?;
            (previous.as_str() != Some(current.as_str())).then_some(path)
        })
        .collect::<BTreeSet<_>>();
    Ok(Some(json!({
        "owner_answer_event": owner_answer,
        "previous_verification_event": pass,
        "invalidated_checks": references(&invalidated),
        "reused_checks": references(&reused),
        "reused_check_indices": reused.iter().map(|(index, _)| index).collect::<Vec<_>>(),
        "changed_paths": (!changed_paths.is_empty()).then_some(changed_paths),
        "revision_digest": current,
        "checkout_digest": evidence.project_digest
    })))
}

pub fn answer_gaps(
    db: &Connection,
    task: &str,
    evidence: Option<&super::completion::EvidenceSnapshot>,
) -> CoreResult<BTreeMap<String, String>> {
    let use_pass = match evidence {
        Some(evidence) if answer_grounds(db, task)? == Some("owner_closed") => {
            let current = super::completion::current_binding_digest(db, task, evidence)?;
            match fast_close_binding(db, task, evidence, &current) {
                Ok(binding) => binding.is_none(),
                Err(CoreError::Refused("completion_review_missing")) => true,
                Err(error) => return Err(error),
            }
        }
        _ => true,
    };
    gaps_with_reviewed_pass(db, task, use_pass)
}

pub fn submit_answer_tx(
    db: &Transaction<'_>,
    task: &str,
    actor: &str,
    key: &str,
    args: &Value,
    evidence: Option<&super::completion::EvidenceSnapshot>,
) -> CoreResult<Value> {
    request_tx(db, task, actor, key, "answer_submit", args, || {
        let (state, revision) = domain::task_tx(db, task)?;
        let grounds = answer_grounds(db, task)?;
        if state != TaskState::Planning || grounds.is_none() {
            return refuse("direct_answer_not_allowed");
        }
        // An answer without any plan is allowed only when the coordinator says
        // explicitly that the request is informational. Absence of a plan or of
        // writes is not that signal: a request to change something is planned.
        if matches!(
            grounds,
            Some("informational" | "informational_followup" | "answered_followup")
        ) && !(args["informational"] == json!(true)
            && args["informational_reason"]
                .as_str()
                .is_some_and(|reason| !reason.trim().is_empty()))
        {
            return refuse("direct_answer_informational_signal_required");
        }
        if holds_open(grounds) {
            // This turn cannot answer an owner message still awaiting its boundary.
            // Leave it pending for the next prompt. An input already handed to this
            // turn is confirmed separately when the engine settles.
            if !super::steering::pending(db, task)?.is_empty() {
                return Ok(json!({
                    "recorded":false,"state":state,"code":"completion_pending_input",
                    "message":"New owner input is pending. End this turn so the next prompt can carry it."
                }));
            }
            return hold_answer_tx(db, task, actor, args, grounds.unwrap(), revision);
        }
        let owner_closed = grounds == Some("owner_closed");
        let owner_finish = if owner_closed {
            owner_finish_answer(db, task, 0)?
        } else {
            None
        };
        let mut fast_close = None;
        if revision > 0 {
            match super::completion::review_binding_tx(db, task) {
                Ok((_, reviewed)) => {
                    let evidence =
                        evidence.ok_or(CoreError::Refused("project_revision_unavailable"))?;
                    let current = super::completion::current_binding_digest(db, task, evidence)?;
                    if owner_finish.is_some() {
                        fast_close = fast_close_binding(db, task, evidence, &current)?;
                    }
                    if current != reviewed && fast_close.is_none() {
                        return refuse("answer_project_revision_changed");
                    } else if owner_finish.is_some() && fast_close.is_none() {
                        if evidence.metadata_only || evidence.incomplete || evidence.cap_reached {
                            return refuse("project_revision_unavailable");
                        }
                        let pass = exact_reviewed_pass(db, task)?
                            .ok_or(CoreError::Refused("completion_verification_missing"))?;
                        if owner_finish_answer(db, task, pass)?.is_none() {
                            return refuse("completion_verification_missing");
                        }
                    }
                }
                // A stop release can explain unfinished work. A finish decision
                // after verification needs the exact independent approval.
                Err(CoreError::Refused("completion_review_missing")) if owner_finish.is_none() => {}
                Err(error) => return Err(error),
            }
        }
        // Planned work: the answer reports every goal outcome. Only the owner's own
        // decision about how the task ends lets an outcome stay not done, and the
        // runtime then discloses it below.
        let outcomes = final_outcomes(db, task, &args["outcomes"], owner_closed)?;
        super::outcome_readiness::require_provider_confirmation(
            db,
            task,
            if owner_closed { &outcomes } else { &[] },
        )?;
        let mut text = disclosed_with_reviewed_pass(
            db,
            task,
            args["text"]
                .as_str()
                .ok_or(CoreError::Refused("synthesis_text_required"))?,
            &args["not_verified"],
            fast_close.is_none(),
        )?;
        if let Some(close) = &fast_close {
            let paths = close["changed_paths"].as_array().map(|paths| {
                paths
                    .iter()
                    .map(Value::to_string)
                    .collect::<Vec<_>>()
                    .join(", ")
            });
            let pass = &close["previous_verification_event"];
            let check_list = |kind: &str| {
                close[kind]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|check| format!("- `{}` ({}).", check["argv"], check["receipt_ref"]))
                    .collect::<Vec<_>>()
                    .join("\n")
            };
            let checks = check_list("invalidated_checks");
            let reused = check_list("reused_checks");
            let disclosure = if domain::task_language_tx(db, task)? == "ru" {
                let paths = paths
                    .map(|p| format!("Файлы, изменения которых удалось установить: {p}."))
                    .unwrap_or_else(|| {
                        "Точные пути изменившихся файлов установить не удалось.".into()
                    });
                let mut detail = format!("Изменения после последнего независимого ревью не проходили независимое ревью. {paths}");
                if !checks.is_empty() {
                    detail.push_str(&format!("\n\nПроверки из результата {pass}, требующие повторного запуска\n\n{checks}"));
                }
                if !reused.is_empty() {
                    detail.push_str(&format!("\n\nПроверки из результата {pass} с неизменившимися входными файлами\n\n{reused}"));
                }
                detail
            } else {
                let paths = paths
                    .map(|p| format!("Files observed to have changed: {p}."))
                    .unwrap_or_else(|| "The exact changed paths could not be established.".into());
                let mut detail = format!("Changes since the last independent review were not independently reviewed. {paths}");
                if !checks.is_empty() {
                    detail.push_str(&format!("\n\nChecks from verification result {pass} that require a rerun\n\n{checks}"));
                }
                if !reused.is_empty() {
                    detail.push_str(&format!("\n\nChecks from verification result {pass} whose input files are unchanged\n\n{reused}"));
                }
                detail
            };
            text = format!("{}\n\n{disclosure}", text.trim_end());
        }
        let unmet: Vec<String> = outcomes
            .iter()
            .filter(|o| o["status"] != "done")
            .map(|o| {
                plan::task_outcomes(db, task)
                    .ok()
                    .flatten()
                    .and_then(|p| p.into_iter().find(|p| p["id"] == o["id"]))
                    .and_then(|p| p["statement"].as_str().map(str::to_owned))
                    .unwrap_or_else(|| o["id"].as_str().unwrap_or("").to_owned())
            })
            .collect();
        if !unmet.is_empty() {
            let heading = if domain::task_language_tx(db, task)? == "ru" {
                "Цель достигнута не полностью (решение владельца)"
            } else {
                "Goal not fully met (owner's decision)"
            };
            text = format!(
                "{}\n\n## {heading}\n\n{}",
                text.trim_end(),
                unmet
                    .iter()
                    .map(|s| format!("- {s}"))
                    .collect::<Vec<_>>()
                    .join("\n")
            );
        }
        db.execute(
            "UPDATE runtime_tasks SET synthesis=? WHERE task_id=?",
            (&text, task),
        )?;
        event_tx(
            db,
            task,
            "ANSWER_SUBMITTED",
            json!({"text":text,"not_verified":args["not_verified"],"actor":actor,
                "outcomes":if outcomes.is_empty() { Value::Null } else { json!(outcomes) },
                "strategy":(revision == 0).then(|| json!({"mode":crate::strategy::Mode::Direct.name(),"ground":grounds})),
                "owner_closed_as_is":owner_closed && !unmet.is_empty(),
                "owner_close":fast_close,"owner_finish_answer_event":owner_finish,"revision":revision,
                "owner_finish_checkout_digest":owner_finish.and_then(|_| evidence.and_then(|e| e.project_digest.as_deref()))}),
        )?;
        let target = if fast_close.is_some() {
            TaskState::Verifying
        } else {
            TaskState::AnswerReady
        };
        domain::state_tx(db, task, target, None)?;
        Ok(json!({"recorded":true,"state":target}))
    })
}
/// Deliver an answer and keep the task open. Nothing is closed, certified or scheduled:
/// the answer is recorded and shown in the conversation, and the task waits for the owner
/// (`WAITING_USER` with [`ANSWERED`]); their next message reopens the same task through
/// the ordinary steering path. All of it commits in one transaction.
fn hold_answer_tx(
    db: &Transaction<'_>,
    task: &str,
    actor: &str,
    args: &Value,
    grounds: &str,
    revision: i64,
) -> CoreResult<Value> {
    let missing = if matches!(grounds, "answer_plan_partial" | "answered_followup") {
        answer_plan_missing_nodes(db, task)?
    } else {
        BTreeSet::new()
    };
    let text = disclosed_with_gaps(
        db,
        task,
        args["text"]
            .as_str()
            .ok_or(CoreError::Refused("synthesis_text_required"))?,
        &args["not_verified"],
        true,
        missing,
    )?;
    db.execute(
        "UPDATE runtime_tasks SET synthesis=? WHERE task_id=?",
        (&text, task),
    )?;
    let deliverable = if revision > 0 { plan::ANSWER } else { "direct" };
    let submitted = event_tx(
        db,
        task,
        "ANSWER_SUBMITTED",
        json!({"text":text,"not_verified":args["not_verified"],"actor":actor,"outcomes":Value::Null,
            "strategy":(revision == 0).then(|| json!({"mode":crate::strategy::Mode::Direct.name(),"ground":grounds})),
            "held_open":true,"deliverable":deliverable,"revision":revision}),
    )?;
    let at = crate::now();
    let sessions = db
        .prepare("SELECT session_id FROM acp_host_sessions WHERE task_id=?")?
        .query_map([task], |r| r.get::<_, String>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    for session in sessions {
        let mut seq: i64 = db.query_row(
            "SELECT coalesce(max(seq),-1)+1 FROM (
                SELECT seq FROM host_transcript WHERE session_id=? UNION ALL
                SELECT seq FROM host_updates WHERE session_id=?)",
            (&session, &session),
            |r| r.get(0),
        )?;
        let message = format!("answer:{session}:{seq}");
        let chars: Vec<char> = text.chars().collect();
        for part in chars.chunks(16_000) {
            db.execute(
                "INSERT INTO host_transcript(session_id,seq,kind,text,message_id,created_at) VALUES (?,?,'agent_message',?,?,?)",
                (&session, seq, part.iter().collect::<String>(), &message, &at),
            )?;
            seq += 1;
        }
    }
    event_tx(
        db,
        task,
        TASK_ANSWERED,
        json!({"revision":revision,"answer_event":submitted,"deliverable":deliverable,"ground":grounds}),
    )?;
    domain::state_tx(db, task, TaskState::WaitingUser, Some(ANSWERED))?;
    Ok(json!({"recorded":true,"state":TaskState::WaitingUser,"answered":true}))
}
pub fn submit_verification_tx(
    db: &Transaction<'_>,
    task: &str,
    actor: &str,
    key: &str,
    args: &Value,
) -> CoreResult<Value> {
    request_tx(db, task, actor, key, "verification_submit", args, || {
        // An empty procedure only when the owner accepted every command of the plan as
        // not verified (checked below).
        let empty = args["verification"]
            .as_array()
            .is_some_and(|a| a.is_empty());
        let commands = if empty {
            Vec::new()
        } else {
            plan::verification(&args["verification"])?
        };
        let (state, revision) = domain::task_tx(db, task)?;
        let last:Option<(String,String)>=db.query_row("SELECT type,payload_json FROM runtime_events WHERE task_id=?
            AND type IN ('VERIFICATION_PASSED','VERIFICATION_FAILED','PLAN_ACCEPTED','VERIFICATION_ENVIRONMENT_WAIT') ORDER BY id DESC LIMIT 1",
            [task],|r|Ok((r.get(0)?,r.get(1)?))).optional()?;
        // A verification its environment kept failing, after the owner answered the
        // runtime's question about it, is repaired the same way: the coordinator may
        // change the procedure. That command never failed on the work, so leaving it out
        // is not a dropped failed check (an accepted one stays a disclosed limit).
        let last = last.map(|(kind, raw)| {
            let asked = kind == "VERIFICATION_ENVIRONMENT_WAIT"
                && serde_json::from_str::<Value>(&raw)
                    .is_ok_and(|w| w["owner_question"].is_string());
            if asked {
                (
                    "VERIFICATION_FAILED".to_owned(),
                    json!({"unresolved_commands":[]}).to_string(),
                )
            } else {
                (kind, raw)
            }
        });
        let Some((kind, raw)) = last else {
            return refuse("verification_repair_not_expected");
        };
        let ready:bool=db.query_row("SELECT EXISTS(SELECT 1 FROM runtime_nodes WHERE task_id=? AND revision=?)
            AND NOT EXISTS(SELECT 1 FROM runtime_nodes WHERE task_id=? AND revision=? AND status!='completed')",
            (task,revision,task,revision),|r|r.get(0))?;
        if state != TaskState::Planning || kind != "VERIFICATION_FAILED" || !ready {
            return refuse("verification_repair_not_expected");
        }
        if super::scope_reduction::current(db, task)?.is_some() {
            return refuse("scope_reduction_plan_required");
        }
        if super::automatic::consultation(db, task, revision)?.is_some() {
            return refuse("automatic_consultation_plan_required");
        }
        super::automatic::require_failed_checks(db, task, &args["verification"])?;
        if super::peer_verification::outstanding(db, task)?
            .iter()
            .any(|argv| {
                !args["verification"]
                    .as_array()
                    .is_some_and(|commands| commands.contains(argv))
            })
        {
            return refuse("automatic_required_check_missing");
        }
        if empty {
            return accept_all_unverified_tx(db, task, revision);
        }
        let failed: Value = serde_json::from_str(&raw)?;
        // The identical procedure may be resubmitted once with nothing changed (one
        // rerun of a possibly flaky check). Again, with still nothing changed since (no
        // project write, no worker or outside command that could have changed the
        // environment, no owner input, no new plan), it would only repeat the same
        // failure: refused. The runtime's own rerun of an environmental outcome never
        // comes through here.
        let current: Value = db
            .query_row(
                "SELECT plan_json FROM runtime_tasks WHERE task_id=?",
                [task],
                |r| r.get::<_, String>(0),
            )
            .ok()
            .and_then(|p| serde_json::from_str::<Value>(&p).ok())
            .map(|p| p["verification"].clone())
            .unwrap_or(Value::Null);
        if args["verification"] == current {
            let repeated: i64 = db.query_row(
                "SELECT count(*) FROM runtime_events WHERE task_id=?1 AND type='VERIFICATION_REVISED'
                 AND json_extract(payload_json,'$.verification')=json(?2)
                 AND id>coalesce((SELECT max(id) FROM runtime_events WHERE task_id=?1 AND (type IN
                   ('NATIVE_PROJECT_WRITTEN','NATIVE_PROJECT_CHANGED','NATIVE_OUTSIDE_SETTLED','NATIVE_WRITER_TURN_CHANGES',
                    'USER_STEERING','USER_ANSWER_RECEIVED','OWNER_ACTION_RESOLVED','TASK_REOPENED','PLAN_ACCEPTED')
                   OR type='NATIVE_COMMAND_STARTED' AND json_extract(payload_json,'$.channel_id') IS NOT NULL)),0)",
                (task, current.to_string()),
                |r| r.get(0),
            )?;
            if repeated >= 1 {
                return refuse("verification_unchanged");
            }
        }
        let raw: String = db.query_row(
            "SELECT plan_json FROM runtime_tasks WHERE task_id=?",
            [task],
            |r| r.get(0),
        )?;
        let mut plan: Value = serde_json::from_str(&raw)?;
        // A failed check that is absent from the new list was dropped or replaced,
        // whatever the list length. It stays an open obligation until the exact
        // command passes or the owner answers a task-global question.
        let mut dropped = vec![];
        for argv in super::completion::unresolved_commands(&failed, &plan["verification"]) {
            if !args["verification"].as_array().unwrap().contains(&argv) && !dropped.contains(&argv)
            {
                dropped.push(argv);
            }
        }
        // A trivial command that did not already belong to the plan cannot stand in
        // for a failed check: it would pass without checking anything.
        if !dropped.is_empty() {
            let known = plan["verification"].as_array().cloned().unwrap_or_default();
            let entries: Vec<_> = commands
                .iter()
                .enumerate()
                .filter(|(_, argv)| {
                    !known.contains(&json!(argv)) && super::completion::trivial_command(argv)
                })
                .map(|(index, _)| (index, "verification_trivial_replacement"))
                .collect();
            if !entries.is_empty() {
                return Err(CoreError::VerificationEntries {
                    code: "verification_trivial_replacement",
                    entries,
                });
            }
        }
        plan["verification"] = args["verification"].clone();
        super::scope_reduction::prune_bindings(&mut plan);
        db.execute(
            "UPDATE runtime_tasks SET plan_json=? WHERE task_id=?",
            (plan.to_string(), task),
        )?;
        event_tx(
            db,
            task,
            "VERIFICATION_REVISED",
            json!({"verification":commands,"dropped_failed":dropped}),
        )?;
        domain::state_tx(db, task, TaskState::Verifying, None)?;
        Ok(json!({"recorded":true,"state":"VERIFYING"}))
    })
}
/// Every verification command of the plan was accepted by the owner as not verified
/// (`automatic::owner_accepted_commands`, an explicit owner decision after the
/// runtime's loop question): the plan keeps no command, nothing is run and nothing
/// is recorded as passed (no `VERIFICATION_PASSED`). `VERIFICATION_REVISED` names the
/// accepted commands (`accepted_unverified`) and the task reconciles; completion
/// still requires the approving review's unchanged binding, and the accepted limits
/// are gaps the final result must list under Not verified.
fn accept_all_unverified_tx(db: &Transaction<'_>, task: &str, revision: i64) -> CoreResult<Value> {
    let raw: String = db.query_row(
        "SELECT plan_json FROM runtime_tasks WHERE task_id=?",
        [task],
        |r| r.get(0),
    )?;
    let mut plan: Value = serde_json::from_str(&raw)?;
    let ordered_stage: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM runtime_events WHERE task_id=? AND type='OUTCOMES_AWAITING_VERIFICATION'
          AND json_extract(payload_json,'$.revision')=?)",
        (task, revision), |row| row.get(0),
    )?;
    if ordered_stage
        || !plan::after_verification(&plan).is_empty()
        || plan::verified_outcomes_pending(db, task)?
    {
        return refuse("verification_required");
    }
    let current = plan["verification"].as_array().cloned().unwrap_or_default();
    let accepted = super::automatic::owner_accepted_commands(db, task)?;
    if current.is_empty() || current.iter().any(|argv| !accepted.contains(argv)) {
        return refuse("verification_required");
    }
    plan["verification"] = json!([]);
    super::scope_reduction::prune_bindings(&mut plan);
    db.execute(
        "UPDATE runtime_tasks SET plan_json=? WHERE task_id=?",
        (plan.to_string(), task),
    )?;
    event_tx(
        db,
        task,
        "VERIFICATION_REVISED",
        json!({"verification":[],"dropped_failed":[],"accepted_unverified":current,"revision":revision}),
    )?;
    domain::state_tx(db, task, TaskState::Verifying, None)?;
    domain::state_tx(db, task, TaskState::Reconciling, None)?;
    Ok(json!({"recorded":true,"state":"RECONCILING","accepted_unverified":current}))
}
/// An owner-released answer cannot certify unfinished work. Keep the answer,
/// but fail explicitly on the same work-certification gaps as the retained runtime.
pub fn close_answer_tx(
    db: &Transaction<'_>,
    task: &str,
    evidence: &super::completion::EvidenceSnapshot,
) -> CoreResult<()> {
    let (state, revision) = domain::task_tx(db, task)?;
    if state != TaskState::AnswerReady {
        return refuse("answer_not_expected");
    }
    let owner_finish: bool = db.query_row(
        "SELECT coalesce((SELECT json_type(payload_json,'$.owner_finish_answer_event')='integer'
         AND json_extract(payload_json,'$.revision')=?2 FROM runtime_events
         WHERE task_id=?1 AND type='ANSWER_SUBMITTED' ORDER BY id DESC LIMIT 1),0)",
        (task, revision),
        |r| r.get(0),
    )?;
    let binding: Option<(i64, Option<String>)> = db
        .query_row(
            "SELECT id,json_extract(payload_json,'$.owner_finish_checkout_digest') FROM runtime_events
         WHERE task_id=?1 AND type='ANSWER_SUBMITTED' ORDER BY id DESC LIMIT 1",
            [task],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let expected = binding.as_ref().and_then(|(_, digest)| digest.as_deref());
    let outcome = if owner_finish
        && (evidence.metadata_only || evidence.incomplete || evidence.cap_reached)
    {
        refuse("project_revision_unavailable")
    } else if owner_finish && expected.is_some() && expected != evidence.project_digest.as_deref() {
        Err(CoreError::CompletionRevisionDrift(json!({
            "comparison":"answer_binding_vs_completion_snapshot","scope":"checkout",
            "expected_digest":expected,"observed_digest":evidence.project_digest,
            "binding_event":binding.as_ref().map(|(event, _)| event),"inputs":null
        })))
    } else {
        super::completion::complete_tx(db, task, evidence)
    };
    match outcome {
        Ok(()) => Ok(()),
        Err(CoreError::Refused(
            gap @ ("sprint_plan_completion_required" | "outcome_provider_unconfirmed"),
        )) => {
            event_tx(
                db,
                task,
                "ANSWER_NOT_CERTIFIED",
                json!({"revision":revision,"reason":gap}),
            )?;
            db.execute(
                "UPDATE runtime_tasks SET synthesis=NULL WHERE task_id=?",
                [task],
            )?;
            domain::state_tx(db, task, TaskState::Planning, None)
        }
        Err(error)
            if owner_finish
                && matches!(
                    error.code(),
                    "completion_project_revision_changed" | "project_revision_unavailable"
                ) =>
        {
            record_answer_revision_refusal(db, task, revision, &error)?;
            db.execute(
                "UPDATE runtime_tasks SET synthesis=NULL WHERE task_id=?",
                [task],
            )?;
            domain::state_tx(db, task, TaskState::Planning, None)
        }
        Err(error)
            if [
                "completion_nodes_incomplete",
                "completion_artifact_changed_or_missing",
                "completion_review_missing",
                "completion_verification_missing",
                "completion_project_revision_changed",
                "completion_dropped_failed_check",
            ]
            .contains(&error.code()) =>
        {
            let gap = error.code();
            record_answer_revision_refusal(db, task, revision, &error)?;
            domain::state_tx(
                db,
                task,
                TaskState::Failed,
                Some(&format!("answer_not_certified:{gap}")),
            )
        }
        Err(error) => Err(error),
    }
}
fn record_answer_revision_refusal(
    db: &Transaction<'_>,
    task: &str,
    revision: i64,
    error: &CoreError,
) -> CoreResult<()> {
    let mut payload = json!({"revision":revision,"reason":error.code()});
    if let CoreError::CompletionRevisionDrift(drift) = error {
        payload["completion_drift"] = drift.clone();
    }
    event_tx(db, task, "ANSWER_NOT_CERTIFIED", payload)?;
    Ok(())
}

/// Completion still validates the reports, process waits, review and latest
/// runtime verification. Disclosing a gap never converts a failure to a pass.
pub fn disclosed_gap(db: &Connection, task: &str, check: &Value) -> CoreResult<bool> {
    let name = check["name"]
        .as_str()
        .ok_or(CoreError::Refused("invalid_worker_check"))?;
    if !gaps(db, task)?.contains_key(&normalized(name)) {
        return Ok(true);
    }
    let raw: Option<String> = db
        .query_row(
            "SELECT payload_json FROM runtime_events WHERE task_id=?
        AND type IN ('ANSWER_SUBMITTED','SYNTHESIS_SUBMITTED') ORDER BY id DESC LIMIT 1",
            [task],
            |r| r.get(0),
        )
        .optional()?;
    let v: Value = raw
        .map(|s| serde_json::from_str(&s))
        .transpose()?
        .unwrap_or(Value::Null);
    Ok(v["not_verified"].as_array().is_some_and(|a| {
        a.iter().any(|g| {
            g["item"]
                .as_str()
                .is_some_and(|s| normalized(s) == normalized(name))
                && g["blocker"].as_str().is_some_and(|s| !s.trim().is_empty())
        })
    }))
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::{lifecycle, store::Store};
    fn store() -> (std::path::PathBuf, Store) {
        let root = std::env::temp_dir().join(format!("reconciliation-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&root).unwrap();
        let key = crate::ProjectKey::new(&root, crate::StoreChannel::Dev).unwrap();
        (
            root.clone(),
            Store::open(key, crate::OpenMode::Initialize).unwrap(),
        )
    }

    #[test]
    fn review_goal_distinguishes_scheduled_checks_from_missing_delivery() {
        let (root, store) = store();
        lifecycle::TaskMachine::new(&store)
            .create("t", "Review the change and publish after verification", "o")
            .unwrap();
        store
            .write(|db| {
                let plan = json!({
                    "tasks":[{"id":"build","delivers":["change","measurement"]}],
                    "outcomes":[
                        {"id":"change","statement":"Reviewed change with runtime checks"},
                        {"id":"measurement","statement":"Report actual latency"},
                        {"id":"publish","statement":"Publish","deferred":"Wait for checks","after_verification":true}
                    ],
                    "verification":[["cargo","test","private-argument"],["cargo","check"]],
                    "verification_requires_outcomes":["change"],
                    "verification_outcomes_by_command":[
                        {"argv":["cargo","test","private-argument"],"outcomes":["change"]},
                        {"argv":["cargo","check"],"outcomes":["change"]},
                        {"argv":["retired"],"outcomes":["measurement"]}
                    ]
                });
                db.execute(
                    "UPDATE runtime_tasks SET plan_json=?,revision=1,state='REVIEWING' WHERE task_id='t'",
                    [plan.to_string()],
                )?;
                let mut review = json!({"verdict":"APPROVE","goal_coverage":[
                    {"id":"change","delivered":true},
                    {"id":"measurement","delivered":true},
                    {"id":"publish","delivered":false}
                ]});
                let decide = |result: &Value| {
                    lifecycle::review::approval_outcomes(db, "t", 1, &plan, result, false)
                };
                let (missing, deferred) = decide(&review)?;
                assert!(missing.is_empty());
                assert_eq!(deferred[0]["id"], "publish");
                review["goal_coverage"][1]["delivered"] = json!(false);
                assert_eq!(decide(&review)?.0[0]["id"], "measurement");
                let goal = review_goal(db, "t")?;
                let guidance = goal["guidance"].as_str().unwrap();
                assert!(guidance.contains("after_verification"));
                assert!(guidance.contains("pending") && guidance.contains("measurements"));
                assert_eq!(goal["scheduled_check_outcome_ids"], json!(["change"]));
                assert!(!goal.to_string().contains("private-argument"));
                assert!(!goal.to_string().contains("argv"));
                Ok(())
            })
            .unwrap();
        drop(store);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_planless_direct_answer_needs_the_explicit_informational_signal() {
        let (root, store) = store();
        lifecycle::TaskMachine::new(&store)
            .create("t", "Fix the login bug", "o")
            .unwrap();
        store.write(|db| {
            db.execute("UPDATE runtime_tasks SET state='PLANNING' WHERE task_id='t'", [])?;
            for args in [
                json!({"text":"Done"}),
                json!({"text":"Done","informational":false,"informational_reason":"x"}),
                json!({"text":"Done","informational":true}),
                json!({"text":"Done","informational":true,"informational_reason":"  "}),
            ] {
                let error = submit_answer_tx(db, "t", "coordinator", "k", &args, None).unwrap_err();
                assert_eq!(error.code(), "direct_answer_informational_signal_required");
                assert_eq!(domain::task_tx(db, "t")?.0, TaskState::Planning);
            }
            let ok = submit_answer_tx(db, "t", "coordinator", "ok",
                &json!({"text":"It is explained","informational":true,"informational_reason":"asks what the module does"}), None)?;
            // A direct answer is delivered and the task stays open for the owner.
            assert_eq!(ok["state"], "WAITING_USER");
            assert!(answered(db, "t")?);
            Ok(())
        }).unwrap();
        drop(store);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn direct_followup_binds_exactly_to_completed_planless_answer() {
        let (root, store) = store();
        lifecycle::TaskMachine::new(&store)
            .create("t", "Compare the existing options", "o")
            .unwrap();
        store.write(|db| {
            db.execute("UPDATE runtime_tasks SET state='PLANNING' WHERE task_id='t'", [])?;
            // An earlier build closed a direct answer; its closed answer is what a rework binds to.
            db.execute("UPDATE runtime_tasks SET state='ANSWER_READY',synthesis='Original comparison' WHERE task_id='t'", [])?;
            lifecycle::event_tx(db, "t", "ANSWER_SUBMITTED", json!({"text":"Original comparison","outcomes":null}))?;
            super::super::completion::complete_tx(db, "t", &Default::default())?;
            let reopen = domain::owner_rework_tx(db, "t", json!({}))?;
            domain::state_tx(db, "t", TaskState::Planning, None)?;
            assert_eq!(informational_grounds(db, "t")?, Some("informational_followup"));

            db.execute("UPDATE runtime_events SET payload_json=json_set(payload_json,'$.closed.synthesis','Mismatched') WHERE id=?",
                [reopen])?;
            assert_eq!(informational_grounds(db, "t")?, None);
            db.execute("UPDATE runtime_events SET payload_json=json_set(payload_json,'$.closed.synthesis','Original comparison') WHERE id=?",
                [reopen])?;

            submit_answer_tx(db, "t", "coordinator", "followup", &json!({"text":"Clarified comparison","informational":true,"informational_reason":"asks only to clarify"}), None)?;
            assert_eq!(domain::task_tx(db, "t")?.0, TaskState::WaitingUser);
            assert!(answered(db, "t")?);
            assert_eq!(db.query_row("SELECT count(*) FROM runtime_nodes WHERE task_id='t'", [], |r| r.get::<_, i64>(0))?, 0);
            Ok(())
        }).unwrap();
        drop(store);
        std::fs::remove_dir_all(root).unwrap();
    }

    fn manifest(entries: &[(&str, &str)]) -> BTreeMap<String, String> {
        entries
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }
    /// A baseline as an earlier build stored it when only the ignored listing failed:
    /// `incomplete` and no ignored digest, with the deliverable manifest retained.
    fn with_baseline(baseline: Value, ignored_case: impl FnOnce(&Store)) {
        let (root, store) = store();
        lifecycle::TaskMachine::new(&store)
            .create("t", "g", "o")
            .unwrap();
        store
            .write(|db| {
                db.execute("UPDATE runtime_tasks SET state='REVIEWING',revision=1 WHERE task_id='t'", [])?;
                lifecycle::event_tx(db, "t", "EXECUTION_BASELINE", baseline)?;
                db.execute("INSERT INTO runtime_nodes VALUES ('t',1,'audit','worker-explorer','Inspect','[]','[\"**\"]','execution','completed','a',NULL)", [])?;
                record_baseline_manifest_tx(db, "t", "d0", &manifest(&[("a.txt", "1"), ("b.txt", "2")]))?;
                db.execute("INSERT INTO runtime_nodes VALUES ('t',1,'_review_1','worker-code-reviewer','Review','[]','[\"**\"]','review','running','rv',NULL)", [])?;
                Ok(())
            })
            .unwrap();
        ignored_case(&store);
        drop(store);
        std::fs::remove_dir_all(root).unwrap();
    }
    fn packet(store: &Store, ignored: Option<&str>) -> Value {
        let current = manifest(&[("a.txt", "9"), ("b.txt", "2")]);
        store
            .read(|db| review_packet_tx(db, "t", "_review_1", Some(&current), ignored, &current))
            .unwrap()
    }
    #[test]
    fn ignored_changes_never_make_the_deliverable_change_set_incomplete() {
        with_baseline(
            json!({"kind":"observed","revision_digest":"d0","ignored_digest":"i0","revision":1}),
            |store| {
                let same = packet(store, Some("i0"));
                assert_eq!(same["changed_files"]["complete"], true);
                assert!(same["changed_files"]["ignored_files"].is_null());
                for ignored in [Some("i1"), None] {
                    let p = packet(store, ignored);
                    let files = &p["changed_files"];
                    assert_eq!(files["complete"], true, "{ignored:?}");
                    assert_eq!(files["total"], 1);
                    assert_eq!(files["files"][0]["path"], "a.txt");
                    assert!(files["note"].is_null());
                    assert!(files["ignored_files"]
                        .as_str()
                        .unwrap()
                        .contains("not deliverable and are not listed"));
                }
                let changed = packet(store, Some("i1"));
                assert!(changed["changed_files"]["ignored_files"]
                    .as_str()
                    .unwrap()
                    .starts_with("Build outputs and other git-ignored files changed"));
            },
        );
    }
    #[test]
    fn a_stored_baseline_incomplete_only_for_ignored_files_gives_a_complete_change_set() {
        with_baseline(
            json!({"kind":"observed","revision_digest":"d0","ignored_digest":null,
                "metadata_only":false,"cap_reached":false,"incomplete":true,"revision":1}),
            |store| {
                let p = packet(store, Some("i0"));
                assert_eq!(p["changed_files"]["complete"], true);
                assert_eq!(p["changed_files"]["files"][0]["path"], "a.txt");
                assert_eq!(p["changed_files"]["total"], 1);
            },
        );
        // Without a retained manifest (what such a baseline usually left behind) the
        // list stays the recorded writes only, and says so.
        with_baseline(
            json!({"kind":"observed","revision_digest":"d0","ignored_digest":null,"incomplete":true,"revision":1}),
            |store| {
                store
                    .write(|db| Ok(db.execute("DELETE FROM attempt_revisions", [])?))
                    .unwrap();
                let p = packet(store, Some("i0"));
                assert_eq!(p["changed_files"]["complete"], false);
                assert!(p["changed_files"]["note"].is_string());
            },
        );
    }
}

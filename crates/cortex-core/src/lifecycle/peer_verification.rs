//! Runtime-owned transfer of a failed shared check to a peer that independently
//! planned the same command. Command responsibility does not establish cause.
use super::{completion::EvidenceSnapshot, event_tx};
use crate::CoreResult;
use rusqlite::{Connection, Transaction};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};

pub const RECEIVED: &str = "VERIFICATION_HANDOFF_RECEIVED";

fn witness(db: &Connection, task: &str, check: &Value) -> CoreResult<Option<Value>> {
    let mut stmt = db.prepare(
        "SELECT result_json FROM runtime_requests WHERE task_id=? AND actor='native-verifier-witness'
         AND operation='verification_witness' AND json_extract(result_json,'$.receipt_ref')=? LIMIT 2",
    )?;
    let rows = stmt
        .query_map((task, check["receipt_ref"].as_str()), |r| {
            r.get::<_, String>(0)
        })?
        .collect::<Result<Vec<_>, _>>()?;
    let [raw] = rows.as_slice() else {
        return Ok(None);
    };
    let record: Value = serde_json::from_str(raw)?;
    Ok((record["branch"]
        .as_str()
        .is_some_and(|s| s.starts_with("refs/heads/"))
        && record["cwd"].is_string()
        && record["checkout_digest"].as_str().is_some_and(valid_hash))
    .then_some(record))
}

fn valid_hash(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Accept only one exact native output receipt, with a fully captured outcome.
fn strict_receipt(db: &Connection, task: &str, check: &Value) -> CoreResult<Option<Value>> {
    let Some(reference) = check["receipt_ref"].as_str().filter(|r| !r.is_empty()) else {
        return Ok(None);
    };
    let mut stmt = db.prepare(
        "SELECT result_json FROM runtime_requests WHERE task_id=? AND actor='native-verifier-output'
         AND operation='native_command_output' AND json_extract(result_json,'$.tool_call_ref')=? LIMIT 2",
    )?;
    let rows = stmt
        .query_map((task, reference), |r| r.get::<_, String>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    let [raw] = rows.as_slice() else {
        return Ok(None);
    };
    let raw: Value = serde_json::from_str(raw)?;
    let observed = &raw["observation"];
    let valid = check["complete"] == true
        && check["failure"].is_null()
        && check["signal"].is_null()
        && observed["complete"] == true
        && observed["exit_code"].is_i64()
        && observed["exit_code"] == check["exit_code"]
        && observed["output_truncated"] == false
        && observed["truncated"] != true
        && observed["failure"].is_null()
        && observed["signal"].is_null()
        && raw["output_truncated"] != true
        && raw["truncated"] != true
        && raw["profile"] == "native-readonly-landlock"
        && raw["argv"] == check["argv"]
        && raw["checkout"] == check["checkout"]
        && raw["owner_epoch"] == check["owner_epoch"]
        && raw["revision"] == check["revision"]
        && raw["revision_digest"] == check["revision_digest"]
        && (raw.get("checkout").is_none() || (raw["task"] == task && raw["cwd"] == check["cwd"]))
        && crate::workspace::worktrees::receipt_matches(db, task, &raw, true)?;
    Ok(valid.then_some(raw))
}

/// Keep incoming checks mandatory until a later verification by this task passes
/// them. An earlier check, a failed run and a waiver cannot discharge a handoff.
fn outstanding_receipts(db: &Connection, task: &str) -> CoreResult<BTreeMap<String, Value>> {
    let mut stmt = db.prepare(
        "SELECT type,payload_json FROM runtime_events WHERE task_id=? AND actor='runtime'
         AND type IN ('VERIFICATION_HANDOFF_RECEIVED','VERIFICATION_PASSED') ORDER BY id",
    )?;
    let mut owed = BTreeMap::new();
    for row in stmt.query_map([task], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
    })? {
        let (kind, raw) = row?;
        let event: Value = serde_json::from_str(&raw)?;
        if kind == RECEIVED {
            owed.insert(event["argv"].to_string(), event);
        } else {
            for check in event["checks"].as_array().into_iter().flatten() {
                let key = check["argv"].to_string();
                if owed.contains_key(&key)
                    && check["exit_code"] == 0
                    && event["verified_handoff_receipts"]
                        .as_array()
                        .is_some_and(|receipts| receipts.contains(&check["receipt_ref"]))
                {
                    owed.remove(&key);
                }
            }
        }
    }
    Ok(owed)
}

pub(super) fn outstanding(db: &Connection, task: &str) -> CoreResult<Vec<Value>> {
    Ok(outstanding_receipts(db, task)?
        .into_values()
        .map(|record| record["argv"].clone())
        .collect())
}

pub(super) fn retained_peer_pass(db: &Connection, task: &str, check: &Value) -> CoreResult<bool> {
    let Some(run) = witness(db, task, check)? else {
        return Ok(false);
    };
    let Some(raw) = strict_receipt(db, task, check)? else {
        return Ok(false);
    };
    let outstanding = outstanding_receipts(db, task)?;
    let Some(record) = outstanding.get(&check["argv"].to_string()) else {
        return Ok(false);
    };
    Ok(raw["cwd"] == run["cwd"]
        && raw["observed_checkout_digest"] == run["checkout_digest"]
        && record["attribution"]["branch"] == run["branch"]
        && record["attribution"]["cwd"] == run["cwd"])
}

/// Require sole, channel-bound writers of the current content for each changed
/// path. Native command/turn attribution can name a path but it cannot prove the
/// writer or content. The gateway must have recorded the exact write as well.
fn verified_writes(
    db: &Connection,
    cwd: &str,
    since: i64,
    changes: &BTreeSet<String>,
    files: &Value,
    source: &str,
    peer: &str,
    source_paths: &BTreeSet<String>,
) -> CoreResult<Option<BTreeMap<String, i64>>> {
    let mut events = BTreeMap::new();
    let mut stmt = db.prepare(
        "SELECT e.id,e.task_id,json_extract(e.payload_json,'$.sha256'),
                c.role,n.stage
         FROM runtime_events e JOIN tasks t ON t.id=e.task_id
         LEFT JOIN trusted_channels c ON c.task_id=e.task_id
            AND c.channel_id=json_extract(e.payload_json,'$.channel_id')
         LEFT JOIN runtime_nodes n ON n.task_id=c.task_id AND n.assignment_ref=c.assignment_id
         WHERE e.actor='runtime' AND e.type IN ('NATIVE_PROJECT_WRITTEN','NATIVE_PROJECT_CHANGED')
            AND t.project_root=?1 AND e.id>?2 AND json_extract(e.payload_json,'$.path')=?3
            AND json_type(e.payload_json,'$.checkout') IS NULL ORDER BY e.id DESC",
    )?;
    for path in changes {
        let Some(hash) = files[path].as_str().filter(|s| valid_hash(s)) else {
            return Ok(None);
        };
        let expected = if source_paths.contains(path) {
            source
        } else {
            peer
        };
        let mut rows = stmt.query((cwd, since, path))?;
        let Some(row) = rows.next()? else {
            return Ok(None);
        };
        let writer: String = row.get(1)?;
        let written: Option<String> = row.get(2)?;
        let role: Option<String> = row.get(3)?;
        let stage: Option<String> = row.get(4)?;
        if writer != expected
            || written.as_deref() != Some(hash)
            || role.as_deref() != Some("worker")
            || stage.as_deref() != Some("execution")
        {
            return Ok(None);
        }
        events.insert(path.clone(), row.get(0)?);
        while let Some(row) = rows.next()? {
            if row.get::<_, String>(1)? != expected {
                return Ok(None);
            }
        }
    }
    Ok(Some(events))
}

fn shared_check_attribution(
    db: &Connection,
    source: &str,
    check: &Value,
    raw: &Value,
    snapshot: &EvidenceSnapshot,
) -> CoreResult<Option<Value>> {
    let Some(run) = witness(db, source, check)? else {
        return Ok(None);
    };
    let Some(cwd) = run["cwd"].as_str() else {
        return Ok(None);
    };
    // Both tasks must run in this ordinary shared checkout. Separately managed
    // worktrees retain their owner binding and never become a shared checkout.
    if raw.get("checkout").is_some()
        || raw["cwd"] != cwd
        || raw["observed_checkout_digest"] != run["checkout_digest"]
        || snapshot.project_digest.as_deref() != run["checkout_digest"].as_str()
    {
        return Ok(None);
    }
    let Some(manifest) =
        serde_json::from_value::<BTreeMap<String, String>>(run["manifest"].clone()).ok()
    else {
        return Ok(None);
    };
    let Some(dirty) = run["dirty_paths"].as_array() else {
        return Ok(None);
    };
    let Some(source_changes) = super::reconciliation::handoff_changes(db, source, &manifest)?
    else {
        return Ok(None);
    };
    if source_changes.owned.is_empty() || !source_changes.owned.is_subset(&source_changes.changed) {
        return Ok(None);
    }
    let mut stmt = db.prepare(
        "SELECT p.task_id FROM runtime_tasks p
         JOIN tasks t ON t.id=p.task_id JOIN tasks s ON s.id=?1 AND s.project_root=t.project_root
         JOIN task_owners o ON o.task_id=p.task_id
         WHERE p.task_id<>?1 AND t.project_root=?2 AND p.state IN ('EXECUTING','REVIEWING')
           AND NOT EXISTS(SELECT 1 FROM task_stopped x WHERE x.task_id=p.task_id)
           AND NOT EXISTS(SELECT 1 FROM pending_deletions x WHERE x.task_id=p.task_id)
           AND NOT EXISTS(SELECT 1 FROM task_workspaces x WHERE x.task_id IN (p.task_id,?1) AND x.workspace_root<>?2)
           AND EXISTS(SELECT 1 FROM runtime_nodes n WHERE n.task_id=p.task_id AND n.revision=p.revision
               AND n.stage='execution' AND n.status IN ('pending','running','completed'))
           AND (SELECT count(*) FROM json_each(p.plan_json,'$.verification') c WHERE c.value=json(?3))=1
           AND EXISTS(SELECT 1 FROM runtime_events e, json_each(e.payload_json,'$.plan.verification') c
               WHERE e.task_id=p.task_id AND e.type='PLAN_ACCEPTED' AND e.actor='runtime'
                 AND json_extract(e.payload_json,'$.revision')=p.revision AND c.value=json(?3))
           AND NOT EXISTS(SELECT 1 FROM runtime_events e WHERE e.task_id=p.task_id AND e.actor='runtime'
                 AND e.type='VERIFICATION_HANDOFF_RECEIVED' AND json_extract(e.payload_json,'$.argv')=json(?3))
           AND NOT EXISTS(SELECT 1 FROM runtime_events e, json_each(e.payload_json,'$.kept') k
               WHERE e.task_id=p.task_id AND e.type='PLAN_VERIFICATION_KEPT' AND e.actor='runtime'
                 AND json_extract(e.payload_json,'$.revision')=p.revision AND json_extract(k.value,'$.argv')=json(?3))",
    )?;
    let candidates = stmt
        .query_map((source, cwd, check["argv"].to_string()), |r| {
            r.get::<_, String>(0)
        })?
        .collect::<Result<Vec<_>, _>>()?;
    let mut found = None;
    for peer in candidates {
        if !crate::workspace::worktrees::receipt_matches(db, &peer, &Value::Null, true)? {
            continue;
        }
        let Some(peer_changes) = super::reconciliation::handoff_changes(db, &peer, &manifest)?
        else {
            continue;
        };
        if peer_changes.owned.is_empty()
            || !peer_changes.owned.is_subset(&peer_changes.changed)
            || !source_changes.owned.is_disjoint(&peer_changes.owned)
        {
            continue;
        }
        let changes: BTreeSet<_> = source_changes
            .changed
            .union(&peer_changes.changed)
            .cloned()
            .collect();
        let recorded: BTreeSet<_> = source_changes
            .owned
            .union(&peer_changes.owned)
            .cloned()
            .collect();
        if changes != recorded
            || dirty
                .iter()
                .any(|path| !path.as_str().is_some_and(|path| changes.contains(path)))
        {
            continue;
        }
        let Some(events) = verified_writes(
            db,
            cwd,
            source_changes.baseline.min(peer_changes.baseline),
            &changes,
            &run["files"],
            source,
            &peer,
            &source_changes.owned,
        )?
        else {
            continue;
        };
        if found.is_some() {
            return Ok(None);
        }
        found = Some(json!({"basis":"shared_check","recipient_task":peer,
            "branch":run["branch"],"cwd":cwd,"checkout_digest":run["checkout_digest"],
            "source_paths":source_changes.owned,"recipient_paths":peer_changes.owned,"write_events":events}));
    }
    Ok(found)
}

fn can_transfer(
    db: &Connection,
    source: &str,
    failure_event: i64,
    recipient: &str,
    check: &Value,
) -> CoreResult<bool> {
    // Received commands can never be handed onward by a later attempt. Also
    // forbid a task-level cycle even when the reverse path uses different argv.
    let conflict: bool = db.query_row(
        "WITH RECURSIVE descendants(task_id) AS (
           VALUES (?2) UNION
           SELECT e.task_id FROM runtime_events e JOIN descendants d
             ON json_extract(e.payload_json,'$.source_task')=d.task_id
           WHERE e.type='VERIFICATION_HANDOFF_RECEIVED' AND e.actor='runtime'
         )
         SELECT EXISTS(SELECT 1 FROM descendants WHERE task_id=?1)
           OR EXISTS(SELECT 1 FROM runtime_events e
                WHERE e.type='VERIFICATION_HANDOFF_RECEIVED' AND e.actor='runtime' AND (
                e.task_id=?1 AND json_extract(e.payload_json,'$.argv')=json(?4)
                OR json_extract(e.payload_json,'$.source_task')=?1
                  AND json_extract(e.payload_json,'$.source_event')=?3
                  AND json_extract(e.payload_json,'$.receipt_ref')=?5))",
        (
            source,
            recipient,
            failure_event,
            check["argv"].to_string(),
            check["receipt_ref"].as_str(),
        ),
        |r| r.get(0),
    )?;
    Ok(!conflict)
}

/// Hand off the attempt only if all unresolved commands can be bound. Nothing
/// is written until every candidate and every resulting recipient plan is valid.
pub(super) fn transfer_tx(
    db: &Transaction<'_>,
    source: &str,
    failure_event: i64,
    failure: &Value,
    snapshot: &EvidenceSnapshot,
) -> CoreResult<Vec<Value>> {
    let Some(review) = failure["review_event"].as_i64() else {
        return Ok(Vec::new());
    };
    if !failure["owner_close_event"].is_null() {
        return Ok(Vec::new());
    }
    let approved: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM runtime_events e JOIN runtime_nodes n
          ON n.task_id=e.task_id AND n.assignment_ref=json_extract(e.payload_json,'$.assignment_ref')
         WHERE e.task_id=? AND e.id=? AND e.actor='runtime' AND e.type='WORKER_COMPLETED'
           AND n.revision=? AND n.stage='review' AND n.status='completed'
           AND json_extract(n.result_json,'$.verdict')='APPROVE')",
        (source, review, failure["revision"].as_i64()), |r| r.get(0),
    )?;
    if !approved {
        return Ok(Vec::new());
    }
    let Some(unresolved) = failure["unresolved_commands"]
        .as_array()
        .filter(|u| !u.is_empty())
    else {
        return Ok(Vec::new());
    };
    let Some(checks) = failure["checks"].as_array() else {
        return Ok(Vec::new());
    };
    let epoch: i64 = db.query_row(
        "SELECT epoch FROM task_owners WHERE task_id=?",
        [source],
        |r| r.get(0),
    )?;
    let mut receipts = BTreeMap::new();
    let mut source_passes = Vec::new();
    for check in checks {
        if check["revision"] != failure["revision"]
            || check["revision_digest"] != failure["revision_digest"]
            || check["review_event"] != failure["review_event"]
            || check["owner_close_event"] != failure["owner_close_event"]
            || check["owner_epoch"] != epoch
        {
            return Ok(Vec::new());
        }
        let Some(raw) = strict_receipt(db, source, check)? else {
            return Ok(Vec::new());
        };
        if unresolved.contains(&check["argv"]) {
            if receipts
                .insert(check["argv"].to_string(), (check, raw))
                .is_some()
                || !check["exit_code"]
                    .as_i64()
                    .is_some_and(|code| code > 0 && code < 126)
            {
                return Ok(Vec::new());
            }
        } else if check["exit_code"] == 0 {
            if serde_json::from_value::<Vec<String>>(check["argv"].clone())
                .map_or(true, |argv| super::completion::trivial_command(&argv))
            {
                continue;
            }
            if let Some(run) = witness(db, source, check)? {
                if raw["cwd"] == run["cwd"]
                    && raw["observed_checkout_digest"] == run["checkout_digest"]
                {
                    source_passes.push(run);
                }
            }
        } else {
            return Ok(Vec::new());
        }
    }
    if source_passes.is_empty() || unresolved.len() != receipts.len() {
        return Ok(Vec::new());
    }
    let mut handoffs = Vec::new();
    for argv in unresolved {
        let Some((check, raw)) = receipts.remove(&argv.to_string()) else {
            return Ok(Vec::new());
        };
        let Some(attribution) = shared_check_attribution(db, source, check, &raw, snapshot)? else {
            return Ok(Vec::new());
        };
        if !source_passes.iter().any(|run| {
            run["branch"] == attribution["branch"]
                && run["cwd"] == attribution["cwd"]
                && run["checkout_digest"] == attribution["checkout_digest"]
        }) {
            return Ok(Vec::new());
        }
        let Some(recipient) = attribution["recipient_task"].as_str() else {
            return Ok(Vec::new());
        };
        if !can_transfer(db, source, failure_event, recipient, check)? {
            return Ok(Vec::new());
        }
        handoffs.push(json!({"source_task":source,"source_event":failure_event,"receipt_ref":check["receipt_ref"],
            "argv":argv,"recipient_task":recipient,"attribution":attribution}));
    }
    for handoff in &mut handoffs {
        let recipient = handoff["recipient_task"]
            .as_str()
            .expect("recipient was validated");
        let event = event_tx(db, recipient, RECEIVED, handoff.clone())?;
        handoff["recipient_event"] = json!(event);
    }
    Ok(handoffs)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        lifecycle::{completion, domain, reconciliation, request_tx, skill_proposals},
        ports::CommandObservation,
        TaskState,
    };

    const ROOT: &str = "/fixture/project";
    const BRANCH: &str = "refs/heads/shared";
    const CHECK: &[&str] = &["npm", "test"];
    const FOCUSED: &[&str] = &["test", "-s", "src/source.txt"];

    fn task(
        db: &Transaction<'_>,
        task: &str,
        state: &str,
        commands: Value,
        digest: &str,
    ) -> CoreResult<()> {
        db.execute("INSERT INTO tasks VALUES (?,?,'created')", (task, ROOT))?;
        db.execute(
            "INSERT INTO task_owners VALUES (?,'test-owner',1,'created')",
            [task],
        )?;
        let plan = json!({"verification":commands});
        db.execute("INSERT INTO runtime_tasks (task_id,state,revision,goal,plan_json,created_at,updated_at)
                    VALUES (?,?,1,'write a file',?,'created','created')", (task, state, plan.to_string()))?;
        event_tx(db, task, "PLAN_ACCEPTED", json!({"revision":1,"plan":plan}))?;
        let base = "0".repeat(64);
        event_tx(
            db,
            task,
            "EXECUTION_BASELINE",
            json!({"kind":"observed","revision_digest":base}),
        )?;
        reconciliation::record_baseline_manifest_tx(db, task, &base, &BTreeMap::new())?;
        let work = format!("write-{task}");
        let reviewer = format!("review-{task}");
        let channel = format!("channel-{task}");
        let report = format!("{task}-report");
        let work_result = json!({"report_ref":report,"report_digest":digest});
        let review_result = json!({"report_ref":report,"report_digest":digest,"project_digest":digest,"verdict":"APPROVE"});
        for (node, assignment, role, stage, result) in [
            (
                "write",
                &work,
                "worker-backend-dev",
                "execution",
                work_result,
            ),
            (
                "review",
                &reviewer,
                "worker-code-reviewer",
                "review",
                review_result.clone(),
            ),
        ] {
            db.execute(
                "INSERT INTO runtime_nodes VALUES (?,1,?,?,'work','[]','[]',?,'completed',?,?)",
                (task, node, role, stage, assignment, result.to_string()),
            )?;
        }
        db.execute(
            "INSERT INTO reports VALUES (?,?,'worker',?,'created')",
            (&report, task, &report),
        )?;
        db.execute("INSERT INTO trusted_channels(channel_id,secret_hash,task_id,principal_thread_id,role,assignment_id,owner_epoch,issued_at)
                    VALUES (?,'secret',?,?,'worker',?,1,'created')", (&channel,task,&channel,&work))?;
        event_tx(
            db,
            task,
            "WORKER_COMPLETED",
            json!({"assignment_ref":reviewer,"result":review_result}),
        )?;
        Ok(())
    }

    fn observe(
        db: &Transaction<'_>,
        task: &str,
        key: &str,
        branch: &str,
        argv: &[&str],
        code: i32,
        manifest: &Value,
        snapshot: &EvidenceSnapshot,
    ) -> CoreResult<()> {
        let reference = format!("native-command:{task}-{key}");
        let digest = snapshot.project_digest.as_deref().unwrap();
        let receipt = json!({"tool_call_ref":reference,"argv":argv,"cwd":ROOT,"profile":"native-readonly-landlock",
            "observed_checkout_digest":digest,"revision_digest":digest,"revision":1,"owner_epoch":1,
            "observation":{"complete":true,"exit_code":code,"output_truncated":false,"failure":null}});
        request_tx(
            db,
            task,
            "native-verifier-output",
            key,
            "native_command_output",
            &receipt,
            || Ok(receipt.clone()),
        )?;
        let dirty = manifest.as_object().unwrap().keys().collect::<Vec<_>>();
        let witness = json!({"receipt_ref":reference,"branch":branch,"cwd":ROOT,"checkout_digest":digest,
            "manifest":manifest,"files":manifest,"dirty_paths":dirty});
        request_tx(
            db,
            task,
            "native-verifier-witness",
            key,
            "verification_witness",
            &witness,
            || Ok(witness.clone()),
        )?;
        completion::retain_check_tx(
            db,
            task,
            &crate::ownership::OwnerEpoch {
                owner: "test-owner".into(),
                epoch: 1,
            },
            key,
            &argv.iter().map(|arg| (*arg).into()).collect::<Vec<_>>(),
            &CommandObservation {
                receipt_ref: reference,
                complete: true,
                exit_code: Some(code),
            },
            snapshot,
        )?;
        Ok(())
    }

    #[test]
    fn shared_check_handoff_keeps_source_failure_and_requires_independent_peer_rerun() {
        for unexpected_path in [false, true] {
            let mut connection = Connection::open_in_memory().unwrap();
            connection
                .execute_batch(include_str!("../store/schema.sql"))
                .unwrap();
            let db = connection.transaction().unwrap();
            let digest = "f".repeat(64);
            let mut snapshot = EvidenceSnapshot {
                project_digest: Some(digest.clone()),
                ..Default::default()
            };
            for task_id in ["source", "peer"] {
                snapshot
                    .artifacts
                    .insert(format!("{task_id}-report"), digest.clone());
            }
            task(&db, "source", "VERIFYING", json!([FOCUSED, CHECK]), &digest).unwrap();
            task(&db, "peer", "REVIEWING", json!([CHECK]), &digest).unwrap();
            let mut files = json!({"src/source.txt":"1".repeat(64),"src/peer.txt":"2".repeat(64)});
            if unexpected_path {
                files["src/unexplained.txt"] = json!("3".repeat(64));
            }
            for (id, path) in [("source", "src/source.txt"), ("peer", "src/peer.txt")] {
                event_tx(
                    &db,
                    id,
                    "NATIVE_PROJECT_WRITTEN",
                    json!({"channel_id":format!("channel-{id}"),
                    "path":path,"sha256":files[path]}),
                )
                .unwrap();
            }
            observe(
                &db, "source", "focused", BRANCH, FOCUSED, 0, &files, &snapshot,
            )
            .unwrap();
            observe(&db, "source", "shared", BRANCH, CHECK, 1, &files, &snapshot).unwrap();
            completion::record_verification_tx(
                &db,
                "source",
                &["focused".into(), "shared".into()],
                &snapshot,
            )
            .unwrap();
            let recorded: String = db.query_row("SELECT payload_json FROM runtime_events WHERE task_id='source' AND type='VERIFICATION_FAILED'",
                [], |r| r.get(0)).unwrap();
            assert_eq!(
                serde_json::from_str::<Value>(&recorded).unwrap()["checks"][1]["exit_code"],
                1
            );
            if unexpected_path {
                assert_eq!(
                    domain::task_tx(&db, "source").unwrap().0,
                    TaskState::Planning
                );
                assert!(outstanding(&db, "peer").unwrap().is_empty());
                continue;
            }

            assert_eq!(
                domain::task_tx(&db, "source").unwrap().0,
                TaskState::Reconciling
            );
            assert_eq!(outstanding(&db, "peer").unwrap(), vec![json!(CHECK)]);
            reconciliation::submit_synthesis_tx(&db, "source", &json!({
                "text":"The source file is complete. The shared check remains with the peer task.",
                "outcomes":[{"id":"write","status":"done","evidence":"source-report"}]
            })).unwrap();
            completion::complete_tx(&db, "source", &snapshot).unwrap();
            assert_eq!(
                domain::task_tx(&db, "source").unwrap().0,
                TaskState::Completed
            );
            // The handoff supplies the completion gate. An extra owner question
            // must not be opened for the completed source, including on retry.
            let question = json!({
                "question":"Close the task?","recommended":1,"options":["Close","Continue"]
            });
            for key in ["confirm-source", "confirm-source-retry"] {
                assert_eq!(
                    skill_proposals::request(
                        &db,
                        std::path::Path::new(ROOT),
                        "source",
                        "coordinator",
                        key,
                        &question
                    )
                    .unwrap_err()
                    .code(),
                    "question_state"
                );
            }
            let confirmations: (i64, i64) = db
                .query_row(
                    "SELECT (SELECT count(*) FROM pending_questions WHERE task_id='source'),
                        (SELECT count(*) FROM runtime_events
                         WHERE task_id='source' AND type='USER_QUESTION_REQUESTED')",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .unwrap();
            assert_eq!(confirmations, (0, 0));
            assert_eq!(
                domain::task_tx(&db, "source").unwrap().0,
                TaskState::Completed
            );
            assert_eq!(outstanding(&db, "peer").unwrap(), vec![json!(CHECK)]);

            db.execute(
                "UPDATE runtime_tasks SET state='VERIFYING' WHERE task_id='peer'",
                [],
            )
            .unwrap();
            observe(
                &db,
                "peer",
                "wrong-branch",
                "refs/heads/another",
                CHECK,
                0,
                &files,
                &snapshot,
            )
            .unwrap();
            assert!(!completion::record_verification_tx(
                &db,
                "peer",
                &["wrong-branch".into()],
                &snapshot
            )
            .unwrap());
            assert_eq!(outstanding(&db, "peer").unwrap(), vec![json!(CHECK)]);
            db.execute(
                "UPDATE runtime_tasks SET state='VERIFYING' WHERE task_id='peer'",
                [],
            )
            .unwrap();
            observe(&db, "peer", "peer-ran", BRANCH, CHECK, 0, &files, &snapshot).unwrap();
            assert!(completion::record_verification_tx(
                &db,
                "peer",
                &["peer-ran".into()],
                &snapshot
            )
            .unwrap());
            assert!(outstanding(&db, "peer").unwrap().is_empty());
            db.execute(
                "UPDATE runtime_tasks SET synthesis='done' WHERE task_id='peer'",
                [],
            )
            .unwrap();
            completion::complete_tx(&db, "peer", &snapshot).unwrap();
            assert_eq!(
                domain::task_tx(&db, "peer").unwrap().0,
                TaskState::Completed
            );
        }
    }
}

//! Durable, checkpoint-only transfer of one conflicting checkout reservation.
use super::{
    absolute, effective_scope_tx, holdings_tx, overlaps, owner_blocker_tx, pending_tx,
    review_holder_tx, root_tx, strings, write_conflict,
};
use crate::{
    error::refuse,
    lifecycle::{automatic, event_tx},
    CoreError, CoreResult,
};
use rusqlite::{Connection, OptionalExtension, Transaction};
use serde_json::{json, Value};

const OFFER: &str = "PEER_YIELD_OFFERED";
const CHANGE: &str = "PEER_YIELD_CHANGED";

fn field<'a>(v: &'a Value, name: &str) -> CoreResult<&'a str> {
    v[name]
        .as_str()
        .ok_or(CoreError::Refused("peer_yield_invalid_binding"))
}

fn current(db: &Connection) -> CoreResult<Vec<Value>> {
    let mut statement = match db.prepare("SELECT payload_json FROM peer_yields ORDER BY offer_id") {
        Ok(statement) => statement,
        // Existing format-12 inspection connections need not install the optional table.
        Err(rusqlite::Error::SqliteFailure(_, Some(message)))
            if message == "no such table: peer_yields" =>
        {
            return Ok(Vec::new())
        }
        Err(error) => return Err(error.into()),
    };
    let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
    rows.map(|row| {
        let raw: String = row?;
        Ok(serde_json::from_str::<Value>(&raw)?)
    })
    .collect()
}

fn change(db: &Transaction<'_>, offer: &mut Value, status: &str) -> CoreResult<()> {
    offer["status"] = json!(status);
    let id = offer["offer_id"]
        .as_i64()
        .ok_or(CoreError::Refused("peer_yield_invalid_binding"))?;
    if matches!(status, "accepted" | "ready" | "running") {
        db.execute(
            "UPDATE peer_yields SET status=?,payload_json=? WHERE offer_id=?",
            (status, offer.to_string(), id),
        )?;
    } else {
        db.execute("DELETE FROM peer_yields WHERE offer_id=?", [id])?;
    }
    event_tx(db, field(offer, "holder")?, CHANGE, offer.clone())?;
    event_tx(
        db,
        field(offer, "waiter")?,
        "PEER_YIELD_PARTICIPANT_CHANGED",
        json!({
            "offer_id":id,"status":status
        }),
    )?;
    Ok(())
}

fn identity(db: &Connection, task: &str) -> CoreResult<Option<(String, i64, i64, Option<String>)>> {
    Ok(db.query_row(
        "SELECT o.owner_ref,o.epoch,t.revision,(SELECT d.project_id FROM workspace_executions x
         JOIN workspace_tasks d ON d.task_id=x.task_id AND d.execution_id=x.execution_id
         WHERE x.runtime_task_id=t.task_id)
         FROM runtime_tasks t JOIN task_owners o USING(task_id)
         WHERE t.task_id=? AND t.state='EXECUTING'
           AND NOT EXISTS(SELECT 1 FROM task_stopped s WHERE s.task_id=t.task_id)
           AND NOT EXISTS(SELECT 1 FROM pending_deletions p WHERE p.task_id=t.task_id)
           AND NOT EXISTS(SELECT 1 FROM pending_questions q WHERE q.task_id=t.task_id AND q.status='open')",
        [task], |row| Ok((row.get(0)?,row.get(1)?,row.get(2)?,row.get(3)?)),
    ).optional()?)
}

fn holder_attempt(
    db: &Connection,
    task: &str,
    assignment: &str,
    epoch: i64,
) -> CoreResult<Option<String>> {
    Ok(db.query_row(
        "SELECT p.attempt_id FROM runtime_nodes n JOIN runtime_tasks t USING(task_id)
         JOIN delegation_provisioning p ON p.task_id=n.task_id AND p.idempotency_key=n.assignment_ref
         JOIN trusted_channels c ON c.channel_id=p.channel_id AND c.attempt_id=p.attempt_id AND c.task_id=p.task_id
         WHERE n.task_id=? AND n.assignment_ref=? AND n.revision=t.revision AND n.stage='execution'
           AND n.status='running' AND p.owner_epoch=? AND c.owner_epoch=p.owner_epoch
           AND p.status='ready' AND c.role='worker' AND c.revoked_at IS NULL
           AND (c.expires_at IS NULL OR c.expires_at>?)",
        (task,assignment,epoch,crate::now()), |row| row.get(0),
    ).optional()?)
}

fn node_paths(
    db: &Connection,
    task: &str,
    revision: i64,
    node: &str,
) -> CoreResult<Option<Vec<String>>> {
    let raw: Option<String> = db.query_row(
        "SELECT scope_json FROM runtime_nodes WHERE task_id=?1 AND revision=?2 AND node_id=?3
          AND stage='execution' AND status='pending' AND assignment_ref IS NULL
          AND NOT EXISTS(SELECT 1 FROM json_each(dependencies_json) dep
             WHERE NOT EXISTS(SELECT 1 FROM runtime_nodes d
                WHERE d.task_id=?1 AND d.revision=?2 AND d.node_id=dep.value AND d.status='completed'))",
        (task,revision,node), |row| row.get(0),
    ).optional()?;
    raw.map(|raw| strings(&serde_json::from_str(&raw)?))
        .transpose()
}

fn overlaps_any(a: &[String], b: &[String]) -> bool {
    a.iter().any(|a| b.iter().any(|b| overlaps(a, b)))
}

fn candidate(db: &Connection, waiter: &str, holder: &str) -> CoreResult<Value> {
    if waiter == holder {
        return refuse("peer_yield_cycle");
    }
    let Some((owner, waiter_epoch, waiter_revision, project)) = identity(db, waiter)? else {
        return refuse("peer_yield_participant_inactive");
    };
    let Some((holder_owner, holder_epoch, holder_revision, holder_project)) = identity(db, holder)?
    else {
        return refuse("peer_yield_participant_inactive");
    };
    let root = root_tx(db, waiter)?;
    if owner != holder_owner
        || project != holder_project
        || root_tx(db, holder)? != root
        || automatic::held(db, waiter)?
        || automatic::held(db, holder)?
        || super::peer_task_wait::held(db, waiter)?
        || super::peer_task_wait::held(db, holder)?
    {
        return refuse("peer_yield_participant_inactive");
    }
    let conflict = write_conflict(db, waiter)?
        .filter(|v| v["holder_task"] == holder)
        .ok_or(CoreError::Refused("peer_yield_conflict_required"))?;
    let node = field(&conflict, "node")?;
    let assignment = field(&conflict, "holder_assignment")?;
    let Some(paths) = node_paths(db, waiter, waiter_revision, node)? else {
        return refuse("peer_yield_pending_writer_required");
    };
    let Some(attempt) = holder_attempt(db, holder, assignment, holder_epoch)? else {
        return refuse("peer_yield_live_writer_required");
    };
    let paths = absolute(&root, &paths);
    let held = holdings_tx(db)?;
    let Some(writer) = held.iter().find(|h| {
        h.task == holder
            && h.assignment.as_deref() == Some(assignment)
            && h.root.as_deref() == Some(&root)
            && overlaps_any(&h.paths, &paths)
    }) else {
        return refuse("peer_yield_conflict_required");
    };
    if held
        .iter()
        .any(|h| h.assignment != writer.assignment && overlaps_any(&h.paths, &paths))
        || owner_blocker_tx(db, &root, &paths)?.is_some()
        || review_holder_tx(db, waiter, &paths)?.is_some()
    {
        return refuse("peer_yield_multiple_blockers");
    }
    for pending in pending_tx(db)? {
        let other = field(&pending, "task_id")?;
        if other == holder
            || overlaps_any(
                &paths,
                &absolute(&root_tx(db, other)?, &strings(&pending["paths"])?),
            )
        {
            return refuse("peer_yield_multiple_blockers");
        }
    }
    Ok(
        json!({"waiter":waiter,"holder":holder,"root":root,"node":node,"paths":paths,
        "holder_paths":writer.paths,"holder_assignment":assignment,"holder_attempt":attempt,
        "waiter_revision":waiter_revision,"holder_revision":holder_revision,
        "waiter_epoch":waiter_epoch,"holder_epoch":holder_epoch,"status":"offered"}),
    )
}

fn same_binding(record: &Value, mut observed: Value) -> bool {
    let mut retained = record.clone();
    for name in ["status", "offer_id", "expires_at_ms"] {
        retained.as_object_mut().unwrap().remove(name);
        observed.as_object_mut().unwrap().remove(name);
    }
    retained == observed
}

pub fn offer_tx(db: &Transaction<'_>, waiter: &str, holder: &str) -> CoreResult<Value> {
    let offer = candidate(db, waiter, holder)?;
    let records = current(db)?;
    let (active, expired_offers): (Vec<_>, Vec<_>) = records
        .into_iter()
        .partition(|r| r["status"] == "running" || !expired(r));
    if let Some(record) = active
        .iter()
        .find(|r| r["waiter"] == waiter && r["holder"] == holder && same_binding(r, offer.clone()))
    {
        return Ok(record.clone());
    }
    if active
        .iter()
        .any(|r| r["waiter"] == waiter || r["holder"] == waiter || r["waiter"] == holder)
    {
        return refuse("peer_yield_cycle_or_existing_offer");
    }
    if active.len() >= 64 {
        return refuse("peer_yield_queue_full");
    }
    for mut expired_offer in expired_offers {
        change(db, &mut expired_offer, "retired")?;
    }
    let mut offer = offer;
    offer["expires_at_ms"] = json!(chrono::Utc::now().timestamp_millis() + 300_000);
    let id = event_tx(db, holder, OFFER, offer.clone())?;
    offer["offer_id"] = json!(id);
    db.execute(
        "INSERT INTO peer_yields VALUES (?,?,?,'offered',?)",
        (id, holder, waiter, offer.to_string()),
    )?;
    Ok(offer)
}

pub fn accept_tx(db: &Transaction<'_>, holder: &str, id: i64) -> CoreResult<Value> {
    let queue = current(db)?;
    let mut offer = queue
        .iter()
        .find(|r| r["offer_id"] == id && r["holder"] == holder)
        .cloned()
        .ok_or(CoreError::Refused("peer_yield_offer_not_found"))?;
    if expired(&offer) && offer["status"] != "running" {
        return refuse("peer_yield_offer_expired");
    }
    if offer["status"] != "offered" {
        return refuse("peer_yield_already_decided");
    }
    if queue
        .iter()
        .any(|r| r["holder"] == holder && r["status"] != "offered")
    {
        return refuse("peer_yield_queue_busy");
    }
    for earlier in queue
        .iter()
        .take_while(|r| r["offer_id"] != id)
        .filter(|r| r["holder"] == holder && !expired(r))
    {
        if let Ok(observed) = candidate(db, field(earlier, "waiter")?, holder) {
            if same_binding(earlier, observed) {
                return refuse("peer_yield_earlier_waiter");
            }
        }
    }
    if !retained_identity(db, &offer, "holder", "holder_revision", "holder_epoch")?
        || !retained_identity(db, &offer, "waiter", "waiter_revision", "waiter_epoch")?
        || !same_binding(&offer, candidate(db, field(&offer, "waiter")?, holder)?)
    {
        return refuse("peer_yield_stale_binding");
    }
    offer["expires_at_ms"] = json!(chrono::Utc::now().timestamp_millis() + 300_000);
    change(db, &mut offer, "accepted")?;
    Ok(offer)
}

fn end_offer(
    db: &Transaction<'_>,
    task: &str,
    id: i64,
    side: &str,
    status: &str,
) -> CoreResult<Value> {
    let mut offer = current(db)?
        .into_iter()
        .find(|r| r["offer_id"] == id && r[side] == task)
        .ok_or(CoreError::Refused("peer_yield_offer_not_found"))?;
    if !matches!(
        offer["status"].as_str(),
        Some("offered" | "accepted" | "ready")
    ) {
        return refuse("peer_yield_transfer_running");
    }
    change(db, &mut offer, status)?;
    Ok(offer)
}

pub fn decline_tx(db: &Transaction<'_>, holder: &str, id: i64) -> CoreResult<Value> {
    end_offer(db, holder, id, "holder", "declined")
}

pub fn withdraw_tx(db: &Transaction<'_>, waiter: &str, id: i64) -> CoreResult<Value> {
    end_offer(db, waiter, id, "waiter", "withdrawn")
}

fn owner_changed(db: &Connection, offer: &Value, task: &str) -> CoreResult<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM runtime_events WHERE task_id=? AND id>?
          AND type IN ('OWNER_TASK_PAUSED','OWNER_TASK_RESUMED','OWNER_RETRY_REQUESTED','USER_STEERING','OWNER_WRITE_ALLOWED'))",
        (task,offer["offer_id"].as_i64()), |row| row.get(0),
    )?)
}

fn retained_identity(
    db: &Connection,
    offer: &Value,
    side: &str,
    revision: &str,
    epoch: &str,
) -> CoreResult<bool> {
    let task = field(offer, side)?;
    Ok(!owner_changed(db, offer, task)?
        && identity(db, task)?
            .is_some_and(|(_, e, r, _)| offer[epoch] == e && offer[revision] == r)
        && root_tx(db, task)? == field(offer, "root")?
        && !automatic::held(db, task)?)
}

fn released(
    db: &Connection,
    task: &str,
    assignment: &str,
    attempt: Option<&str>,
) -> CoreResult<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM delegation_provisioning p
            JOIN capacity_reservations c ON c.task_id=p.task_id AND c.attempt_id=p.attempt_id
            WHERE p.task_id=?1 AND p.idempotency_key=?2 AND (?3 IS NULL OR p.attempt_id=?3)
              AND p.status='terminated' AND c.kind='worker' AND c.state='released'
              AND c.release_observation='process_exited')
          AND NOT EXISTS(SELECT 1 FROM delegation_provisioning p
            WHERE p.task_id=?1 AND p.idempotency_key=?2 AND p.status!='terminated')
          AND NOT EXISTS(SELECT 1 FROM delegation_provisioning p JOIN capacity_reservations c ON c.attempt_id=p.attempt_id
            WHERE p.task_id=?1 AND p.idempotency_key=?2 AND c.state!='released')",
        (task,assignment,attempt), |row| row.get(0),
    )?)
}

fn effects_settled(db: &Connection, task: &str) -> CoreResult<bool> {
    match automatic::require_settled_execution(db, task) {
        Ok(()) => {
            if !crate::store::open_commands::available(db, task)? {
                return Ok(false);
            }
            Ok(!db.query_row(
                "SELECT EXISTS(SELECT 1 FROM runtime_open_commands WHERE task_id=?)",
                [task],
                |row| row.get::<_, bool>(0),
            )?)
        }
        Err(CoreError::Refused(
            "lost_worker_termination_unconfirmed" | "native_outside_outcome_unknown",
        )) => Ok(false),
        Err(error) => Err(error),
    }
}

fn expired(offer: &Value) -> bool {
    offer["expires_at_ms"]
        .as_i64()
        .is_some_and(|deadline| deadline <= chrono::Utc::now().timestamp_millis())
}

pub fn held(db: &Connection, task: &str) -> CoreResult<bool> {
    for offer in current(db)? {
        if offer["holder"] == task
            && offer["status"] != "offered"
            && !owner_changed(db, &offer, task)?
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Recheck saved offers using durable worker custody, without interrupting a process.
pub fn reconcile_tx(db: &Transaction<'_>, task: &str) -> CoreResult<bool> {
    let mut changed = false;
    for mut offer in current(db)?
        .into_iter()
        .filter(|r| r["holder"] == task || r["waiter"] == task)
    {
        let holder = field(&offer, "holder")?;
        let waiter = field(&offer, "waiter")?;
        let status = match field(&offer, "status")? {
            "offered" if !expired(&offer) => continue,
            "offered" => "retired",
            "running" => {
                let assignment = field(&offer, "beneficiary_assignment")?;
                let unlaunched_retired: bool = db.query_row(
                    "SELECT NOT EXISTS(SELECT 1 FROM runtime_nodes n JOIN runtime_tasks t USING(task_id)
                       WHERE n.task_id=?1 AND n.assignment_ref=?2 AND n.status='running'
                          AND n.revision=t.revision AND t.state='EXECUTING')
                       AND NOT EXISTS(SELECT 1 FROM delegation_provisioning WHERE task_id=?1 AND idempotency_key=?2)",
                    (waiter,assignment), |row| row.get(0),
                )?;
                if !released(db, waiter, assignment, None)? && !unlaunched_retired {
                    continue;
                }
                if !effects_settled(db, waiter)? {
                    continue;
                }
                "finished"
            }
            status => {
                let paths = node_paths(
                    db,
                    waiter,
                    offer["waiter_revision"].as_i64().unwrap_or(-1),
                    field(&offer, "node")?,
                )?;
                let root = field(&offer, "root")?;
                let still_pending =
                    paths.is_some_and(|paths| json!(absolute(root, &paths)) == offer["paths"]);
                if expired(&offer)
                    || !retained_identity(db, &offer, "holder", "holder_revision", "holder_epoch")?
                    || !retained_identity(db, &offer, "waiter", "waiter_revision", "waiter_epoch")?
                    || !still_pending
                {
                    "retired"
                } else if status == "accepted" {
                    let assignment = field(&offer, "holder_assignment")?;
                    let checkpoint: Option<String> = db.query_row(
                        "SELECT scope_json FROM runtime_nodes WHERE task_id=? AND assignment_ref=? AND stage='execution'
                          AND status='completed' AND result_json IS NOT NULL",
                        (holder,assignment), |row| row.get(0),
                    ).optional()?;
                    let incomplete_claims: bool = db.query_row(
                        "SELECT EXISTS(SELECT 1 FROM runtime_nodes WHERE task_id=? AND status='running')",
                        [holder], |row| row.get(0),
                    )?;
                    if incomplete_claims
                        || !released(db, holder, assignment, offer["holder_attempt"].as_str())?
                        || !effects_settled(db, holder)?
                    {
                        continue;
                    }
                    match checkpoint {
                        Some(scope)
                            if json!(absolute(
                                root,
                                &effective_scope_tx(db, holder, Some(assignment), &scope)?
                            )) == offer["holder_paths"] =>
                        {
                            "ready"
                        }
                        _ => "retired",
                    }
                } else {
                    continue;
                }
            }
        };
        change(db, &mut offer, status)?;
        changed = true;
    }
    Ok(changed)
}

/// During the handoff the exact beneficiary alone may claim the contested paths.
pub(super) fn blocking(
    db: &Connection,
    task: &str,
    node: Option<&str>,
    root: &str,
    paths: &[String],
) -> CoreResult<Option<(String, Vec<String>)>> {
    blocking_for(db, task, node, None, root, paths)
}

fn blocking_for(
    db: &Connection,
    task: &str,
    node: Option<&str>,
    expansion: Option<&str>,
    root: &str,
    paths: &[String],
) -> CoreResult<Option<(String, Vec<String>)>> {
    for record in current(db)? {
        if record["root"] != root
            || record["status"] == "offered"
            || !overlaps_any(paths, &strings(&record["paths"])?)
        {
            continue;
        }
        if record["status"] == "accepted"
            && record["holder"] == task
            && expansion.is_some()
            && record["holder_assignment"].as_str() == expansion
        {
            continue;
        }
        if record["status"] == "ready"
            && record["waiter"] == task
            && record["node"].as_str() == node
        {
            continue;
        }
        let holder = field(
            &record,
            if record["status"] == "running" {
                "waiter"
            } else {
                "holder"
            },
        )?
        .to_owned();
        return Ok(Some((holder, strings(&record["paths"])?)));
    }
    Ok(None)
}

pub(super) fn permits(
    db: &Connection,
    task: &str,
    node: Option<&str>,
    root: &str,
    paths: &[String],
) -> CoreResult<bool> {
    Ok(blocking(db, task, node, root, paths)?.is_none())
}

pub(super) fn permits_access(
    db: &Connection,
    task: &str,
    assignment: &str,
    root: &str,
    paths: &[String],
) -> CoreResult<bool> {
    Ok(blocking_for(db, task, None, Some(assignment), root, paths)?.is_none())
}

pub(super) fn ready_beneficiary(db: &Connection, task: &str, node: &str) -> CoreResult<bool> {
    Ok(current(db)?
        .iter()
        .any(|r| r["status"] == "ready" && r["waiter"] == task && r["node"] == node))
}

pub(crate) fn claimed_tx(
    db: &Transaction<'_>,
    task: &str,
    node: &str,
    assignment: &str,
) -> CoreResult<()> {
    if let Some(mut offer) = current(db)?
        .into_iter()
        .find(|r| r["status"] == "ready" && r["waiter"] == task && r["node"] == node)
    {
        offer["beneficiary_assignment"] = json!(assignment);
        change(db, &mut offer, "running")?;
    }
    Ok(())
}

/// Dispatches a validated coordinator action and publishes a first-party
/// coordination message in the same transaction. The tool caller cannot
/// supply action prose or change either identity.
pub(super) fn tool_action_tx(
    db: &Transaction<'_>,
    source: &str,
    action: &str,
    args: &Value,
    resolve: impl FnOnce(&str) -> CoreResult<String>,
    notify: impl FnOnce(&str, &str, String) -> CoreResult<Value>,
) -> CoreResult<Value> {
    let consult_id = || {
        args["offer_id"]
            .as_i64()
            .filter(|id| *id > 0)
            .ok_or(CoreError::Refused("invalid_arguments"))
    };
    let (record, target, kind) = match action {
        "yield_offer" => {
            let target = resolve(field(args, "target_task_id")?)?;
            let record = offer_tx(db, source, &target)?;
            (record, target, "yield_offer")
        }
        "yield_accept" | "yield_decline" => {
            let record = if action == "yield_accept" {
                accept_tx(db, source, consult_id()?)?
            } else {
                decline_tx(db, source, consult_id()?)?
            };
            let target = field(&record, "waiter")?.to_owned();
            (record, target, "yield_update")
        }
        "yield_withdraw" => {
            let record = withdraw_tx(db, source, consult_id()?)?;
            let target = field(&record, "holder")?.to_owned();
            (record, target, "yield_update")
        }
        _ => return refuse("invalid_arguments"),
    };
    let root = field(&record, "root")?;
    let paths = strings(&record["paths"])?;
    let paths = paths
        .iter()
        .map(|path| {
            std::path::Path::new(path)
                .strip_prefix(root)
                .ok()
                .and_then(std::path::Path::to_str)
                .filter(|path| !path.is_empty())
                .unwrap_or(".")
        })
        .collect::<Vec<_>>();
    let mut fact = json!({"offer_id":record["offer_id"],"status":record["status"],
        "waiter_task_id":record["waiter"],"holder_task_id":record["holder"],
        "node":record["node"],"paths":paths});
    // A semantic repeat under a new request key also keeps the original
    // notification. Exact requests are replayed by request_tx before this.
    let prior: Option<String> = db
        .query_row(
            "SELECT json_extract(payload_json,'$.message_id') FROM runtime_events
         WHERE task_id=? AND type='PEER_YIELD_NOTIFICATION'
          AND json_extract(payload_json,'$.offer_id')=?
          AND json_extract(payload_json,'$.status')=? ORDER BY id LIMIT 1",
            (
                source,
                record["offer_id"].as_i64(),
                record["status"].as_str(),
            ),
            |row| row.get(0),
        )
        .optional()?;
    let message = if let Some(prior) = prior {
        json!(prior)
    } else {
        let instruction = if action == "yield_offer" {
            "The recipient may accept or decline this exact offer through peer_coordination."
        } else {
            "The scheduler still verifies process settlement and current reservations."
        };
        let notification = notify(
            &target,
            kind,
            format!("Cortex checkout-yield fact. {instruction}\n{fact}"),
        )?;
        event_tx(
            db,
            source,
            "PEER_YIELD_NOTIFICATION",
            json!({
                "offer_id":record["offer_id"],"status":record["status"],"message_id":notification["message_id"]
            }),
        )?;
        notification["message_id"].clone()
    };
    fact["message_id"] = message;
    fact["target_task_id"] = json!(target);
    Ok(fact)
}

/// Runtime trigger for a peer-only coordinator turn. Two attempts can service
/// an undelivered high-water mark, including recovery after a lost session.
pub fn peer_pending_turn(db: &Connection, task: &str) -> CoreResult<Option<i64>> {
    let result = db.query_row(
        "SELECT min(m.id) FROM peer_messages m JOIN runtime_tasks t ON t.task_id=m.target_task_id
         WHERE m.target_task_id=? AND m.state='pending' AND m.target_attempt_id IS NULL
           AND t.state='EXECUTING'
           AND NOT EXISTS(SELECT 1 FROM task_stopped s WHERE s.task_id=t.task_id)
           AND NOT EXISTS(SELECT 1 FROM pending_deletions p WHERE p.task_id=t.task_id)
           AND (SELECT count(*) FROM runtime_events e WHERE e.task_id=t.task_id
                AND e.type='PEER_COORDINATOR_STARTED'
                AND json_extract(e.payload_json,'$.through')=m.id)<2",
        [task],
        |row| row.get::<_, Option<i64>>(0),
    );
    match result {
        Ok(through) => Ok(through),
        Err(rusqlite::Error::SqliteFailure(_, Some(message)))
            if message == "no such table: peer_messages" =>
        {
            Ok(None)
        }
        Err(error) => Err(error.into()),
    }
}

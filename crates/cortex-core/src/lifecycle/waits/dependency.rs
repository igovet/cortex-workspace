//! An execution node's checkpoint and the coordinator's same-revision dependency decision.
use super::{change_tx, domain, event_tx, field, projection_tx, request_tx};
use crate::{channels::Identity, error::refuse, scheduler, CoreError, CoreResult, TaskState};
use rusqlite::{Connection, OptionalExtension, Transaction};
use serde_json::{json, Value};

pub const STAGE: &str = "dependency_handoff";
pub const REQUEST: &str = "dependency_handoff_request";
pub const CHECKPOINT: &str = "dependency_handoff_checkpoint";
pub const RESOLVE: &str = "dependency_handoff_resolve";

fn waits(db: &Connection, task: &str, revision: i64) -> CoreResult<Vec<Value>> {
    Ok(projection_tx(db, task)?
        .into_iter()
        .filter(|wait| {
            wait["kind"] == "dependency"
                && wait["revision"] == revision
                && matches!(
                    wait["status"].as_str(),
                    Some(
                        "signalled"
                            | "checkpoint"
                            | "parked"
                            | "continued"
                            | "ready"
                            | "resuming"
                            | "resumed"
                    )
                )
        })
        .collect())
}

pub fn request(
    db: &Transaction<'_>,
    identity: &Identity,
    channel: &str,
    args: &Value,
) -> CoreResult<Value> {
    let task = &identity.task;
    let (state, revision) = domain::task_tx(db, task)?;
    if state != TaskState::Executing
        || identity.role != "worker"
        || identity.stage.as_deref() != Some("execution")
    {
        return refuse("dependency_handoff_not_expected");
    }
    let assignment = identity
        .assignment
        .as_deref()
        .ok_or(CoreError::Refused("stale_worker_authority"))?;
    let node: String = db.query_row(
        "SELECT node_id FROM runtime_nodes WHERE task_id=? AND revision=? AND assignment_ref=?",
        (task, revision, assignment),
        |r| r.get(0),
    )?;
    let session = identity
        .session
        .as_deref()
        .ok_or(CoreError::Refused("stale_worker_authority"))?;
    let mut wait = json!({"wait_id":format!("ww_{}",uuid::Uuid::new_v4().simple()),
        "kind":"dependency","status":"signalled","task_id":task,"revision":revision,"node_id":node,
        "assignment_ref":assignment,"attempt_id":identity.attempt,"channel_id":channel,
        "owner_epoch":identity.epoch,"engine_session_ref":session,"created_at":crate::now(),
        "checkpoint":args});
    request_tx(
        db,
        task,
        channel,
        field(args, "request_key")?,
        REQUEST,
        args,
        || {
            super::check_mutation_tx(db, task, assignment)?;
            let mut checkpoint = args.clone();
            checkpoint
                .as_object_mut()
                .ok_or(CoreError::Refused("invalid_worker_wait"))?
                .remove("request_key");
            if waits(db, task, revision)?.iter().any(|old| {
                old["node_id"] == node
                    && (old["checkpoint"] == checkpoint
                        || matches!(
                            old["status"].as_str(),
                            Some("signalled" | "checkpoint" | "parked" | "ready")
                        ))
            }) {
                return refuse("dependency_handoff_checkpoint_already_used");
            }
            wait["checkpoint"] = checkpoint;
            if !super::valid_tx(db, &wait)? {
                return refuse("stale_worker_authority");
            }
            change_tx(db, &mut wait)?;
            Ok(json!({"wait_id":wait["wait_id"],"status":"signalled",
            "message":"Continue independent work. If you have reached the blocker, explicitly checkpoint confirmed progress."}))
        },
    )
}

pub(super) fn settled_receipts(
    db: &Connection,
    task: &str,
    channel: &str,
) -> CoreResult<Option<Vec<Value>>> {
    let mut stmt = db.prepare(
        "SELECT request_key,operation,result_json FROM runtime_requests WHERE task_id=? AND actor=?
         AND operation IN ('command_run','project_write','project_edit','project_mkdir','project_delete',
         'project_skill_link','draft_write','external_call','outside_command','project_git') ORDER BY rowid",
    )?;
    let mut rows = stmt.query((task, channel))?;
    let mut commands = Vec::new();
    let mut references = std::collections::BTreeSet::new();
    while let Some(row) = rows.next()? {
        let operation: String = row.get(1)?;
        let result: Value = serde_json::from_str(&row.get::<_, String>(2)?)?;
        let Some(result) = super::command::command_record(&operation, result) else {
            return Ok(None);
        };
        if result["outcome_unknown"] == true
            || result["outcome"] == "unknown"
            || !scheduler::retry::action_outcome_known(&result)
        {
            return Ok(None);
        }
        if matches!(operation.as_str(), "command_run" | "outside_command") {
            if let Some(reference) = result["tool_call_ref"].as_str() {
                if !references.insert(reference.to_owned()) {
                    return Ok(None);
                }
            }
            let mut receipt = json!({"request_key":row.get::<_,String>(0)?,
                "tool_call_ref":result["tool_call_ref"],"status":result["status"],"outcome":result["outcome"],
                "exit_code":result["exit_code"],"complete":result["complete"],
                "failure":result["failure"],"cause":result["cause"]});
            if result["complete"] == true
                && (operation == "command_run" || result["settled"] == true)
            {
                if let Some(output) = result["large_output_id"].as_str() {
                    let exact: bool = db.query_row(
                        "SELECT EXISTS(SELECT 1 FROM large_outputs WHERE task_id=? AND owner_scope=?
                         AND id=? AND source_kind='terminal')",
                        (task, channel, output),
                        |r| r.get(0),
                    )?;
                    if exact {
                        receipt["large_output_id"] = json!(output);
                    }
                }
            }
            commands.push(receipt);
        }
    }
    Ok(Some(commands))
}

/// A checkpoint releases its scheduler claim only after the actual provisioned
/// process and its effects settle. Also used when recovering an interrupted shutdown.
pub fn park_settled(db: &Transaction<'_>, task: &str, channel: Option<&str>) -> CoreResult<()> {
    let (state, revision) = domain::task_tx(db, task)?;
    if !matches!(state, TaskState::Executing | TaskState::Reviewing) {
        return Ok(());
    }
    for mut wait in waits(db, task, revision)? {
        if wait["status"] != "checkpoint"
            || channel.is_some_and(|c| wait["channel_id"] != c)
            || (state == TaskState::Reviewing && wait["decision"] != "deferred_replan")
        {
            continue;
        }
        let channel = field(&wait, "channel_id")?;
        let assignment = field(&wait, "assignment_ref")?.to_owned();
        let attempt = field(&wait, "attempt_id")?;
        let settled: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM delegation_provisioning p JOIN trusted_channels c
                ON c.channel_id=p.channel_id AND c.attempt_id=p.attempt_id AND c.task_id=p.task_id
             WHERE p.task_id=? AND p.idempotency_key=? AND p.attempt_id=? AND p.channel_id=?
               AND p.status='terminated' AND c.revoked_at IS NOT NULL
               AND EXISTS(SELECT 1 FROM capacity_reservations r WHERE r.attempt_id=p.attempt_id
                   AND r.task_id=p.task_id AND r.state='released')
               AND NOT EXISTS(SELECT 1 FROM capacity_reservations r WHERE r.attempt_id=p.attempt_id
                   AND r.task_id=p.task_id AND r.state!='released'))",
            (task, &assignment, attempt, channel),
            |r| r.get(0),
        )?;
        if !settled {
            continue;
        }
        let Some(receipts) = settled_receipts(db, task, channel)? else {
            wait["status"] = json!("orphaned");
            wait["reason"] = json!("dependency_handoff_effects_unsettled");
            change_tx(db, &mut wait)?;
            continue;
        };
        let epoch = wait["owner_epoch"]
            .as_i64()
            .ok_or(CoreError::Refused("invalid_worker_wait"))?;
        match crate::workspace::worktrees::assignments::settled_checkpoint(
            db,
            task,
            revision,
            field(&wait, "node_id")?,
            &assignment,
            attempt,
            channel,
            epoch,
            None,
        ) {
            Ok(checkout) => {
                wait["checkout_checkpoint"] = checkout;
                wait["checkout_checkpoint_error"] = Value::Null;
            }
            Err(error @ (CoreError::Refused(_) | CoreError::Io(_))) => {
                if wait["checkout_checkpoint_error"] != error.code() {
                    wait["checkout_checkpoint_error"] = json!(error.code());
                    change_tx(db, &mut wait)?;
                }
                continue;
            }
            Err(error) => return Err(error),
        }
        let changed = db.execute(
            "UPDATE runtime_nodes SET status='pending',assignment_ref=NULL WHERE task_id=? AND revision=?
             AND assignment_ref=? AND status='running' AND result_json IS NULL
             AND NOT EXISTS(SELECT 1 FROM task_stopped s WHERE s.task_id=runtime_nodes.task_id)",
            (task, revision, &assignment),
        )?;
        if changed != 1 {
            continue;
        }
        domain::graph_attempt_tx(
            db,
            task,
            &assignment,
            "failed",
            Some("dependency_checkpoint"),
        )?;
        wait["status"] = json!("parked");
        wait["command_receipts"] = json!(receipts);
        change_tx(db, &mut wait)?;
        event_tx(
            db,
            task,
            "ASSIGNMENT_RETRIED",
            json!({
                "node":wait["node_id"],"revision":revision,"assignment_ref":assignment,
                "previous_assignment":assignment,
                "reason":"dependency_checkpoint","wait_id":wait["wait_id"],
            }),
        )?;
        release_runtime_fixed_tx(db, task)?;
    }
    Ok(())
}

pub fn pending(db: &Connection, task: &str) -> CoreResult<Option<Value>> {
    let (state, revision) = domain::task_tx(db, task)?;
    if state != TaskState::Executing || super::super::automatic::held(db, task)? {
        return Ok(None);
    }
    let waits = waits(db, task, revision)?;
    let mut digest = None;
    for mut wait in waits {
        if wait["decision"].is_null() && decision_open(db, &wait)? {
            let digest = match &mut digest {
                Some(digest) => digest,
                None => digest.insert(decision_snapshot(db, task, revision)?),
            };
            let (attempts, clean_startup_failures, settled) =
                decision_launches(db, task, field(&wait, "wait_id")?, digest)?;
            // The same snapshot already had its turns without a decision: never
            // another identical turn. `no_progress_tx` replans, then asks the owner.
            if decision_turns(db, task, field(&wait, "wait_id")?, digest)? >= NO_PROGRESS_TURNS {
                continue;
            }
            if (attempts == 0 || attempts == 1 && clean_startup_failures == 1)
                && wait["unresolved_plan"].as_str() != Some(digest.as_str())
            {
                return Ok(Some(wait));
            }
            if wait["status"] == "parked"
                && (wait["unresolved_plan"].as_str() == Some(digest.as_str())
                    || (attempts > 0
                        && settled == attempts
                        && !(attempts == 1 && clean_startup_failures == 1)))
            {
                let (started, live) = repair_launch(db, task, field(&wait, "wait_id")?, digest)?;
                if !live
                    && (!started
                        || attempts == settled
                            && repair_retry_due(db, task, field(&wait, "wait_id")?, digest)?)
                {
                    wait["repair"] = json!(true);
                    return Ok(Some(wait));
                }
            }
        }
    }
    Ok(None)
}

/// Coordinator turns on the same wait and decision snapshot after which the runtime
/// starts no further identical turn (deliveries that never started a session do not
/// count).
pub const NO_PROGRESS_TURNS: i64 = 2;
pub const NO_PROGRESS_EVENT: &str = "DEPENDENCY_NO_PROGRESS";

/// Take one snapshot for the whole revision. A fresh decision, live repair,
/// active sibling or unrelated wait vetoes the handoff for every requester.
pub(crate) fn settled_handoff(
    db: &Transaction<'_>,
    task: &str,
    revision: i64,
    parked: &[Value],
) -> CoreResult<Option<Vec<Value>>> {
    let mut roots = std::collections::BTreeSet::new();
    let mut exhausted = Vec::new();
    let mut snapshot = None;
    for wait in parked {
        if wait["decision"] == "linked" {
            continue;
        }
        let id = field(wait, "wait_id")?;
        let node = field(wait, "node_id")?;
        if !roots.insert(node.to_owned()) {
            return Ok(None);
        }
        if wait["decision"] == "deferred_replan" {
            continue;
        }
        if !wait["decision"].is_null() {
            return Ok(None);
        }
        let digest = match &mut snapshot {
            Some(digest) => digest,
            None => snapshot.insert(decision_snapshot(db, task, revision)?),
        };
        let turns = decision_turns(db, task, id, digest)?;
        if turns < NO_PROGRESS_TURNS || repair_launch(db, task, id, digest)?.1 {
            return Ok(None);
        }
        exhausted.push(json!({"wait_id":id,"node":node,"revision":revision,
            "decision_snapshot":digest,"turns":turns,"checkpoint":wait["checkpoint"]}));
    }
    if !super::super::stall::handoff_ready(db, task, revision, &roots)? {
        return Ok(None);
    }
    for dependency in &exhausted {
        let recorded: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM runtime_events WHERE task_id=? AND type=?
             AND json_extract(payload_json,'$.wait_id')=? AND json_extract(payload_json,'$.decision_snapshot')=?)",
            (task, NO_PROGRESS_EVENT, field(dependency,"wait_id")?,field(dependency,"decision_snapshot")?),
            |r| r.get(0),
        )?;
        if !recorded {
            let mut observed = dependency.clone();
            observed.as_object_mut().unwrap().remove("checkpoint");
            event_tx(db, task, NO_PROGRESS_EVENT, observed)?;
        }
    }
    Ok(Some(exhausted))
}

/// Turns the coordinator already had on this wait and snapshot: its started
/// non-repair launches except clean startup failures, plus its repair launches.
fn decision_turns(db: &Connection, task: &str, wait: &str, snapshot: &str) -> CoreResult<i64> {
    let (attempts, clean, _) = decision_launches(db, task, wait, snapshot)?;
    let repairs: i64 = db.query_row(
        "SELECT count(*) FROM runtime_events e
         WHERE e.task_id=?1 AND e.type='DEPENDENCY_COORDINATOR_STARTED'
           AND json_extract(e.payload_json,'$.wait_id')=?2
           AND json_extract(e.payload_json,'$.decision_snapshot')=?3
           AND json_extract(e.payload_json,'$.revision')=(SELECT revision FROM runtime_tasks WHERE task_id=?1)
           AND json_extract(e.payload_json,'$.repair')=1",
        (task, wait, snapshot),
        |r| r.get(0),
    )?;
    Ok((attempts - clean).max(0) + repairs)
}

pub const RUNTIME_RELEASED_EVENT: &str = "DEPENDENCY_RUNTIME_RELEASED";

/// Refusals the runtime itself repaired: a checkpoint whose blocker is one of them
/// waits for nothing a coordinator or the owner could decide.
const RUNTIME_FIXED_BLOCKERS: [(&str, &[&str]); 1] = [(
    "shared_file_proposal_only",
    &["outside_command", "command_run"],
)];

fn runtime_fixed_blocker(wait: &Value) -> Option<&'static str> {
    let text = serde_json::to_string(&wait["checkpoint"]).ok()?;
    RUNTIME_FIXED_BLOCKERS
        .iter()
        .find(|(code, tools)| text.contains(code) && tools.iter().any(|t| text.contains(t)))
        .map(|(code, _)| *code)
}

/// A parked checkpoint blocked by a refusal the runtime repaired is released: the
/// node is pending already and starts again without a coordinator turn or an owner
/// question. Once per node and revision; a second such checkpoint of the same node
/// goes the normal way (coordinator, then the owner).
pub fn release_runtime_fixed_tx(db: &Transaction<'_>, task: &str) -> CoreResult<bool> {
    let (state, revision) = domain::task_tx(db, task)?;
    if state != TaskState::Executing {
        return Ok(false);
    }
    let mut released = false;
    for mut wait in waits(db, task, revision)? {
        if wait["status"] != "parked" || !wait["decision"].is_null() {
            continue;
        }
        let Some(code) = runtime_fixed_blocker(&wait) else {
            continue;
        };
        let node = field(&wait, "node_id")?.to_owned();
        let before: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM runtime_events WHERE task_id=? AND type=?
             AND json_extract(payload_json,'$.node')=? AND json_extract(payload_json,'$.revision')=?)",
            (task, RUNTIME_RELEASED_EVENT, &node, revision),
            |r| r.get(0),
        )?;
        if before {
            continue;
        }
        wait["status"] = json!("released");
        wait["reason"] = json!(format!("runtime_fixed:{code}"));
        change_tx(db, &mut wait)?;
        event_tx(
            db,
            task,
            RUNTIME_RELEASED_EVENT,
            json!({"wait_id":wait["wait_id"],"node":node,"revision":revision,"blocker":code}),
        )?;
        released = true;
    }
    Ok(released)
}

/// Reason of the runtime's replan of a dependency checkpoint that its decision
/// coordinator could not resolve (`RETURNED_TO_COORDINATOR`).
pub const REPLAN_REASON: &str = "dependency_no_progress";

/// A wait whose coordinator turns ended without a decision, `NO_PROGRESS_TURNS` times
/// on one snapshot, is never silently retried: the runtime records
/// `DEPENDENCY_NO_PROGRESS` once per snapshot and returns the task to its coordinator
/// for a replan ([`REPLAN_REASON`]): the checkpoint (for example a repair outside the
/// parked worker's scope) becomes a planning input and the coordinator adds the
/// repair step. Only when that replan was already used for the same node since the
/// owner's last input, or the coordinator return budget is spent, does the runtime
/// route a delivery decision with the actual checkpoint and unfinished work.
/// The owner's Resume, message or any new input changes the snapshot and allows a
/// fresh decision. Returns whether this call replanned or paused the task.
pub fn no_progress_tx(db: &Transaction<'_>, task: &str) -> CoreResult<bool> {
    let (state, revision) = domain::task_tx(db, task)?;
    if state != TaskState::Executing {
        return Ok(false);
    }
    if release_runtime_fixed_tx(db, task)? {
        return Ok(false);
    }
    let parked = parked_waits(db, task, revision)?;
    // A validated replan owns its existing handoff (including consultation).
    if parked.iter().any(|w| w["decision"] == "deferred_replan") {
        return Ok(false);
    }
    let Some(dependencies) = settled_handoff(db, task, revision, &parked)? else {
        return Ok(false);
    };
    let Some(first) = dependencies.first() else {
        return Ok(false);
    };
    let node = field(first, "node")?;
    let mut repeated = false;
    for wait in &dependencies {
        repeated |= replanned_since_owner_input(db, task, field(wait, "node")?)?;
    }
    if !repeated && domain::return_dependencies_tx(db, task, &dependencies)? {
        return Ok(true);
    }
    let mut unresolved = Vec::new();
    for wait in &dependencies {
        let id = field(wait, "node")?;
        let rows = super::super::stall::unfinished(db, task, revision, Some(id))?;
        if rows.is_empty() || !wait["checkpoint"].is_object() {
            return crate::scheduler::retry::stall_pause_tx(db, task, id, REPLAN_REASON);
        }
        unresolved.extend(rows);
    }
    crate::scheduler::retry::stall_delivery_tx(
        db,
        task,
        node,
        REPLAN_REASON,
        Some(json!({"revision":revision,"undelivered":unresolved,
            "dependency":first,"dependencies":dependencies})),
    )
}

/// Whether the runtime already replanned a dependency checkpoint of this node (by its
/// base name, across revisions) since the owner's last answer, message or Resume of a
/// runtime pause: a second one pauses the task instead of looping through replans.
fn replanned_since_owner_input(db: &Connection, task: &str, node: &str) -> CoreResult<bool> {
    let base = crate::scheduler::retry::node_base(node);
    let nodes = db
        .prepare(
            "SELECT json_extract(d.value,'$.node') FROM runtime_events r,
               json_each(coalesce(json_extract(r.payload_json,'$.dependencies'),
                 json_array(json_extract(r.payload_json,'$.dependency')))) d
             WHERE r.task_id=?1 AND r.type='RETURNED_TO_COORDINATOR' AND json_extract(r.payload_json,'$.reason')=?2
               AND r.id>coalesce((SELECT max(e.id) FROM runtime_events e WHERE e.task_id=?1
                 AND (e.type IN ('USER_STEERING','USER_ANSWER_RECEIVED','WORKER_USER_ANSWER_RECEIVED','TASK_REOPENED')
                   OR (e.type='OWNER_TASK_RESUMED' AND json_extract(e.payload_json,'$.runtime_pause') IS NOT NULL))),0)",
        )?
        .query_map((task, REPLAN_REASON), |r| r.get::<_, Option<String>>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(nodes
        .iter()
        .flatten()
        .any(|n| crate::scheduler::retry::node_base(n) == base))
}

/// Read the exact snapshot's repair admission and any coordinator with a live
/// channel. Admission is recorded with channel issuance and is never replayed.
fn repair_launch(
    db: &Connection,
    task: &str,
    wait: &str,
    snapshot: &str,
) -> CoreResult<(bool, bool)> {
    Ok(db.query_row(
        "SELECT coalesce(max(json_extract(e.payload_json,'$.repair')=1),0),
                coalesce(max(c.channel_id IS NOT NULL AND c.revoked_at IS NULL),0)
         FROM runtime_events e LEFT JOIN trusted_channels c ON c.task_id=e.task_id
           AND c.channel_id=json_extract(e.payload_json,'$.channel_id')
         WHERE e.task_id=? AND e.type='DEPENDENCY_COORDINATOR_STARTED'
           AND json_extract(e.payload_json,'$.wait_id')=?
           AND json_extract(e.payload_json,'$.decision_snapshot')=?
           AND json_extract(e.payload_json,'$.revision')=(SELECT revision FROM runtime_tasks WHERE task_id=e.task_id)",
        (task, wait, snapshot),
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?)
}

/// One restart is allowed if the exact prior channel and process settled
/// before the runtime recorded a prompt handoff. An ambiguous launch is fenced.
fn decision_launches(
    db: &Connection,
    task: &str,
    wait: &str,
    snapshot: &str,
) -> CoreResult<(i64, i64, i64)> {
    Ok(db.query_row(
        "WITH launches AS (
           SELECT p.attempt_id, p.status='terminated' AND c.revoked_at IS NOT NULL
              AND EXISTS(SELECT 1 FROM capacity_reservations r WHERE r.task_id=p.task_id AND r.attempt_id=p.attempt_id
               AND r.state='released' AND r.release_observation IN ('never_launched','no_engine_process','process_exited')) AS settled
           FROM runtime_events e LEFT JOIN trusted_channels c ON c.task_id=e.task_id
             AND c.channel_id=json_extract(e.payload_json,'$.channel_id')
           LEFT JOIN delegation_provisioning p ON p.task_id=c.task_id AND p.channel_id=c.channel_id AND p.attempt_id=c.attempt_id
           WHERE e.task_id=?1 AND e.type='DEPENDENCY_COORDINATOR_STARTED'
             AND json_extract(e.payload_json,'$.wait_id')=?2
             AND json_extract(e.payload_json,'$.decision_snapshot')=?3
             AND json_extract(e.payload_json,'$.revision')=(SELECT revision FROM runtime_tasks WHERE task_id=?1)
             AND coalesce(json_extract(e.payload_json,'$.repair'),0)=0
         )
         SELECT count(*),
           coalesce(sum(settled AND NOT EXISTS(SELECT 1 FROM runtime_events sent
             WHERE sent.task_id=?1 AND sent.type='NATIVE_ATTEMPT_DELIVERY'
               AND json_extract(sent.payload_json,'$.attempt')=launches.attempt_id)),0),
           coalesce(sum(settled),0)
         FROM launches",
        (task, wait, snapshot), |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?)
}

fn decision_open(db: &Connection, wait: &Value) -> CoreResult<bool> {
    Ok(wait["status"] == "parked"
        || matches!(wait["status"].as_str(), Some("signalled" | "checkpoint"))
            && super::valid_tx(db, wait)?)
}

fn plan_digest(db: &Connection, task: &str) -> CoreResult<String> {
    let raw: String = db.query_row(
        "SELECT coalesce(plan_json,'{}') FROM runtime_tasks WHERE task_id=?",
        [task],
        |r| r.get(0),
    )?;
    Ok(crate::digest(raw.as_bytes()))
}

pub(crate) fn decision_snapshot(db: &Connection, task: &str, revision: i64) -> CoreResult<String> {
    let rows = db
        .prepare(
            "SELECT node_id,status,result_json FROM runtime_nodes
         WHERE task_id=? AND revision=? ORDER BY node_id",
        )?
        .query_map((task, revision), |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<String>>(2)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    let owner_input: i64 = db.query_row(
        "SELECT coalesce(max(id),0) FROM runtime_events WHERE task_id=?
         AND type IN ('USER_STEERING','USER_ANSWER_RECEIVED','WORKER_USER_ANSWER_RECEIVED','OWNER_RETRY_REQUESTED','OWNER_REPLAN_REQUESTED')",
        [task], |r| r.get(0),
    )?;
    Ok(crate::digest(&serde_json::to_vec(&(
        plan_digest(db, task)?,
        rows,
        owner_input,
    ))?))
}

/// An unresolved checkpoint stays parked, with no executable continuation.
pub fn decision_stalled(db: &Connection, task: &str) -> CoreResult<bool> {
    let (state, revision) = domain::task_tx(db, task)?;
    if state != TaskState::Executing {
        return Ok(false);
    }
    Ok(waits(db, task, revision)?
        .iter()
        .any(|w| w["status"] == "parked" && w["decision"].is_null()))
}

pub fn prompt(db: &Connection, task: &str, wait: Value) -> CoreResult<Value> {
    let revision = wait["revision"]
        .as_i64()
        .ok_or(CoreError::Refused("invalid_worker_wait"))?;
    let mut nodes = scheduler::revision_nodes(db, task, revision)?
        .into_iter()
        .map(|(node, _)| node)
        .collect::<Vec<_>>();
    apply_edges(db, task, revision, &mut nodes)?;
    let choices = nodes.into_iter().filter(|n| n.stage == "execution").map(|n| {
        let objective: String = db.query_row(
            "SELECT substr(objective,1,160) FROM runtime_nodes WHERE task_id=? AND revision=? AND node_id=?",
            (task,revision,&n.id), |r| r.get(0),
        )?;
        let result = if n.status == "completed" { producer_result(db, task, revision, &n.id)? } else { None };
        Ok(json!({"id":n.id,"objective_preview":objective,"status":n.status,"dependencies":n.dependencies,"result":result}))
    }).collect::<CoreResult<Vec<_>>>()?;
    Ok(
        json!({"wait_id":wait["wait_id"],"node":wait["node_id"],"revision":revision,
        "checkpoint":wait["checkpoint"],"nodes":choices,"expected_plan":plan_digest(db,task)?,
        "repair":wait["repair"] == true,
        "decision_snapshot":decision_snapshot(db,task,revision)?}),
    )
}

/// Record the decision attempt without releasing a consumer. The runtime can
/// ask again when a new plan is accepted or amended.
pub fn unresolved(db: &Transaction<'_>, task: &str, id: &str, snapshot: &str) -> CoreResult<()> {
    unresolved_turn(db, task, id, snapshot, false).map(|_| ())
}

pub fn unresolved_turn(
    db: &Transaction<'_>,
    task: &str,
    id: &str,
    snapshot: &str,
    repair: bool,
) -> CoreResult<bool> {
    let (state, revision) = domain::task_tx(db, task)?;
    if state != TaskState::Executing {
        return Ok(false);
    }
    if let Some(mut wait) = waits(db, task, revision)?
        .into_iter()
        .find(|w| w["wait_id"] == id && w["decision"].is_null())
    {
        if decision_snapshot(db, task, revision)? != snapshot {
            return Ok(false);
        }
        let admitted = if repair {
            repair_launch(db, task, id, snapshot)?.0
        } else {
            let (attempts, clean, _) = decision_launches(db, task, id, snapshot)?;
            attempts > 0 && !(attempts == 1 && clean == 1)
        };
        if !admitted {
            return Ok(false);
        }
        let key = if repair {
            "repair_failed_snapshot"
        } else {
            "unresolved_plan"
        };
        if wait[key].as_str() == Some(snapshot) {
            return Ok(false);
        }
        wait[key] = json!(snapshot);
        change_tx(db, &mut wait)?;
        return Ok(true);
    }
    Ok(false)
}

/// A settled technical failure leaves the checkpoint with the same task's coordinator.
/// The last launch time and attempt count survive restarting the service.
fn repair_retry_due(db: &Connection, task: &str, wait: &str, snapshot: &str) -> CoreResult<bool> {
    Ok(db.query_row(
        "SELECT count(*) = count(CASE WHEN p.status='terminated' AND c.revoked_at IS NOT NULL
                    AND EXISTS(SELECT 1 FROM capacity_reservations r
                     WHERE r.task_id=p.task_id AND r.attempt_id=p.attempt_id
                       AND r.state='released' AND r.release_observation IN ('never_launched','no_engine_process','process_exited'))
                  THEN 1 END) AND coalesce(unixepoch() - unixepoch(max(e.created_at)) >=
                 min(1800, 60 * (1 << min(5, max(0, count(*) - 1)))), 0)
         FROM runtime_events e LEFT JOIN trusted_channels c ON c.task_id=e.task_id
           AND c.channel_id=json_extract(e.payload_json,'$.channel_id')
         LEFT JOIN delegation_provisioning p ON p.task_id=e.task_id AND p.channel_id=c.channel_id AND p.attempt_id=c.attempt_id
         WHERE e.task_id=? AND e.type='DEPENDENCY_COORDINATOR_STARTED'
           AND json_extract(e.payload_json,'$.wait_id')=?
           AND json_extract(e.payload_json,'$.decision_snapshot')=?
           AND json_extract(e.payload_json,'$.repair')=1",
        (task, wait, snapshot), |row| row.get(0),
    )?)
}

pub fn apply_edges(
    db: &Connection,
    task: &str,
    revision: i64,
    graph: &mut [scheduler::Node],
) -> CoreResult<()> {
    for wait in waits(db, task, revision)? {
        if let Some(producer) = wait["producer"].as_str() {
            if matches!(
                wait["status"].as_str(),
                Some("signalled" | "checkpoint" | "ready" | "resuming")
            ) {
                let current: bool = db.query_row(
                    "SELECT EXISTS(SELECT 1 FROM runtime_nodes WHERE task_id=? AND revision=?
                     AND node_id=? AND assignment_ref=? AND status='running')",
                    (
                        task,
                        revision,
                        field(&wait, "node_id")?,
                        field(&wait, "assignment_ref")?,
                    ),
                    |r| r.get(0),
                )?;
                if !current {
                    continue;
                }
            }
            let node = graph
                .iter_mut()
                .find(|node| wait["node_id"] == node.id)
                .ok_or(CoreError::Refused("dependency_handoff_not_expected"))?;
            if !node.dependencies.iter().any(|d| d == producer) {
                node.dependencies.push(producer.to_owned());
            }
        }
    }
    Ok(())
}

pub(crate) fn parked_waits(db: &Connection, task: &str, revision: i64) -> CoreResult<Vec<Value>> {
    Ok(waits(db, task, revision)?
        .into_iter()
        .filter(|w| w["status"] == "parked")
        .collect())
}

/// A parked dependency whose producer is absent or has no running assignment.
pub(crate) fn without_executor(
    db: &Connection,
    task: &str,
    revision: i64,
) -> CoreResult<Option<Value>> {
    for mut wait in parked_waits(db, task, revision)? {
        if ready_result(db, task, revision, &wait)?.is_some() {
            continue;
        }
        let producer: Option<(String, bool)> = db
            .query_row(
                "SELECT n.status, n.status='running' AND EXISTS (
                   SELECT 1 FROM delegation_provisioning p JOIN trusted_channels c
                     ON c.channel_id=p.channel_id AND c.task_id=p.task_id
                    AND c.assignment_id=n.assignment_ref AND c.attempt_id=p.attempt_id
                   WHERE p.task_id=n.task_id AND p.idempotency_key=n.assignment_ref
                     AND p.step='ready' AND p.status='ready' AND p.engine_session_ref<>''
                     AND c.role='worker' AND c.revoked_at IS NULL
                     AND (c.expires_at IS NULL OR c.expires_at>?4)
                     AND c.owner_epoch=(SELECT epoch FROM task_owners WHERE task_id=n.task_id))
                 FROM runtime_nodes n WHERE n.task_id=?1 AND n.revision=?2 AND n.node_id=?3",
                (task, revision, wait["producer"].as_str(), crate::now()),
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        if producer.as_ref().is_some_and(|(_, bound)| *bound) {
            continue;
        }
        wait["producer_status"] = json!(producer.map(|(status, _)| status));
        return Ok(Some(wait));
    }
    Ok(None)
}

pub(crate) fn ready_after_report(db: &Connection, task: &str, source: i64) -> CoreResult<bool> {
    let (state, revision) = domain::task_tx(db, task)?;
    if state == TaskState::Executing {
        for wait in parked_waits(db, task, revision)? {
            if wait["event_id"] == source && ready_result(db, task, revision, &wait)?.is_some() {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

pub fn awaiting_decision(db: &Connection, task: &str, revision: i64) -> CoreResult<Vec<String>> {
    let mut blocked = Vec::new();
    for wait in waits(db, task, revision)? {
        if wait["status"] == "parked" && ready_result(db, task, revision, &wait)?.is_none() {
            blocked.push(field(&wait, "node_id")?.to_owned());
        }
    }
    // A node whose external job the runtime still watches has no live session and no claim.
    blocked.extend(super::external_job_watch::holding_nodes(
        db, task, revision,
    )?);
    Ok(blocked)
}

pub fn consume(
    db: &Transaction<'_>,
    task: &str,
    revision: i64,
    node: &str,
    assignment: &str,
) -> CoreResult<()> {
    for mut wait in waits(db, task, revision)? {
        if wait["status"] == "parked" && wait["node_id"] == node {
            wait["status"] = json!("continued");
            wait["resumed_assignment"] = json!(assignment);
            wait["producer_result"] = ready_result(db, task, revision, &wait)?.ok_or(
                CoreError::Refused("dependency_handoff_producer_result_missing"),
            )?;
            let epoch = wait["owner_epoch"]
                .as_i64()
                .ok_or(CoreError::Refused("invalid_worker_wait"))?;
            crate::workspace::worktrees::assignments::rebind_checkpoint(
                db,
                task,
                revision,
                node,
                field(&wait, "assignment_ref")?,
                assignment,
                epoch,
                &wait["checkout_checkpoint"],
            )?;
            change_tx(db, &mut wait)?;
        }
    }
    Ok(())
}

pub fn continuation(
    db: &Connection,
    task: &str,
    revision: i64,
    node: &str,
    assignment: &str,
) -> CoreResult<Option<Value>> {
    Ok(waits(db, task, revision)?.into_iter().rev()
        .find(|w| w["status"] == "continued" && w["node_id"] == node && w["resumed_assignment"] == assignment)
        .map(|mut w| json!({"wait_id":w["wait_id"],"checkpoint":w["checkpoint"],
            "command_receipts":crate::lifecycle::worker_checks::historical_commands(w["command_receipts"].take()),"dependency":w["producer_result"],
            "decision":w["decision"],
            "instruction":"Resume at the checkpoint's next action. Inspect the producer's report and verify the result against the recorded criteria. command_receipts are historical context from the parked attempt: do not repeat a command only to learn its outcome.",
            "command_receipts_eligibility":crate::lifecycle::worker_checks::EARLIER_ATTEMPT_RECEIPT_RULE,
            "isolated_checkout_guidance":w["checkout_checkpoint"].is_object().then_some(
                "Use dependency_result_read with this exact wait id and producer file path for canonical verified text. Use the producer report if no file observation is available. Commands in your isolated checkout do not read canonical producer bytes.")
        })))
}

pub fn parked_predecessor(
    db: &Connection,
    task: &str,
    revision: i64,
    node: &str,
) -> CoreResult<Option<String>> {
    Ok(waits(db, task, revision)?
        .iter()
        .rev()
        .find(|w| w["status"] == "parked" && w["node_id"] == node && w["decision"] == "linked")
        .and_then(|w| w["assignment_ref"].as_str().map(str::to_owned)))
}

/// Use the scheduler's actual graph, including runtime-added producer edges.
/// A pending consumer of the blocked worker cannot run independently.
pub(crate) fn independent_work(
    db: &Connection,
    task: &str,
    revision: i64,
    requester: Option<&str>,
) -> CoreResult<bool> {
    let (state, _) = domain::task_tx(db, task)?;
    let stage = if state == TaskState::Reviewing {
        "review"
    } else {
        "execution"
    };
    let graph = scheduler::ready_graph(db, task, revision, stage)?;
    if (requester.is_some() && !graph.held.is_empty())
        || graph
            .nodes
            .iter()
            .any(|n| n.status == "running" && Some(n.id.as_str()) != requester)
    {
        return Ok(true);
    }
    for node in graph.ready {
        if !scheduler::retry::exhausted(db, task, revision, &node)? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Keep the worker's validated proposal on its own checkpoint. Scope changes
/// can use a producer in the same graph. A new plan or senior consultation
/// still needs ordinary recovery after independent work has drained.
pub(crate) fn parallel_worker_checkpoint(
    db: &Transaction<'_>,
    task: &str,
    revision: i64,
    channel: &str,
    operation: &str,
    proposal: &Value,
) -> CoreResult<Option<Value>> {
    let worker = db
        .query_row(
            "SELECT c.assignment_id,c.attempt_id,c.owner_epoch FROM trusted_channels c
         WHERE c.task_id=?1 AND c.channel_id=?2 AND c.role='worker'",
            (task, channel),
            |r| {
                Ok((
                    r.get::<_, Option<String>>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, i64>(2)?,
                ))
            },
        )
        .optional()?;
    let Some((assignment, attempt, epoch)) = worker else {
        return Ok(None);
    };
    let assignment = assignment.ok_or(CoreError::Refused("stale_worker_authority"))?;
    let (node,session,stage) = db.query_row(
        "SELECT n.node_id,p.engine_session_ref,n.stage FROM runtime_nodes n JOIN delegation_provisioning p
         ON p.task_id=n.task_id AND p.idempotency_key=n.assignment_ref
         WHERE n.task_id=? AND n.revision=? AND n.assignment_ref=? AND p.channel_id=?
           AND p.attempt_id=? AND p.engine_session_ref IS NOT NULL",
        (task,revision,&assignment,channel,&attempt),
        |r| Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?,r.get::<_,String>(2)?)),
    ).optional()?.ok_or(CoreError::Refused("stale_worker_authority"))?;
    let independent = independent_work(db, task, revision, Some(&node))?;
    if !independent && !super::super::stall::obstacle_pending(db, task)? {
        return Ok(None);
    }
    let local = independent && operation == "scope_request" && stage == "execution";
    let reason = field(proposal, "reason")?;
    let checkpoint = json!({"operation":operation,"scope":proposal["scope"],
        "blocker_evidence":reason,"needed_result":reason,
        "completed_work":"No completion claimed by this request.",
        "next_action":if local {"Check the coordinator's prerequisite result against the original objective before continuing."}
            else {"Resume planning from the accepted proposal after independent work settles."}});
    if waits(db, task, revision)?.iter().any(|w| {
        w["node_id"] == node
            && (w["checkpoint"] == checkpoint
                || matches!(
                    w["status"].as_str(),
                    Some("signalled" | "checkpoint" | "parked" | "ready")
                ))
    }) {
        return refuse("dependency_handoff_checkpoint_already_used");
    }
    let mut wait = json!({"wait_id":format!("ww_{}",uuid::Uuid::new_v4().simple()),
        "kind":"dependency","status":"checkpoint","task_id":task,"revision":revision,"node_id":node,
        "assignment_ref":assignment,"attempt_id":attempt,"channel_id":channel,"owner_epoch":epoch,
        "engine_session_ref":session,"created_at":crate::now(),"checkpoint":checkpoint});
    if !local {
        wait["decision"] = json!("deferred_replan");
    }
    let mut receipt = commit_checkpoint(db, task, revision, channel, &mut wait)?;
    receipt["accepted"] = json!(true);
    receipt["scope_granted"] = json!(false);
    receipt["state"] = json!(domain::task_tx(db, task)?.0.as_str());
    receipt["decision"] = json!(if local {
        "dependency_handoff"
    } else if operation == "escalation_request" {
        "senior_consultation"
    } else {
        "replan"
    });
    if !local {
        receipt["message"] = json!(
            "End this turn. Cortex will settle independent work before revising the remaining steps."
        );
    }
    Ok(Some(receipt))
}

pub fn checkpoint(
    db: &Transaction<'_>,
    identity: &Identity,
    channel: &str,
    args: &Value,
) -> CoreResult<Value> {
    let task = &identity.task;
    let (state, revision) = domain::task_tx(db, task)?;
    let id = field(args, "wait_id")?;
    if state != TaskState::Executing
        || identity.role != "worker"
        || identity.stage.as_deref() != Some("execution")
    {
        return refuse("dependency_handoff_not_expected");
    }
    request_tx(
        db,
        task,
        channel,
        field(args, "request_key")?,
        CHECKPOINT,
        args,
        || {
            let mut wait = waits(db, task, revision)?
                .into_iter()
                .find(|w| {
                    w["wait_id"] == id
                        && w["status"] == "signalled"
                        && w["channel_id"] == channel
                        && w["attempt_id"] == identity.attempt
                        && w["engine_session_ref"].as_str() == identity.session.as_deref()
                })
                .ok_or(CoreError::Refused("dependency_handoff_not_expected"))?;
            wait["checkpoint"]["completed_work"] = json!(field(args, "completed_work")?);
            wait["checkpoint"]["next_action"] = json!(field(args, "next_action")?);
            commit_checkpoint(db, task, revision, channel, &mut wait)
        },
    )
}

fn commit_checkpoint(
    db: &Transaction<'_>,
    task: &str,
    revision: i64,
    channel: &str,
    wait: &mut Value,
) -> CoreResult<Value> {
    let assignment = field(wait, "assignment_ref")?;
    if !super::valid_tx(db, wait)? {
        return refuse("stale_worker_authority");
    }
    super::check_mutation_tx(db, task, assignment)?;
    crate::workspace::worktrees::assignments::checkpoint_available(
        db,
        task,
        revision,
        field(wait, "node_id")?,
        assignment,
        wait["owner_epoch"]
            .as_i64()
            .ok_or(CoreError::Refused("invalid_worker_wait"))?,
    )?;
    let receipts = settled_receipts(db, task, channel)?
        .ok_or(CoreError::Refused("dependency_handoff_effects_unsettled"))?;
    wait["command_receipts"] = json!(receipts);
    wait["status"] = json!("checkpoint");
    change_tx(db, wait)?;
    Ok(
        json!({"wait_id":wait["wait_id"],"status":"checkpoint_requested",
    "message":"End this turn. Cortex will settle this process and resume your node when the dependency is available."}),
    )
}

pub fn live_waiting(db: &Connection, task: &str, assignment: &str) -> CoreResult<Option<Value>> {
    let (state, revision) = domain::task_tx(db, task)?;
    if state == TaskState::Executing {
        for mut wait in waits(db, task, revision)? {
            if wait["status"] == "signalled"
                && wait["assignment_ref"] == assignment
                && super::valid_tx(db, &wait)?
            {
                if let Some(producer) = wait["producer"].as_str() {
                    let status: Option<String> = db.query_row(
                        "SELECT status FROM runtime_nodes WHERE task_id=? AND revision=? AND node_id=?",
                        (task,revision,producer), |r| r.get(0),
                    ).optional()?;
                    let unavailable = status.as_deref() == Some("cancelled")
                        || status.as_deref() == Some("failed")
                            && !super::super::obstacles::parked(db, task)?
                                .iter()
                                .any(|(node, _, _)| node == producer);
                    wait["producer_unavailable"] = json!(unavailable);
                }
                return Ok(Some(wait));
            }
        }
    }
    Ok(None)
}

pub fn refresh_live(db: &Transaction<'_>, task: &str, assignment: &str) -> CoreResult<()> {
    if super::current_tx(db, task, assignment)?.is_some() {
        return Ok(());
    }
    if let Some(mut wait) = live_waiting(db, task, assignment)? {
        let revision = wait["revision"]
            .as_i64()
            .ok_or(CoreError::Refused("invalid_worker_wait"))?;
        if let Some(result) = ready_result(db, task, revision, &wait)? {
            wait["status"] = json!("ready");
            wait["producer_result"] = result;
            change_tx(db, &mut wait)?;
        }
    }
    Ok(())
}

pub(super) fn live_answer(wait: &Value) -> CoreResult<Value> {
    if !wait["producer_result"].is_object() {
        return refuse("dependency_handoff_producer_result_missing");
    }
    Ok(json!(format!("Your execution dependency has an accepted producer report. Read it and verify it against the retained criteria. {}", json!({
        "producer":wait["producer_result"],"checkpoint":wait["checkpoint"],
    }))))
}

fn producer_result(
    db: &Connection,
    task: &str,
    revision: i64,
    producer: &str,
) -> CoreResult<Option<Value>> {
    let row: Option<(String, String, i64)> = db.query_row(
        "SELECT n.assignment_ref, json_extract(n.result_json,'$.report_ref'), e.id FROM runtime_nodes n
         JOIN runtime_events e ON e.task_id=n.task_id AND e.type='WORKER_COMPLETED' AND e.actor='runtime'
             AND json_extract(e.payload_json,'$.assignment_ref')=n.assignment_ref
             AND json_extract(e.payload_json,'$.result.report_ref')=json_extract(n.result_json,'$.report_ref')
         JOIN reports r ON r.task_id=n.task_id AND r.id=json_extract(n.result_json,'$.report_ref')
         WHERE n.task_id=? AND n.revision=? AND n.node_id=? AND n.stage='execution' AND n.status='completed'
         ORDER BY e.id DESC LIMIT 1", (task,revision,producer), |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    ).optional()?;
    let binding = match row {
        Some(_) => row,
        None => super::super::plan::recovery_execution::retained_dependency(
            db, task, revision, producer,
        )?
        .map(|r| (r.assignment, r.report, r.event)),
    };
    Ok(binding.map(|(assignment, report, event)| json!({
        "node":producer,"assignment_ref":assignment,"report_ref":report,"event_id":event,"status":"completed",
    })))
}

fn ready_result(
    db: &Connection,
    task: &str,
    revision: i64,
    wait: &Value,
) -> CoreResult<Option<Value>> {
    let Some(producer) = wait["producer"].as_str() else {
        return Ok(None);
    };
    if crate::workspace::worktrees::assignments::pending_dependencies(db, task, revision, producer)?
    {
        return Ok(None);
    }
    let Some(result) = producer_result(db, task, revision, producer)? else {
        return Ok(None);
    };
    let unsettled: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM delegation_provisioning p
         WHERE p.task_id=? AND p.idempotency_key=? AND (
             p.status!='terminated' OR EXISTS(SELECT 1 FROM capacity_reservations r
               WHERE r.task_id=p.task_id AND r.attempt_id=p.attempt_id AND r.state!='released')
             OR EXISTS(SELECT 1 FROM attempt_process_registry q
               WHERE q.task_id=p.task_id AND q.attempt_id=p.attempt_id AND q.terminated_at IS NULL)))",
        (task, result["assignment_ref"].as_str()), |r| r.get(0),
    )?;
    Ok((!unsettled).then_some(result))
}

/// Only an exact replacement dispatch or an in-flight live delivery authorizes
/// use of a linked result. A failed result can still take ordinary recovery.
pub(crate) fn require_result(
    db: &Connection,
    task: &str,
    revision: i64,
    node: &str,
    assignment: &str,
) -> CoreResult<()> {
    for wait in waits(db, task, revision)? {
        if wait["node_id"] != node
            || wait["assignment_ref"] != assignment && wait["resumed_assignment"] != assignment
        {
            continue;
        }
        let delivered = match wait["status"].as_str() {
            Some("resuming") => wait["assignment_ref"] == assignment,
            Some("resumed" | "continued") => true,
            _ => false,
        };
        if !delivered || wait["producer_result"].is_null() {
            return refuse("worker_dependency_result_pending");
        }
    }
    Ok(())
}

pub fn resolve(
    db: &Transaction<'_>,
    identity: &Identity,
    channel: &str,
    args: &Value,
) -> CoreResult<Value> {
    let task = &identity.task;
    let id = field(args, "wait_id")?;
    let (state, revision) = domain::task_tx(db, task)?;
    let handed: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM runtime_events WHERE task_id=? AND type='DEPENDENCY_COORDINATOR_STARTED'
         AND json_extract(payload_json,'$.channel_id')=? AND json_extract(payload_json,'$.wait_id')=?
         AND json_extract(payload_json,'$.revision')=?)", (task, channel, id, revision), |r| r.get(0))?;
    if state != TaskState::Executing
        || identity.role != "coordinator"
        || identity.stage.as_deref() != Some(STAGE)
        || !handed
    {
        return refuse("dependency_handoff_not_expected");
    }
    request_tx(
        db,
        task,
        &format!("dependency:{id}"),
        field(args, "request_key")?,
        RESOLVE,
        args,
        || {
            let mut wait = waits(db, task, revision)?
                .into_iter()
                .find(|w| w["wait_id"] == id && w["decision"].is_null())
                .ok_or(CoreError::Refused("dependency_handoff_not_expected"))?;
            if !decision_open(db, &wait)?
                || super::super::automatic::held(db, task)?
                || domain::coordinator_stop_pending(db, task)?
            {
                return refuse("dependency_handoff_not_expected");
            }
            if args["expected_plan"] != plan_digest(db, task)? {
                return refuse("active_plan_changed");
            }
            let producer = field(args, "producer")?;
            if let Some(node) = args.get("new_step") {
                if node["id"] != producer
                    || scheduler::revision_nodes(db, task, revision)?
                        .iter()
                        .any(|(n, _)| n.id == producer)
                {
                    return refuse("dependency_handoff_new_step_exists");
                }
                super::super::plan::amend_active_tx(
                    db,
                    task,
                    &json!({
                        "expected_plan":args["expected_plan"],"source_request":id,
                        "changes":{"upsert_tasks":[node]},
                    }),
                )?;
            }
            let status: Option<String> = db.query_row(
            "SELECT status FROM runtime_nodes WHERE task_id=? AND revision=? AND node_id=? AND stage='execution'",
            (task, revision, producer), |r| r.get(0)).optional()?;
            if !matches!(status.as_deref(), Some("pending" | "running" | "completed")) {
                return refuse("dependency_handoff_producer_unavailable");
            }
            wait["producer"] = json!(producer);
            wait["decision"] = json!("linked");
            if status.as_deref() == Some("completed")
                && producer_result(db, task, revision, producer)?.is_none()
            {
                return refuse("dependency_handoff_producer_result_missing");
            }
            change_tx(db, &mut wait)?;
            let mut graph = scheduler::revision_nodes(db, task, revision)?
                .into_iter()
                .map(|(n, _)| n)
                .collect::<Vec<_>>();
            apply_edges(db, task, revision, &mut graph)?;
            scheduler::dependency_ready(&graph, "execution")?;
            Ok(json!({"wait_id":id,"revision":revision,"producer":producer,"status":"linked"}))
        },
    )
}

/// Supply earlier accepted results to normal worker recovery without replaying
/// a prompt or a command from a lost attempt.
pub fn retained_results(
    db: &Connection,
    task: &str,
    revision: i64,
    node: &str,
    assignment: &str,
) -> CoreResult<Vec<Value>> {
    let mut results = Vec::new();
    for wait in projection_tx(db, task)?.into_iter().rev() {
        if wait["kind"] != "dependency"
            || wait["revision"] != revision
            || wait["node_id"] != node
            || wait["assignment_ref"] == assignment
            || wait["resumed_assignment"] == assignment
            || wait["producer_result"].is_null()
        {
            continue;
        }
        let Some(current) = ready_result(db, task, revision, &wait)? else {
            continue;
        };
        if current == wait["producer_result"] && !results.contains(&current) {
            results.push(current);
        }
    }
    Ok(results)
}

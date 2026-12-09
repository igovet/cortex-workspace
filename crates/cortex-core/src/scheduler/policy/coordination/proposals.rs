use super::*;
use crate::scheduler::policy::proposal_scope;

const PROPOSED: &str = "SHARED_FILE_EDIT_PROPOSED";
const ACCEPTED: &str = "SHARED_FILE_EDIT_RESPONSIBILITY_TAKEN";
const HANDOFF: &str = "SHARED_FILE_EDIT_COORDINATOR_HANDOFF";
const MAX_PROPOSALS: u32 = 16;
const MAX_EDIT_BYTES: usize = 4000;
const PAGE_SIZE: usize = 4;

fn still_bound(db: &Connection, peer: &Value) -> CoreResult<bool> {
    let task = field(peer, "task_id")?;
    let assignment = field(peer, "assignment_ref")?;
    Ok(binding(db, task, assignment)?.as_ref() == Some(peer))
}

fn holder_covers(db: &Connection, task: &str, holder: &str, path: &str) -> CoreResult<bool> {
    let root = root_tx(db, task)?;
    if path == "." || canonical(path) != path {
        return refuse("invalid_shared_file_coordination");
    }
    let absolute = format!("{}/{}", root.trim_end_matches('/'), path);
    // The scheduler authorized this exact same-task handoff. A writer may have
    // entered its isolated checkout since the fallback assignment was claimed.
    Ok(holdings_tx(db)?.into_iter().any(|holding| {
        holding.task == task
            && holding.assignment.as_deref() == Some(holder)
            && holding.paths.iter().any(|held| overlaps(held, &absolute))
            && holding.root.as_deref().is_some_and(|root| {
                safe_path(root, path) && !std::path::Path::new(root).join(path).is_dir()
            })
    }))
}

fn recorded(db: &Connection, task: &str, id: &str, event: &str) -> CoreResult<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM runtime_events WHERE task_id=?1 AND type=?2
         AND json_extract(payload_json,'$.proposal_id')=?3)",
        (task, event, id),
        |r| r.get(0),
    )?)
}

fn public(proposal: &Value, caller: &Value, accepted: bool) -> Value {
    let outgoing = proposal["sender"] == *caller;
    let peer = &proposal[if outgoing { "holder" } else { "sender" }];
    json!({
        "proposal_id":proposal["proposal_id"], "path":proposal["path"], "edit":proposal["edit"],
        "direction":if outgoing { "outgoing" } else { "incoming" },
        "peer_assignment_ref":if outgoing {&proposal["holder_assignment_ref"]} else {&peer["assignment_ref"]},
        "status":if accepted { "responsibility_taken" } else if proposal["holder"].is_null() { "coordinator_pending" } else { "proposed" },
    })
}

pub(super) fn submit(db: &Transaction<'_>, caller: &Value, args: &Value) -> CoreResult<Value> {
    let task = field(caller, "task_id")?;
    let sender = field(caller, "assignment_ref")?;
    let path = field(args, "path")?;
    let edit = field(args, "edit")?;
    if path.chars().count() > 512
        || edit.len() > MAX_EDIT_BYTES
        || edit.trim().is_empty()
        || edit
            .chars()
            .any(|c| c.is_control() && !matches!(c, '\n' | '\r' | '\t'))
    {
        return refuse("invalid_shared_file_coordination");
    }
    let permitted = proposal_scope(db, task, sender)?
        .into_iter()
        .find(|f| f.path == path && f.holder_assignment != sender)
        .ok_or(CoreError::Refused("shared_file_proposal_scope_required"))?;
    let active_holder = binding(db, task, &permitted.holder_assignment)?;
    let holder = if active_holder.is_some()
        && holder_covers(db, task, &permitted.holder_assignment, path)?
    {
        active_holder
    } else {
        None
    };
    let prior_attempt = db.query_row(
        "SELECT attempt_id FROM delegation_provisioning WHERE task_id=?1 AND idempotency_key=?2",
        (task, &permitted.holder_assignment), |row| row.get::<_, String>(0),
    ).optional()?;
    let count: u32 = db.query_row(
        "SELECT count(*) FROM runtime_events WHERE task_id=?1 AND type=?2
         AND json_extract(payload_json,'$.sender.channel_id')=?3",
        (task, PROPOSED, field(caller, "channel_id")?),
        |r| r.get(0),
    )?;
    if count >= MAX_PROPOSALS {
        return refuse("shared_file_proposal_limit");
    }
    let proposal = json!({"proposal_id":format!("sfp_{}", uuid::Uuid::new_v4().simple()),
        "sender":caller,"holder":holder,"path":path,"edit":edit,
        "holder_assignment_ref":permitted.holder_assignment,"holder_attempt_id":prior_attempt});
    event_tx(db, task, PROPOSED, proposal.clone())?;
    Ok(public(&proposal, caller, false))
}

pub(super) fn take(db: &Transaction<'_>, caller: &Value, args: &Value) -> CoreResult<Value> {
    let task = field(caller, "task_id")?;
    let id = field(args, "proposal_id")?;
    let raw: Option<String> = db
        .query_row(
            "SELECT payload_json FROM runtime_events WHERE task_id=?1 AND type=?2
         AND json_extract(payload_json,'$.proposal_id')=?3
         AND json_extract(payload_json,'$.holder.channel_id')=?4",
            (task, PROPOSED, id, field(caller, "channel_id")?),
            |r| r.get(0),
        )
        .optional()?;
    let proposal: Value =
        serde_json::from_str(&raw.ok_or(CoreError::Refused("shared_file_proposal_not_found"))?)?;
    if proposal["holder"] != *caller || !still_bound(db, &proposal["sender"])? {
        return refuse("shared_file_proposal_not_found");
    }
    if !recorded(db, task, id, ACCEPTED)? {
        let holder = field(caller, "assignment_ref")?;
        let handed_off = recorded(db, task, id, HANDOFF)?;
        if handed_off || !holder_covers(db, task, holder, field(&proposal, "path")?)? {
            if !handed_off {
                event_tx(db, task, HANDOFF, json!({"proposal_id":id,"holder":caller}))?;
            }
            let mut item = public(&proposal, caller, false);
            item["status"] = json!("coordinator_pending");
            return Ok(item);
        }
        event_tx(
            db,
            task,
            ACCEPTED,
            json!({"proposal_id":id,"holder":caller}),
        )?;
    }
    Ok(public(&proposal, caller, true))
}

pub(super) fn list(db: &Connection, caller: &Value, args: &Value) -> CoreResult<Value> {
    let task = field(caller, "task_id")?;
    let channel = field(caller, "channel_id")?;
    let before = args.get("before_proposal_id").map(|_| -> CoreResult<i64> {
        db.query_row("SELECT id FROM runtime_events WHERE task_id=?1 AND type=?2
           AND json_extract(payload_json,'$.proposal_id')=?3
           AND ?4 IN (json_extract(payload_json,'$.sender.channel_id'),json_extract(payload_json,'$.holder.channel_id'))",
           (task, PROPOSED, field(args,"before_proposal_id")?, channel), |r| r.get(0))
            .optional()?.ok_or(CoreError::Refused("shared_file_proposal_not_found"))
    }).transpose()?;
    let rows = db.prepare("SELECT payload_json FROM runtime_events WHERE task_id=?1 AND type=?2
        AND ?3 IN (json_extract(payload_json,'$.sender.channel_id'),json_extract(payload_json,'$.holder.channel_id'))
        AND (?4 IS NULL OR id<?4) ORDER BY id DESC LIMIT ?5")?
        .query_map((task, PROPOSED, channel, before, (PAGE_SIZE + 1) as i64), |r| r.get::<_, String>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    let mut proposals = Vec::new();
    let mut last = Value::Null;
    for raw in rows.iter().take(PAGE_SIZE) {
        let proposal: Value = serde_json::from_str(raw)?;
        last = proposal["proposal_id"].clone();
        let peer = if proposal["sender"] == *caller {
            &proposal["holder"]
        } else if proposal["holder"] == *caller {
            &proposal["sender"]
        } else {
            continue;
        };
        let id = field(&proposal, "proposal_id")?;
        let taken = recorded(db, task, id, ACCEPTED)?;
        let mut item = public(&proposal, caller, taken);
        if !taken && (peer.is_null() || !still_bound(db, peer)? || recorded(db, task, id, HANDOFF)?)
        {
            if proposal["sender"] != *caller {
                continue;
            }
            item["status"] = json!("coordinator_pending");
        }
        proposals.push(item);
    }
    Ok(
        json!({"proposals":proposals,"next_before_proposal_id":if rows.len() > PAGE_SIZE {last} else {Value::Null}}),
    )
}

const PENDING: &str = " AND NOT EXISTS (
    SELECT 1 FROM runtime_events taken WHERE taken.task_id=e.task_id AND taken.type='SHARED_FILE_EDIT_RESPONSIBILITY_TAKEN'
      AND json_extract(taken.payload_json,'$.proposal_id')=json_extract(e.payload_json,'$.proposal_id')
) AND (
    json_extract(e.payload_json,'$.holder.channel_id') IS NULL OR EXISTS (
        SELECT 1 FROM runtime_events handoff WHERE handoff.task_id=e.task_id AND handoff.type='SHARED_FILE_EDIT_COORDINATOR_HANDOFF'
          AND json_extract(handoff.payload_json,'$.proposal_id')=json_extract(e.payload_json,'$.proposal_id')
    ) OR EXISTS (
        SELECT 1 FROM json_each(json_array('holder','sender')) side
        WHERE NOT EXISTS (
            SELECT 1 FROM runtime_nodes n JOIN runtime_tasks t USING(task_id)
            JOIN task_owners o USING(task_id)
            JOIN delegation_provisioning p ON p.task_id=n.task_id AND p.idempotency_key=n.assignment_ref
            JOIN trusted_channels c ON c.channel_id=p.channel_id AND c.task_id=n.task_id AND c.attempt_id=p.attempt_id
            WHERE n.task_id=e.task_id AND n.revision=t.revision AND t.state='EXECUTING'
              AND n.status='running' AND n.result_json IS NULL AND n.stage='execution'
              AND p.status='ready' AND p.owner_epoch=o.epoch AND c.owner_epoch=o.epoch
              AND c.role='worker' AND c.revoked_at IS NULL AND (c.expires_at IS NULL OR c.expires_at>?3)
              AND c.channel_id=json_extract(e.payload_json,'$.'||side.value||'.channel_id')
              AND p.attempt_id=json_extract(e.payload_json,'$.'||side.value||'.attempt_id')
              AND n.assignment_ref=json_extract(e.payload_json,'$.'||side.value||'.assignment_ref')
        )
    )
)";

pub fn handoff_pending(db: &Connection, task: &str) -> CoreResult<bool> {
    let query = format!(
        "SELECT EXISTS (SELECT 1 FROM runtime_events e WHERE e.task_id=?1 AND e.type=?2 {PENDING})"
    );
    Ok(db.query_row(&query, (task, PROPOSED, crate::now()), |row| row.get(0))?)
}

pub(super) fn handoffs(
    db: &Connection,
    identity: &Identity,
    channel: &str,
    args: &Value,
) -> CoreResult<Value> {
    let task = &identity.task;
    let current: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM trusted_channels c JOIN task_owners o USING(task_id)
         JOIN delegation_provisioning p ON p.task_id=c.task_id AND p.channel_id=c.channel_id AND p.attempt_id=c.attempt_id
         WHERE c.task_id=?1 AND c.channel_id=?2 AND c.attempt_id=?3 AND c.owner_epoch=?4 AND c.owner_epoch=o.epoch
           AND c.role='coordinator' AND c.revoked_at IS NULL AND (c.expires_at IS NULL OR c.expires_at>?5)
           AND p.role_id='orchestrator' AND p.status='ready' AND p.owner_epoch=o.epoch)",
        (task, channel, &identity.attempt, identity.epoch, crate::now()), |row| row.get(0),
    )?;
    if !current {
        return refuse("channel_authority_refused");
    }
    let before = args
        .get("before_proposal_id")
        .map(|_| -> CoreResult<i64> {
            db.query_row(
                "SELECT id FROM runtime_events WHERE task_id=?1 AND type=?2
           AND json_extract(payload_json,'$.proposal_id')=?3",
                (task, PROPOSED, field(args, "before_proposal_id")?),
                |r| r.get(0),
            )
            .optional()?
            .ok_or(CoreError::Refused("shared_file_proposal_not_found"))
        })
        .transpose()?;
    let query = format!(
        "SELECT payload_json FROM runtime_events e WHERE e.task_id=?1 AND e.type=?2
        AND (?4 IS NULL OR id<?4) {PENDING} ORDER BY id DESC LIMIT ?5"
    );
    let rows = db
        .prepare(&query)?
        .query_map(
            (task, PROPOSED, crate::now(), before, (PAGE_SIZE + 1) as i64),
            |r| r.get::<_, String>(0),
        )?
        .collect::<Result<Vec<_>, _>>()?;
    let mut proposals = Vec::new();
    for raw in rows.iter().take(PAGE_SIZE) {
        let proposal: Value = serde_json::from_str(raw)?;
        proposals.push(json!({"proposal_id":proposal["proposal_id"],"path":proposal["path"],
            "edit":proposal["edit"],"status":"coordinator_pending",
            "sender_assignment_ref":proposal["sender"]["assignment_ref"],"sender_attempt_id":proposal["sender"]["attempt_id"],
            "holder_assignment_ref":proposal["holder_assignment_ref"],"holder_attempt_id":proposal["holder_attempt_id"]}));
    }
    let next = if rows.len() > PAGE_SIZE {
        proposals[PAGE_SIZE - 1]["proposal_id"].clone()
    } else {
        Value::Null
    };
    Ok(json!({"proposals":proposals,"next_before_proposal_id":next}))
}

/// Return only currently actionable incoming IDs for this file on a direct read.
pub fn incoming_proposals(
    db: &Connection,
    task: &str,
    assignment: &str,
    channel: &str,
    path: &str,
) -> CoreResult<Vec<String>> {
    let Some(caller) =
        binding(db, task, assignment)?.filter(|caller| caller["channel_id"] == channel)
    else {
        return Ok(Vec::new());
    };
    let rows = db.prepare("SELECT payload_json FROM runtime_events e WHERE task_id=?1 AND type=?2
        AND json_extract(payload_json,'$.holder.channel_id')=?3
        AND json_extract(payload_json,'$.path')=?4
        AND NOT EXISTS (SELECT 1 FROM runtime_events taken WHERE taken.task_id=e.task_id AND taken.type IN (?5,?6)
            AND json_extract(taken.payload_json,'$.proposal_id')=json_extract(e.payload_json,'$.proposal_id'))
        ORDER BY id DESC LIMIT 16")?
        .query_map((task, PROPOSED, channel, path, ACCEPTED, HANDOFF), |r| r.get::<_, String>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    if !rows.is_empty() && !holder_covers(db, task, assignment, path)? {
        return Ok(Vec::new());
    }
    let mut ids = Vec::new();
    for raw in rows {
        let proposal: Value = serde_json::from_str(&raw)?;
        if proposal["holder"] == caller && still_bound(db, &proposal["sender"])? {
            ids.push(field(&proposal, "proposal_id")?.to_owned());
            if ids.len() == PAGE_SIZE {
                break;
            }
        }
    }
    Ok(ids)
}

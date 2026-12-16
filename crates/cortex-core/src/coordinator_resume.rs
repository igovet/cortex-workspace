//! Continue the task's main coordinator across ordinary, result and recovery turns. A saved engine
//! history grants no authority. The caller authenticates its new channel in the
//! claim transaction and configures the selected model and mode after loading.
use crate::{lifecycle, session_resume::CONFIGURED, CoreResult};
use rusqlite::{OptionalExtension, Transaction};
use serde_json::{json, Value};

const CLAIMED: &str = "COORDINATOR_SESSION_RESUME_CLAIMED";

#[derive(Debug, PartialEq)]
pub struct Candidate {
    pub session: String,
    pub model: String,
    /// The resumed turn needs the current coordinator instructions in full.
    pub instructions_changed: bool,
}

// Older configurations lack ordinary_coordinator. These markers were written
// atomically with channel issuance, even before session resume was supported.
fn special(db: &Transaction<'_>, task: &str, channel: &str) -> CoreResult<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM runtime_events WHERE task_id=? AND actor='runtime'
         AND type IN ('NATIVE_ACTIVE_STEER_CHANNEL','PEER_COORDINATOR_STARTED',
          'OWNER_DECISION_COORDINATOR_STARTED','HANDOFF_COORDINATOR_STARTED',
          'DEPENDENCY_COORDINATOR_STARTED','SHARED_CONFLICT_COORDINATOR_STARTED')
          AND json_extract(payload_json,'$.channel_id')=?)",
        (task, channel),
        |r| r.get(0),
    )?)
}

fn scope(db: &Transaction<'_>, task: &str, channel: &str) -> CoreResult<Option<String>> {
    Ok(db
        .query_row(
            "SELECT type FROM runtime_events WHERE task_id=? AND actor='runtime'
         AND type IN ('TECHNICAL_RECOVERY_CHANNEL','WORKER_RESULTS_CHANNEL')
         AND json_extract(payload_json,'$.channel_id')=?",
            (task, channel),
            |r| r.get(0),
        )
        .optional()?)
}

/// Within one starting channel only a recorded wait permits a retry. A crash
/// can prevent that record. A different channel may reclaim an unbound start
/// only after revocation and positive process settlement, with no delivery.
fn can_retry(
    db: &Transaction<'_>,
    task: &str,
    channel: &str,
    source: i64,
    session: &str,
    connection: &str,
) -> CoreResult<bool> {
    let claim: Option<i64> = db
        .query_row(
            "SELECT id FROM runtime_events
             WHERE task_id=? AND type=? AND actor='runtime' AND json_extract(payload_json,'$.source')=?
             ORDER BY id DESC LIMIT 1",
            (task, CLAIMED, source),
            |r| r.get(0),
        )
        .optional()?;
    let Some(claim) = claim else {
        return Ok(true);
    };
    Ok(db.query_row(
        "SELECT count(*)=1 FROM runtime_events e
         JOIN runtime_events s ON s.id=?3 AND s.task_id=e.task_id AND s.id<e.id
         JOIN trusted_channels c ON c.task_id=e.task_id AND c.channel_id=json_extract(e.payload_json,'$.channel_id')
         JOIN delegation_provisioning p ON p.task_id=c.task_id AND p.channel_id=c.channel_id
            AND p.attempt_id=c.attempt_id AND p.owner_epoch=c.owner_epoch
         JOIN capacity_reservations r ON r.task_id=c.task_id AND r.attempt_id=c.attempt_id
         WHERE e.task_id=?1 AND e.id=?2 AND json_extract(e.payload_json,'$.session')=?4
           AND json_extract(e.payload_json,'$.engine')=json_extract(s.payload_json,'$.engine')
           AND json_extract(e.payload_json,'$.from_channel_id')=json_extract(s.payload_json,'$.channel_id')
           AND c.channel_id!=json_extract(e.payload_json,'$.from_channel_id')
           AND c.role='coordinator' AND c.assignment_id IS NULL AND c.context_generation_id IS NULL
           AND p.role_id='orchestrator' AND p.idempotency_key='native:'||c.channel_id
           AND p.engine_session_ref IS NULL AND p.step='starting'
           AND p.instruction_delivery IS NULL AND p.assignment_id IS NULL
           AND r.kind='coordinator' AND r.connection_id=?6 AND r.assignment_ref IS NULL
           AND NOT EXISTS(SELECT 1 FROM capacity_reservations other
              WHERE other.task_id=c.task_id AND other.attempt_id=c.attempt_id AND other.reservation_id!=r.reservation_id)
           AND NOT EXISTS(SELECT 1 FROM attempt_process_registry a WHERE a.attempt_id=c.attempt_id
              AND (a.terminated_at IS NULL OR a.engine_session_ref IS NOT NULL OR a.task_id!=c.task_id))
           AND NOT EXISTS(SELECT 1 FROM runtime_events d WHERE d.task_id=c.task_id
              AND ((d.type='NATIVE_ATTEMPT_DELIVERY' AND json_extract(d.payload_json,'$.attempt')=c.attempt_id)
                OR (d.type IN ('NATIVE_SESSION_CONFIGURED','NATIVE_ACCESS_MODE_CONFIRMED','NATIVE_TURN_SETTLED')
                    AND json_extract(d.payload_json,'$.channel_id')=c.channel_id)))
           AND NOT EXISTS(SELECT 1 FROM context_generations g WHERE g.task_id=c.task_id
              AND instr(g.engine_session_ref,'native:'||c.attempt_id||':')=1)
           AND NOT EXISTS(SELECT 1 FROM capsule_deliveries d WHERE d.task_id=c.task_id
              AND instr(d.engine_session_ref,'native:'||c.attempt_id||':')=1)
           AND NOT EXISTS(SELECT 1 FROM runtime_requests q WHERE q.task_id=c.task_id
              AND q.actor IN (c.channel_id,p.idempotency_key))
           AND (
             (c.channel_id=?5 AND c.revoked_at IS NULL AND p.status='starting' AND r.state='reserved'
              AND (SELECT count(*) FROM runtime_events w WHERE w.task_id=c.task_id
                AND w.type='COORDINATOR_SESSION_WAITING' AND w.actor='runtime' AND w.id>e.id
                AND json_extract(w.payload_json,'$.channel_id')=c.channel_id
                AND json_extract(w.payload_json,'$.session')=?4)=1)
             OR (c.channel_id!=?5 AND c.revoked_at IS NOT NULL AND p.status='terminated'
               AND r.state='released' AND r.release_observation IN ('process_exited','no_engine_process','previous_boot')))",
        (task, claim, source, session, channel, connection),
        |r| r.get(0),
    )?)
}

/// Claim the source configuration before sending any engine request.
#[allow(clippy::too_many_arguments)]
pub fn claim_tx(
    db: &Transaction<'_>,
    task: &str,
    channel_id: &str,
    engine: &str,
    cwd: &str,
    worktree: Option<&str>,
    instructions_sha256: &str,
    read_only: bool,
    checkout: Option<&Value>,
    connection: &str,
) -> CoreResult<Result<Candidate, &'static str>> {
    let current: bool = db.query_row(
        "SELECT count(*)=1 FROM trusted_channels c
         JOIN task_owners o ON o.task_id=c.task_id AND o.epoch=c.owner_epoch
         JOIN delegation_provisioning p USING(task_id,channel_id,attempt_id,owner_epoch)
         JOIN capacity_reservations r USING(task_id,attempt_id)
         WHERE c.task_id=? AND c.channel_id=? AND c.role='coordinator' AND c.assignment_id IS NULL
           AND c.revoked_at IS NULL AND p.role_id='orchestrator' AND p.status='starting'
           AND p.engine_session_ref IS NULL AND r.kind='coordinator' AND r.state='reserved'
           AND r.connection_id=?",
        (task, channel_id, connection),
        |r| r.get(0),
    )?;
    if !current || special(db, task, channel_id)? {
        return Ok(Err("invalid_coordinator_channel"));
    }

    let mut statement = db.prepare(
        "SELECT e.id,c.channel_id,c.attempt_id,e.payload_json FROM runtime_events e
         JOIN trusted_channels c ON c.task_id=e.task_id AND c.channel_id=json_extract(e.payload_json,'$.channel_id')
         WHERE e.task_id=? AND e.type=? AND e.actor='runtime' AND c.role='coordinator'
           AND c.assignment_id IS NULL ORDER BY e.id DESC",
    )?;
    let mut rows = statement.query((task, CONFIGURED))?;
    let (source, previous, attempt, saved) = loop {
        let Some(row) = rows.next()? else {
            return Ok(Err("no_saved_session"));
        };
        let previous: String = row.get(1)?;
        if special(db, task, &previous)? {
            continue;
        }
        let saved: Value = serde_json::from_str(&row.get::<_, String>(3)?)?;
        // Earlier versions opened isolated recovery sessions. Only an explicit
        // binding written on the new route makes a recovery turn a predecessor.
        let main = match scope(db, task, &previous)?.as_deref() {
            Some("TECHNICAL_RECOVERY_CHANNEL") => saved["main_coordinator_recovery"] == true,
            Some("WORKER_RESULTS_CHANNEL") => saved["main_coordinator_worker_results"] == true,
            None => saved.get("ordinary_coordinator").is_none_or(|v| v == true),
            _ => false,
        };
        if !main {
            continue;
        }
        break (
            row.get::<_, i64>(0)?,
            previous,
            row.get::<_, String>(2)?,
            saved,
        );
    };
    let (Some(session), Some(model)) = (saved["session"].as_str(), saved["model"].as_str()) else {
        return Ok(Err("invalid_saved_session"));
    };
    if session.trim().is_empty()
        || model.trim().is_empty()
        || saved["engine_session_ref"] != format!("native:{attempt}:{session}")
        || saved.get("assignment") != Some(&Value::Null)
        || saved.get("profile") != Some(&Value::Null)
    {
        return Ok(Err("invalid_saved_session"));
    }
    if saved["engine"] != engine {
        return Ok(Err("engine_changed"));
    }
    if cwd.is_empty()
        || saved["cwd"] != cwd
        || saved.get("worktree") != Some(&json!(worktree))
        || !match (worktree, checkout, saved.get("checkout")) {
            (None, None, None) => true,
            (Some(id), Some(new), Some(old)) => {
                new["id"] == id
                    && new["root"] == cwd
                    && new["logical"].is_string()
                    && ["id", "root", "logical"].iter().all(|&k| old[k] == new[k])
            }
            _ => false,
        }
    {
        return Ok(Err("checkout_changed"));
    }
    if instructions_sha256.is_empty()
        || saved["instructions_sha256"]
            .as_str()
            .is_none_or(str::is_empty)
    {
        return Ok(Err("instructions_missing"));
    }
    let (settled, same_connection): (bool, bool) = db.query_row(
        "SELECT count(*)=1,coalesce(min(r.connection_id=?),0) FROM trusted_channels c
         JOIN delegation_provisioning p USING(task_id,channel_id,attempt_id)
         JOIN capacity_reservations r USING(task_id,attempt_id)
         WHERE c.task_id=? AND c.channel_id=? AND c.attempt_id=? AND c.revoked_at IS NOT NULL
           AND p.role_id='orchestrator' AND p.engine_session_ref=? AND p.status='terminated'
           AND r.kind='coordinator' AND r.state='released'
           AND r.release_observation IN ('process_exited','no_engine_process','previous_boot')",
        (connection, task, &previous, &attempt, session),
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    if !settled {
        return Ok(Err("predecessor_not_settled"));
    }
    if !same_connection {
        return Ok(Err("connection_changed"));
    }
    let access = crate::access::current(db, task)?;
    let confirmed: bool = db.query_row(
        "SELECT count(*)=1 AND min(json_extract(payload_json,'$.access') IS ?1
          AND json_extract(payload_json,'$.session') IS ?2) FROM runtime_events
         WHERE task_id=?3 AND type='NATIVE_ACCESS_MODE_CONFIRMED' AND actor='runtime'
          AND json_extract(payload_json,'$.channel_id')=?4 AND id<?5",
        (&access, session, task, &previous, source),
        |r| r.get(0),
    )?;
    if saved["read_only"] != read_only || !confirmed {
        return Ok(Err("access_changed"));
    }
    if !lifecycle::domain::coordinator_stop_commands_settled(db, task, &previous)?
        || lifecycle::effects::claim_blocked(
            db,
            task,
            &format!("native:{previous}"),
            Some(&attempt),
        )?
    {
        return Ok(Err("unresolved_effects"));
    }
    let used: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM runtime_events WHERE task_id=?1 AND actor='runtime'
         AND ((type=?2 AND json_extract(payload_json,'$.source')!=?3 AND json_extract(payload_json,'$.channel_id')=?4)
           OR (type=?5 AND id!=?3 AND json_extract(payload_json,'$.channel_id')=?8)
           OR (type=?5 AND id>?3 AND json_extract(payload_json,'$.session')=?6
               AND json_extract(payload_json,'$.engine')=?7)))",
        (task, CLAIMED, source, channel_id, CONFIGURED, session, engine, &previous),
        |r| r.get(0),
    )?;
    if used || !can_retry(db, task, channel_id, source, session, connection)? {
        return Ok(Err("session_already_continued"));
    }
    // Configuration precedes the first prompt. A restart in that gap must
    // preserve a pending instruction refresh, even if the digest now matches.
    let refresh_pending = saved["coordinator_instructions_refresh"] == true
        && !db.query_row::<bool, _, _>(
            "SELECT EXISTS(SELECT 1 FROM runtime_events WHERE task_id=? AND actor='runtime'
             AND type='NATIVE_TURN_SETTLED' AND json_extract(payload_json,'$.channel_id')=? AND id>?)",
            (task, &previous, source),
            |r| r.get(0),
        )?;
    lifecycle::event_tx(
        db,
        task,
        CLAIMED,
        json!({"source":source,"from_channel_id":previous,
        "channel_id":channel_id,"session":session,"engine":engine}),
    )?;
    Ok(Ok(Candidate {
        session: session.into(),
        model: model.into(),
        instructions_changed: refresh_pending
            || saved["instructions_sha256"] != instructions_sha256,
    }))
}

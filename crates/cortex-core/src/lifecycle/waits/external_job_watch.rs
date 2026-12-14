//! The watch form of an external-job wait: the runtime itself watches the producer's status
//! file for a long job. After the worker's turn ends, the node parks with no live engine
//! session (wait status `watching`, node back to pending with no assignment, held by the
//! scheduler like a parked dependency checkpoint). The runtime's own prober records
//! observations; only a terminal record, a changed status, a stale status source or the
//! safety deadline wakes the wait (`woken`), and the next claim of the node starts a fresh
//! attempt whose brief carries the retained observation (`continued`).
//!
//! A status source is stale when it still reads non-terminal but its newest record (by
//! the record's own timestamp, or the file's modification time) is older than the
//! watch's staleness limit (`stale_after_ms`, 10 minutes by default), counted from no
//! earlier than the moment the node parked. The usual cause is a status monitor that
//! died with the command or session that started it. The watch then wakes with
//! `status_stale` and records [`STALE_EVENT`], so a fresh attempt can check the job
//! directly or restart its producer. Repeated stale wakes of the same node back off (the
//! limit doubles per consecutive stale wake); after [`STALE_WAKE_LIMIT`] consecutive
//! stale wakes the runtime keeps polling the parked status source, without a new
//! worker, until a decisive observation or the original deadline.
use super::external_job::{record_tx, sanitize_reason};
use super::{change_tx, domain, event_tx, field, projection_tx};
use crate::{CoreError, CoreResult, TaskState};
use rusqlite::{Connection, Transaction};
use serde_json::{json, Value};

/// How often the runtime reads a parked watch's status file.
pub const PROBE_INTERVAL_MS: i64 = 60_000;
/// The safety deadline applied when the worker names none (7 days).
pub const DEFAULT_SECONDS: u64 = 604_800;
/// The longest safety deadline of one watch (14 days).
pub const MAX_SECONDS: u64 = 1_209_600;
/// The staleness limit applied when the worker names none (10 minutes).
pub const DEFAULT_STALE_AFTER_SECONDS: u64 = 600;
/// The shortest staleness limit of one watch.
pub const MIN_STALE_AFTER_SECONDS: u64 = 120;
/// The longest staleness limit of one watch (1 day).
pub const MAX_STALE_AFTER_SECONDS: u64 = 86_400;
/// Consecutive stale wakes of one node before read-only polling takes over.
pub const STALE_WAKE_LIMIT: i64 = 3;
/// The event of one stale wake.
pub const STALE_EVENT: &str = "EXTERNAL_JOB_WATCH_STALE";
/// The wake reason of a stale status source.
pub const STALE_REASON: &str = "status_stale";

fn watches(db: &Connection, task: &str, revision: i64) -> CoreResult<Vec<Value>> {
    Ok(projection_tx(db, task)?
        .into_iter()
        .filter(|w| w["kind"] == "external_job" && w["watch"] == true && w["revision"] == revision)
        .collect())
}

/// A parked watch stays valid while its task executes (or is paused by the owner) in the
/// same plan revision, is not stopped, and its node still waits for the watch.
pub(super) fn valid_tx(db: &Connection, wait: &Value) -> CoreResult<bool> {
    let task = field(wait, "task_id")?;
    let (state, revision) = domain::task_tx(db, task)?;
    if !matches!(state, TaskState::Executing | TaskState::Paused)
        || wait["revision"].as_i64() != Some(revision)
    {
        return Ok(false);
    }
    let stopped: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM task_stopped WHERE task_id=?)",
        [task],
        |r| r.get(0),
    )?;
    if stopped {
        return Ok(false);
    }
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM runtime_nodes WHERE task_id=? AND revision=? AND node_id=?
         AND status='pending' AND assignment_ref IS NULL AND result_json IS NULL)",
        (task, revision, field(wait, "node_id")?),
        |r| r.get(0),
    )?)
}

/// The time of one status record in epoch milliseconds: an RFC 3339 string, or epoch
/// seconds (below 10^10) or milliseconds.
pub fn record_time_ms(value: &Value) -> Option<i64> {
    match value {
        Value::String(text) => chrono::DateTime::parse_from_rfc3339(text)
            .ok()
            .map(|t| t.timestamp_millis()),
        Value::Number(n) => n.as_f64().filter(|n| n.is_finite() && *n > 0.0).map(|n| {
            if n < 1e10 {
                (n * 1_000.0) as i64
            } else {
                n as i64
            }
        }),
        _ => None,
    }
}

/// Consecutive stale wakes of the watch's node in its revision: those after the newest
/// non-stale wake of the node and after the newest Resume of a runtime pause.
fn stale_wakes(db: &Connection, wait: &Value) -> CoreResult<i64> {
    let task = field(wait, "task_id")?;
    let node = field(wait, "node_id")?;
    let revision = wait["revision"]
        .as_i64()
        .ok_or(CoreError::Refused("invalid_worker_wait"))?;
    let since = crate::lifecycle::runtime_pause::last_resume(db, task)?;
    Ok(db.query_row(
        "SELECT count(*) FROM runtime_events e WHERE e.task_id=?1 AND e.type=?2 AND e.id>?3
           AND json_extract(e.payload_json,'$.node')=?4 AND json_extract(e.payload_json,'$.revision')=?5
           AND e.id>coalesce((SELECT max(w.id) FROM runtime_events w WHERE w.task_id=?1
               AND w.type='EXTERNAL_JOB_WATCH_WOKEN' AND json_extract(w.payload_json,'$.node')=?4
               AND json_extract(w.payload_json,'$.revision')=?5
               AND json_extract(w.payload_json,'$.outcome')!='stale'),0)",
        rusqlite::params![task, STALE_EVENT, since, node, revision],
        |r| r.get(0),
    )?)
}

/// The staleness verdict of a non-terminal read: `Some((consecutive stale wakes so far,
/// limit applied))` when the source's newest record is older than the backed-off limit.
fn stale_source(
    db: &Connection,
    wait: &Value,
    source_ms: Option<i64>,
    now: i64,
) -> CoreResult<Option<(i64, i64)>> {
    let Some(source) = source_ms else {
        return Ok(None);
    };
    let base = wait["stale_after_ms"]
        .as_i64()
        .filter(|limit| *limit > 0)
        .unwrap_or(DEFAULT_STALE_AFTER_SECONDS as i64 * 1_000);
    let prior = stale_wakes(db, wait)?;
    let limit = base.saturating_mul(1 << prior.clamp(0, STALE_WAKE_LIMIT));
    // Backoff counts from the parking of this watch, so a renewed watch on an already old
    // source still waits out its whole (doubled) limit before it wakes again.
    let since = source.max(wait["parked_at_ms"].as_i64().unwrap_or(i64::MIN));
    Ok((now.saturating_sub(since) >= limit).then_some((prior, limit)))
}

/// Records one observation of a watch (the checks of the caller already hold). Pending and
/// running probes keep waiting; the first confirmed `running` is the baseline, a later
/// unconfirmed (pending) read is a changed status; a terminal record, a stale status
/// source (`source_ms`, see the module notes) or the safety deadline ends the wait.
pub(super) fn observe_tx(
    db: &Transaction<'_>,
    mut wait: Value,
    expected_probe: (i64, i64),
    state: &str,
    reason: Option<&str>,
    source_ms: Option<i64>,
    status_file: Option<(u32, String)>,
    now: i64,
) -> CoreResult<Option<Value>> {
    let matched_run = matches!(state, "running" | "success" | "failure");
    let deadline = wait["deadline_ms"]
        .as_i64()
        .ok_or(CoreError::Refused("invalid_worker_wait"))?;
    let mut stale = if now < deadline
        && wait["stale_polling"] != true
        && matches!(state, "pending" | "running")
    {
        stale_source(db, &wait, source_ms, now)?
    } else {
        None
    };
    // Keep the existing probe schedule and absolute deadline. An old timestamp
    // alone must not trigger another worker or freeze unrelated nodes.
    let mut started_polling = false;
    if let Some((prior, limit)) = stale {
        if prior >= STALE_WAKE_LIMIT {
            stale = None;
            if !(wait["watch_confirmed"] == true && state == "pending") {
                polling_notice_tx(db, &wait, prior, limit, now, deadline)?;
                wait["stale_polling"] = json!(true);
                started_polling = true;
            }
        }
    }
    let (state, reason) = if now >= deadline {
        ("deadline", Some("external_job_deadline".to_owned()))
    } else if state == "deadline" {
        return Ok(None);
    } else if stale.is_some() {
        ("stale", Some(STALE_REASON.to_owned()))
    } else {
        (state, sanitize_reason(reason))
    };
    let mut observation = json!({"state":state,"observed_at_ms":now});
    if let Some(reason) = &reason {
        observation["reason"] = json!(reason);
    }
    if let Some(source) = source_ms {
        observation["source_ms"] = json!(source);
    }
    if let Some((prior, limit)) = stale {
        observation["stale_wakes"] = json!(prior + 1);
        observation["stale_after_ms"] = json!(limit);
        event_tx(
            db,
            field(&wait, "task_id")?,
            STALE_EVENT,
            json!({"wait_id":wait["wait_id"],"node":wait["node_id"],"revision":wait["revision"],
                "job":wait["job"],"reason":STALE_REASON,"source_ms":source_ms,
                "stale_after_ms":limit,"stale_wakes":prior + 1,"observed_at_ms":now}),
        )?;
    }
    // The observation stored in `last_observation` stays comparable across probes (an
    // unchanged running read adds no event); the source time is kept on the outcome only.
    let source = observation
        .as_object_mut()
        .and_then(|o| o.remove("source_ms"));
    let confirmed = wait["watch_confirmed"] == true;
    let changed = confirmed && state == "pending";
    if !changed && matches!(state, "pending" | "running") {
        let next_probe = deadline.min(now.saturating_add(PROBE_INTERVAL_MS));
        let unchanged = wait["last_observation"]["state"] == observation["state"]
            && wait["last_observation"]["reason"] == observation["reason"]
            && (confirmed || state != "running");
        if state == "running" {
            wait["watch_confirmed"] = json!(true);
        }
        wait["last_observation"] = observation;
        wait["next_probe_ms"] = json!(next_probe);
        if unchanged && !started_polling {
            let (event, generation) = expected_probe;
            let generation = generation
                .checked_add(1)
                .ok_or(CoreError::Refused("invalid_worker_wait"))?;
            db.execute(
                "INSERT INTO external_job_poll_checkpoints(event_id,generation,observed_at_ms,next_probe_ms)
                 VALUES (?,?,?,?) ON CONFLICT(event_id) DO UPDATE SET
                 generation=excluded.generation, observed_at_ms=excluded.observed_at_ms,
                 next_probe_ms=excluded.next_probe_ms",
                (event, generation, now, next_probe),
            )?;
            wait["poll_generation"] = json!(generation);
            return Ok(Some(wait));
        }
        record_tx(db, &mut wait)?;
        return Ok(Some(wait));
    }
    let mut outcome = observation.clone();
    if let Some(source) = source {
        outcome["source_ms"] = source;
    }
    if changed {
        outcome["state"] = json!("changed");
        outcome["previous"] = json!("running");
        outcome["observed"] = json!(state);
    }
    wait["last_observation"] = observation;
    wait["next_probe_ms"] = Value::Null;
    outcome["job"] = wait["job"].clone();
    wait["external_job_outcome"] = outcome;
    let parked = wait["status"] == "watching";
    // This transition is fenced by the wait id and probe generation. Keep
    // every other byte, the index and existing mode bound to the parked
    // checkpoint. Claim, rebind and launch all verify the exact new bytes.
    if parked && matched_run && wait["checkout_checkpoint"]["version"] == 3 {
        if let Some((mode, sha256)) = status_file {
            let checkpoint = &wait["checkout_checkpoint"];
            let prior = &checkpoint["status_file"];
            let same_mode = if prior.is_null() {
                mode & !0o666 == 0
            } else {
                prior[0] == mode
            };
            if same_mode && checkpoint["status_path"] == wait["job"]["path"] {
                wait["checkout_checkpoint"]["status_file"] = json!([mode, sha256]);
            }
        }
    }
    wait["status"] = json!(if parked { "woken" } else { "ready" });
    record_tx(db, &mut wait)?;
    if parked {
        event_tx(
            db,
            field(&wait, "task_id")?,
            "EXTERNAL_JOB_WATCH_WOKEN",
            json!({"wait_id":wait["wait_id"],"node":wait["node_id"],
                "revision":wait["revision"],"outcome":wait["external_job_outcome"]["state"]}),
        )?;
    }
    Ok(Some(wait))
}

/// Recorded once with the watch, even when the observation itself is unchanged.
fn polling_notice_tx(
    db: &Transaction<'_>,
    wait: &Value,
    prior: i64,
    limit: i64,
    now: i64,
    deadline: i64,
) -> CoreResult<()> {
    let task = field(wait, "task_id")?;
    let node = field(wait, "node_id")?;
    let until = chrono::DateTime::from_timestamp_millis(deadline)
        .ok_or(CoreError::Refused("invalid_worker_wait"))?
        .format("%Y-%m-%d %H:%M:%S UTC");
    let text = if domain::task_language_tx(db, task)? == "ru" {
        format!("Статус внешней работы на шаге «{node}» давно не обновлялся. Cortex продолжит читать статус раз в минуту до изменения или до {until}. Повторный запуск из-за устаревшего статуса отключён.")
    } else {
        format!("The external job status for step “{node}” is stale. Cortex will keep checking it once a minute until it changes or {until}. A stale status alone will no longer restart the worker.")
    };
    let event = event_tx(
        db,
        task,
        "EXTERNAL_JOB_WATCH_POLLING",
        json!({"wait_id":wait["wait_id"],"node":node,"revision":wait["revision"],
            "stale_after_ms":limit,"stale_wakes":prior,"observed_at_ms":now,
            "deadline_ms":deadline,"next_probe_ms":deadline.min(now.saturating_add(PROBE_INTERVAL_MS))}),
    )?;
    crate::workspace::record_runtime_notice_tx(db, task, event, &text)
}

/// Parks the node of every open watch whose worker process has settled, so the node holds
/// no live session and no scheduler claim. A parked watch is never an ordinary retry.
pub fn park_settled(db: &Transaction<'_>, task: &str, channel: Option<&str>) -> CoreResult<()> {
    let (state, revision) = domain::task_tx(db, task)?;
    if state != TaskState::Executing {
        return Ok(());
    }
    for mut wait in watches(db, task, revision)? {
        if wait["status"] != "open" || channel.is_some_and(|c| wait["channel_id"] != c) {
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
        let Some(receipts) = super::dependency::settled_receipts(db, task, channel)? else {
            wait["status"] = json!("orphaned");
            wait["reason"] = json!("external_job_watch_effects_unsettled");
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
            Some((field(&wait, "probe_root")?, field(&wait["job"], "path")?)),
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
        super::domain::graph_attempt_tx(
            db,
            task,
            &assignment,
            "failed",
            Some("external_job_watch"),
        )?;
        let now = chrono::Utc::now().timestamp_millis();
        wait["status"] = json!("watching");
        wait["command_receipts"] = json!(receipts);
        wait["parked_at_ms"] = json!(now);
        wait["next_probe_ms"] = json!(now);
        change_tx(db, &mut wait)?;
        // Not a lost worker and not an ordinary retry: the owner-wait marker keeps it out
        // of every retry budget, and no previous_assignment keeps the next attempt clean.
        event_tx(
            db,
            task,
            "ASSIGNMENT_RETRIED",
            json!({
                "node":wait["node_id"],"revision":revision,"assignment_ref":assignment,
                "reason":"external_job_watch","wait_id":wait["wait_id"],
                "owner_wait_continuation":true,
            }),
        )?;
        event_tx(
            db,
            task,
            "EXTERNAL_JOB_WATCH_PARKED",
            json!({"wait_id":wait["wait_id"],"node":wait["node_id"],"revision":revision,
                "assignment_ref":assignment,"job":wait["job"],"deadline_ms":wait["deadline_ms"]}),
        )?;
    }
    Ok(())
}

/// Nodes the scheduler must not claim: their watch is still running.
pub fn holding_nodes(db: &Connection, task: &str, revision: i64) -> CoreResult<Vec<String>> {
    let mut nodes = Vec::new();
    for wait in watches(db, task, revision)? {
        if wait["status"] == "watching" {
            nodes.push(field(&wait, "node_id")?.to_owned());
        }
    }
    Ok(nodes)
}

/// Whether any watch is parked for the task's current revision.
pub fn parked(db: &Connection, task: &str) -> CoreResult<bool> {
    let (state, revision) = domain::task_tx(db, task)?;
    if !matches!(state, TaskState::Executing | TaskState::Paused) {
        return Ok(false);
    }
    Ok(!holding_nodes(db, task, revision)?.is_empty())
}

fn stale(db: &Connection, task: &str) -> CoreResult<Vec<Value>> {
    let mut stale = Vec::new();
    for wait in projection_tx(db, task)? {
        if wait["kind"] == "external_job"
            && wait["watch"] == true
            && matches!(wait["status"].as_str(), Some("watching" | "woken"))
            && !valid_tx(db, &wait)?
        {
            stale.push(wait);
        }
    }
    Ok(stale)
}

/// Whether a watch outlived its task, plan revision or node (a paused task keeps it).
pub fn has_stale(db: &Connection, task: &str) -> CoreResult<bool> {
    Ok(!stale(db, task)?.is_empty())
}

/// Ends the watches [`has_stale`] reports.
pub fn retire_stale_tx(db: &Transaction<'_>, task: &str) -> CoreResult<usize> {
    let mut retired = 0;
    for mut wait in stale(db, task)? {
        wait["status"] = json!("cancelled");
        wait["reason"] = json!("watch_retired");
        change_tx(db, &mut wait)?;
        retired += 1;
    }
    Ok(retired)
}

/// The parked watches whose probe is due at `now_ms`, and the earliest later probe.
pub fn due_probes(
    db: &Connection,
    task: &str,
    now_ms: i64,
) -> CoreResult<(Vec<Value>, Option<i64>)> {
    let (state, revision) = domain::task_tx(db, task)?;
    if state != TaskState::Executing {
        return Ok((Vec::new(), None));
    }
    let (mut due, mut next) = (Vec::new(), None::<i64>);
    for wait in watches(db, task, revision)? {
        if wait["status"] != "watching" {
            continue;
        }
        let at = wait["next_probe_ms"].as_i64().unwrap_or(0);
        if at <= now_ms {
            due.push(wait);
        } else {
            next = Some(next.map_or(at, |n: i64| n.min(at)));
        }
    }
    Ok((due, next))
}

/// Binds the woken watch to the attempt that claims its node and re-binds the retained
/// checkout, exactly like a resumed dependency checkpoint.
pub fn consume(
    db: &Transaction<'_>,
    task: &str,
    revision: i64,
    node: &str,
    assignment: &str,
) -> CoreResult<()> {
    for mut wait in watches(db, task, revision)? {
        if wait["status"] == "woken" && wait["node_id"] == node {
            wait["status"] = json!("continued");
            wait["resumed_assignment"] = json!(assignment);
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

/// The retained observation for the attempt that resumed the node.
pub fn continuation(
    db: &Connection,
    task: &str,
    revision: i64,
    node: &str,
    assignment: &str,
) -> CoreResult<Option<Value>> {
    Ok(watches(db, task, revision)?
        .into_iter()
        .rev()
        .find(|w| w["status"] == "continued" && w["node_id"] == node && w["resumed_assignment"] == assignment)
        .map(|mut w| json!({"wait_id":w["wait_id"],"job":w["job"],
            "outcome":w["external_job_outcome"],"last_observation":w["last_observation"],
            "command_receipts":crate::lifecycle::worker_checks::historical_commands(w["command_receipts"].take()),
            "instruction":"Cortex watched this external job while the node had no live session and started this attempt because of the retained outcome. Read it as the producer's stated status, verify with your own evidence, and continue the assignment. An outcome of state stale (reason status_stale) means the status file still read unfinished but stopped being updated, usually because the process writing it ended: check the job directly, and before another watch make sure the status file is written by the job itself or by a producer that outlives your attempt. Request another watch only if the job is still running and you have nothing else to do.",
            "command_receipts_eligibility":crate::lifecycle::worker_checks::EARLIER_ATTEMPT_RECEIPT_RULE,
        })))
}

/// The assignment whose retained checkout a parked watch keeps bound for its node.
pub fn parked_predecessor(
    db: &Connection,
    task: &str,
    revision: i64,
    node: &str,
) -> CoreResult<Option<String>> {
    Ok(watches(db, task, revision)?
        .iter()
        .rev()
        .find(|w| {
            matches!(w["status"].as_str(), Some("watching" | "woken")) && w["node_id"] == node
        })
        .and_then(|w| w["assignment_ref"].as_str().map(str::to_owned)))
}

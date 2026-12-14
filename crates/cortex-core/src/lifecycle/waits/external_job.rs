//! Durable observation of an existing external job by a trusted host reader.
use super::external_job_watch as watch;
use super::{domain, event_tx, field, projection_tx, request_tx, valid_tx};
use crate::{error::refuse, CoreError, CoreResult, TaskState};
use rusqlite::{Connection, OptionalExtension, Transaction};
use serde_json::{json, Value};

const PROBE_INTERVAL_MS: i64 = 2_000;
const MAX_TIMEOUT_SECONDS: u64 = 3_600;
/// The longest overall limit of one renewing wait (24 hours).
pub const MAX_OVERALL_SECONDS: u64 = 86_400;
/// The overall limit applied when the worker names none (6 hours).
pub const DEFAULT_OVERALL_SECONDS: u64 = 21_600;

fn bounded_id(value: &str) -> bool {
    !value.trim().is_empty() && value.chars().count() <= 128 && !value.chars().any(char::is_control)
}

fn relative_status_path(path: &str) -> bool {
    path.chars().count() <= 4096
        && !path.chars().any(char::is_control)
        && (path.ends_with(".json") || path.ends_with(".jsonl"))
        && path.split('/').all(|part| !matches!(part, "" | "." | ".."))
}

/// A probe reason is kept only when it is a short token without prose.
pub(super) fn sanitize_reason(given: Option<&str>) -> Option<String> {
    given
        .filter(|reason| {
            !reason.is_empty()
                && reason.len() <= 80
                && reason
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
        })
        .map(str::to_owned)
}

/// The event identifies the wait transition; the generation also fences
/// overlapping probes that started before a silent timing update.
pub fn external_job_probe_version(wait: &Value) -> CoreResult<(i64, i64)> {
    let event = wait["event_id"]
        .as_i64()
        .ok_or(CoreError::Refused("invalid_worker_wait"))?;
    Ok((event, wait["poll_generation"].as_i64().unwrap_or(0)))
}

/// Overlay only the timing for this exact open snapshot. Inspection of older
/// format-12 stores (before an Initialize open) uses the event on its own.
pub fn restore_external_job_poll(
    db: &Connection,
    event_id: i64,
    wait: &mut Value,
) -> CoreResult<()> {
    if wait["kind"] != "external_job"
        || !matches!(wait["status"].as_str(), Some("open" | "watching"))
    {
        return Ok(());
    }
    let installed: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='external_job_poll_checkpoints')",
        [],
        |row| row.get(0),
    )?;
    if !installed {
        return Ok(());
    }
    let checkpoint: Option<(i64, i64, i64)> = db
        .query_row(
            "SELECT generation,observed_at_ms,next_probe_ms FROM external_job_poll_checkpoints WHERE event_id=?",
            [event_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?;
    if let Some((generation, observed_at, next_probe)) = checkpoint {
        wait["poll_generation"] = json!(generation);
        wait["last_observation"]["observed_at_ms"] = json!(observed_at);
        wait["next_probe_ms"] = json!(next_probe);
    }
    Ok(())
}

pub(super) fn clear_poll_checkpoint_tx(db: &Transaction<'_>, wait: &mut Value) -> CoreResult<()> {
    if wait["kind"] == "external_job" && wait.get("poll_generation").is_some() {
        let (event, _) = external_job_probe_version(wait)?;
        db.execute(
            "DELETE FROM external_job_poll_checkpoints WHERE event_id=?",
            [event],
        )?;
        wait.as_object_mut().unwrap().remove("poll_generation");
    }
    Ok(())
}

pub(super) fn record_tx(db: &Transaction<'_>, wait: &mut Value) -> CoreResult<()> {
    let task = field(wait, "task_id")?.to_owned();
    clear_poll_checkpoint_tx(db, wait)?;
    wait.as_object_mut()
        .ok_or(CoreError::Refused("invalid_worker_wait"))?
        .remove("event_id");
    let event_id = event_tx(db, &task, "WORKER_WAIT_CHANGED", wait.clone())?;
    wait["event_id"] = json!(event_id);
    Ok(())
}

pub(super) fn exact_tx(
    db: &Transaction<'_>,
    task: &str,
    assignment: &str,
    wait_id: &str,
) -> CoreResult<Option<Value>> {
    let saved: Option<(i64, String)> = db.query_row(
        "SELECT id,payload_json FROM runtime_events WHERE task_id=? AND type='WORKER_WAIT_CHANGED'
         AND json_extract(payload_json,'$.wait_id')=? ORDER BY id DESC LIMIT 1",
        (task,wait_id), |row| Ok((row.get(0)?,row.get(1)?)),
    ).optional()?;
    let Some((id, payload)) = saved else {
        return Ok(None);
    };
    let mut wait: Value = serde_json::from_str(&payload)?;
    if wait["kind"] != "external_job" || wait["assignment_ref"] != assignment {
        return Ok(None);
    }
    wait["event_id"] = json!(id);
    restore_external_job_poll(db, id, &mut wait)?;
    Ok(Some(wait))
}

fn reply(wait: &Value) -> Value {
    let admissible = matches!(
        wait["status"].as_str(),
        Some("open" | "ready" | "resuming" | "watching" | "woken")
    );
    let outcome = &wait["external_job_outcome"];
    let state = if matches!(wait["status"].as_str(), Some("cancelled" | "orphaned")) {
        wait["status"].clone()
    } else if !outcome.is_null() {
        outcome["state"].clone()
    } else if admissible {
        json!("waiting")
    } else {
        wait["status"].clone()
    };
    let mut reply = json!({"state":state,"wait_id":wait["wait_id"],"job":wait["job"],
        "deadline_ms":wait["deadline_ms"],"next_probe_ms":wait["next_probe_ms"],
        "overall_deadline_ms":wait["overall_deadline_ms"].as_i64().map_or(wait["deadline_ms"].clone(), |o| json!(o)),
        "renewals":wait["renewals"].as_i64().unwrap_or(0)});
    if !outcome.is_null() {
        reply["external_job_outcome"] = outcome.clone();
    }
    if wait["watch"] == true {
        reply["watch"] = json!(true);
    }
    if state == "waiting" {
        reply["message"] = json!(if wait["watch"] == true {
            "End this turn. Cortex parks this assignment with no live session, watches the job itself, and starts a fresh attempt with the retained observation only on a terminal or changed status, when the status source stops updating, or at the safety deadline."
        } else {
            "End this turn. Cortex will resume the assignment with the retained external-job observation or deadline."
        });
    }
    reply
}

/// One observation window of `timeout_seconds` and nothing more: the model is woken
/// when it ends. [`request_external_job_renewing_tx`] is the renewing form.
pub fn request_external_job_tx(
    db: &Transaction<'_>,
    identity: &crate::channels::Identity,
    channel: &str,
    session: &str,
    path: &str,
    run_id: &str,
    key: &str,
    timeout_seconds: u64,
) -> CoreResult<Value> {
    request_external_job_renewing_tx(
        db,
        identity,
        channel,
        session,
        path,
        run_id,
        key,
        timeout_seconds,
        timeout_seconds,
    )
}

/// A wait whose window the runtime renews itself: while each probe at a window's end
/// still reads the job as `running`, the next window of `timeout_seconds` opens without
/// a model turn or a new assignment, up to `overall_seconds` from now (the overall
/// deadline, recorded as `overall_deadline_ms`). The model wakes on a terminal record, a
/// failed or unconfirmed (pending) observation at a window's end, or the overall deadline.
pub fn request_external_job_renewing_tx(
    db: &Transaction<'_>,
    identity: &crate::channels::Identity,
    channel: &str,
    session: &str,
    path: &str,
    run_id: &str,
    key: &str,
    timeout_seconds: u64,
    overall_seconds: u64,
) -> CoreResult<Value> {
    request_inner(
        db,
        identity,
        channel,
        session,
        path,
        run_id,
        key,
        timeout_seconds,
        overall_seconds,
        None,
    )
}

/// The watch form: the runtime itself watches the status file until a terminal or
/// changed status, a stale status source (no newer record for `stale_after_seconds`,
/// [`watch::MIN_STALE_AFTER_SECONDS`]..=[`watch::MAX_STALE_AFTER_SECONDS`]), or the
/// safety deadline (`safety_seconds`, at most [`watch::MAX_SECONDS`]), with no
/// per-window wake. After the worker's turn ends the node parks with no live session.
/// `probe_root` is the checkout the status path resolves in, recorded by the runtime for
/// its own prober.
pub fn request_external_job_watch_tx(
    db: &Transaction<'_>,
    identity: &crate::channels::Identity,
    channel: &str,
    session: &str,
    path: &str,
    run_id: &str,
    key: &str,
    safety_seconds: u64,
    stale_after_seconds: u64,
    probe_root: &str,
) -> CoreResult<Value> {
    if identity.stage.as_deref() != Some("execution")
        || probe_root.is_empty()
        || !(1..=watch::MAX_SECONDS).contains(&safety_seconds)
        || !(watch::MIN_STALE_AFTER_SECONDS..=watch::MAX_STALE_AFTER_SECONDS)
            .contains(&stale_after_seconds)
    {
        return refuse("invalid_external_job_wait");
    }
    request_inner(
        db,
        identity,
        channel,
        session,
        path,
        run_id,
        key,
        safety_seconds,
        safety_seconds,
        Some((probe_root, stale_after_seconds)),
    )
}

fn request_inner(
    db: &Transaction<'_>,
    identity: &crate::channels::Identity,
    channel: &str,
    session: &str,
    path: &str,
    run_id: &str,
    key: &str,
    timeout_seconds: u64,
    overall_seconds: u64,
    watch_root: Option<(&str, u64)>,
) -> CoreResult<Value> {
    if identity.role != "worker"
        || !matches!(identity.stage.as_deref(), Some("execution" | "review"))
    {
        return refuse("worker_required");
    }
    if identity.session.as_deref() != Some(session) {
        return refuse("stale_worker_authority");
    }
    if !relative_status_path(path)
        || !bounded_id(run_id)
        || (watch_root.is_none()
            && (!(1..=MAX_TIMEOUT_SECONDS).contains(&timeout_seconds)
                || !(timeout_seconds..=MAX_OVERALL_SECONDS).contains(&overall_seconds)))
    {
        return refuse("invalid_external_job_wait");
    }
    let task = &identity.task;
    let assignment = identity
        .assignment
        .as_deref()
        .ok_or(CoreError::Refused("worker_required"))?;
    let passive_observer = identity.stage.as_deref() == Some("execution")
        && (identity.read_only
            || crate::scheduler::policy::read_only(
                identity.profile.as_deref().unwrap_or(""),
                "execution",
            ));
    let (_, revision) = domain::task_tx(db, task)?;
    let node: String = db.query_row(
        "SELECT node_id FROM runtime_nodes WHERE task_id=? AND revision=? AND assignment_ref=?",
        (task, revision, assignment),
        |row| row.get(0),
    )?;
    let now = chrono::Utc::now().timestamp_millis();
    let mut wait = json!({"kind":"external_job","wait_id":format!("ww_{}", uuid::Uuid::new_v4().simple()),
        "task_id":task,"assignment_ref":assignment,"attempt_id":identity.attempt,"channel_id":channel,
        "owner_epoch":identity.epoch,"engine_session_ref":session,"revision":revision,"node_id":node,
        "created_at":crate::now(),"status":"open","job":{"path":path,"run_id":run_id},"last_observation":null,
        "deadline_ms":now + timeout_seconds as i64 * 1_000,"next_probe_ms":now,
        "window_ms":timeout_seconds as i64 * 1_000,
        "overall_deadline_ms":now + overall_seconds as i64 * 1_000,"renewals":0});
    if let Some((root, stale_after_seconds)) = watch_root {
        wait["watch"] = json!(true);
        wait["probe_root"] = json!(root);
        wait["probe_interval_ms"] = json!(watch::PROBE_INTERVAL_MS);
        wait["stale_after_ms"] = json!(stale_after_seconds as i64 * 1_000);
    }
    if !valid_tx(db, &wait)? {
        return refuse("stale_worker_authority");
    }
    let selected = request_tx(
        db,
        task,
        channel,
        key,
        "external_job_wait",
        &if watch_root.is_some() {
            json!({"path":path,"run_id":run_id,"watch":true,"overall_timeout_seconds":overall_seconds,
                "stale_after_seconds":watch_root.map(|(_, stale)| stale)})
        } else {
            json!({"path":path,"run_id":run_id,"timeout_seconds":timeout_seconds,
                "overall_timeout_seconds":overall_seconds})
        },
        || {
            let mut writer_needs_observer = false;
            for old in projection_tx(db, task)? {
                // A signal allows independent work, but its eventual delivery belongs
                // to this live assignment. A watch would discard that assignment.
                if watch_root.is_some()
                    && old["assignment_ref"] == assignment
                    && old["kind"] == "dependency"
                    && old["status"] == "signalled"
                {
                    return refuse("worker_dependency_result_pending");
                }
                if old["kind"] != "external_job"
                    || old["channel_id"] != channel
                    || old["job"] != wait["job"]
                {
                    continue;
                }
                // A deadline ends one observation window. Once delivery is
                // claimed, the next window needs a read-only observer; replaying
                // the old key still returns the earlier receipt. A writing
                // worker is told so instead of being reported a duplicate.
                if old["external_job_outcome"]["state"] == "deadline"
                    && matches!(old["status"].as_str(), Some("resuming" | "resumed"))
                {
                    writer_needs_observer |= !passive_observer;
                    continue;
                }
                return refuse("external_job_wait_already_requested");
            }
            if writer_needs_observer {
                return refuse("external_job_wait_requires_read_only_observer");
            }
            super::check_mutation_tx(db, task, assignment)?;
            record_tx(db, &mut wait)?;
            Ok(reply(&wait))
        },
    )?;
    let selected_id = field(&selected, "wait_id")?;
    let wait = exact_tx(db, task, assignment, selected_id)?
        .filter(|wait| {
            wait["channel_id"] == channel
                && wait["engine_session_ref"] == session
                && wait["revision"] == revision
        })
        .ok_or(CoreError::Refused("stale_worker_authority"))?;
    Ok(reply(&wait))
}

/// The trusted reader records one bounded status fact only if both the wait
/// event and its poll generation still match the snapshot used for the probe.
pub fn observe_external_job_tx(
    db: &Transaction<'_>,
    task: &str,
    assignment: &str,
    wait_id: &str,
    expected_probe: (i64, i64),
    state: &str,
    reason: Option<&str>,
) -> CoreResult<Option<Value>> {
    observe_external_job_source_tx(
        db,
        task,
        assignment,
        wait_id,
        expected_probe,
        state,
        reason,
        None,
    )
}

/// [`observe_external_job_tx`] with the time of the status source's newest record
/// (its own timestamp, or the file's modification time) in epoch milliseconds. A
/// watch whose non-terminal source has not been updated within its staleness limit
/// wakes with `status_stale` (see [`watch::observe_tx`]).
pub fn observe_external_job_source_tx(
    db: &Transaction<'_>,
    task: &str,
    assignment: &str,
    wait_id: &str,
    expected_probe: (i64, i64),
    state: &str,
    reason: Option<&str>,
    source_ms: Option<i64>,
) -> CoreResult<Option<Value>> {
    observe_external_job_probe_tx(
        db,
        task,
        assignment,
        wait_id,
        expected_probe,
        state,
        reason,
        source_ms,
        None,
    )
}

/// The trusted watch reader may also supply the mode and full SHA-256 of
/// the same status file snapshot from which it decoded the matching run.
pub fn observe_external_job_probe_tx(
    db: &Transaction<'_>,
    task: &str,
    assignment: &str,
    wait_id: &str,
    expected_probe: (i64, i64),
    state: &str,
    reason: Option<&str>,
    source_ms: Option<i64>,
    status_file: Option<(u32, String)>,
) -> CoreResult<Option<Value>> {
    observe_source_at_tx(
        db,
        task,
        assignment,
        wait_id,
        expected_probe,
        state,
        reason,
        source_ms,
        status_file,
        chrono::Utc::now().timestamp_millis(),
    )
}

#[cfg(test)]
fn observe_at_tx(
    db: &Transaction<'_>,
    task: &str,
    assignment: &str,
    wait_id: &str,
    expected_probe: (i64, i64),
    state: &str,
    reason: Option<&str>,
    now: i64,
) -> CoreResult<Option<Value>> {
    observe_source_at_tx(
        db,
        task,
        assignment,
        wait_id,
        expected_probe,
        state,
        reason,
        None,
        None,
        now,
    )
}

fn observe_source_at_tx(
    db: &Transaction<'_>,
    task: &str,
    assignment: &str,
    wait_id: &str,
    expected_probe: (i64, i64),
    state: &str,
    reason: Option<&str>,
    source_ms: Option<i64>,
    status_file: Option<(u32, String)>,
    now: i64,
) -> CoreResult<Option<Value>> {
    if !matches!(
        state,
        "pending" | "running" | "success" | "failure" | "error" | "deadline"
    ) {
        return refuse("invalid_external_job_observation");
    }
    let Some(mut wait) = exact_tx(db, task, assignment, wait_id)? else {
        return Ok(None);
    };
    let parked = wait["watch"] == true && wait["status"] == "watching";
    if wait["kind"] != "external_job"
        || !(wait["status"] == "open" || parked)
        || wait["wait_id"] != wait_id
        || external_job_probe_version(&wait)? != expected_probe
        || wait["continuation_required"] == true
        || domain::task_tx(db, task)?.0 == TaskState::Paused
        || !(if parked {
            watch::valid_tx(db, &wait)?
        } else {
            valid_tx(db, &wait)?
        })
    {
        return Ok(None);
    }
    if wait["watch"] == true {
        return watch::observe_tx(
            db,
            wait,
            expected_probe,
            state,
            reason,
            source_ms,
            status_file,
            now,
        );
    }
    let deadline = wait["deadline_ms"]
        .as_i64()
        .ok_or(CoreError::Refused("invalid_worker_wait"))?;
    // A renewing wait (an overall deadline beyond this window) keeps its window while
    // the job is confirmed running and reports a terminal or failed probe as it is; the
    // plain deadline outcome is for an unconfirmed job or the overall deadline.
    let overall = wait["overall_deadline_ms"].as_i64().unwrap_or(deadline);
    let renewable = now >= deadline && now < overall;
    let sanitized = sanitize_reason;
    let (state, reason) = if now >= deadline
        && !(renewable && matches!(state, "running" | "success" | "failure" | "error"))
    {
        ("deadline", Some("external_job_deadline".to_owned()))
    } else if state == "deadline" {
        return Ok(None);
    } else {
        (state, sanitized(reason))
    };
    let mut observation = json!({"state":state,"observed_at_ms":now});
    if let Some(reason) = reason {
        observation["reason"] = json!(reason);
    }
    if renewable && state == "running" {
        // The window ended with the job still running: open the next one in place.
        let window = wait["window_ms"]
            .as_i64()
            .filter(|window| *window > 0)
            .ok_or(CoreError::Refused("invalid_worker_wait"))?;
        let renewed = overall.min(now.saturating_add(window));
        wait["deadline_ms"] = json!(renewed);
        wait["renewals"] = json!(wait["renewals"].as_i64().unwrap_or(0).saturating_add(1));
        wait["next_probe_ms"] = json!(renewed.min(now.saturating_add(PROBE_INTERVAL_MS)));
        wait["last_observation"] = observation;
        record_tx(db, &mut wait)?;
        return Ok(Some(wait));
    }
    if matches!(state, "pending" | "running") {
        let next_probe = deadline.min(now.saturating_add(PROBE_INTERVAL_MS));
        let unchanged = wait["last_observation"]["state"] == observation["state"]
            && wait["last_observation"]["reason"] == observation["reason"];
        wait["last_observation"] = observation;
        wait["next_probe_ms"] = json!(next_probe);
        if unchanged {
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
    } else {
        wait["last_observation"] = observation.clone();
        wait["next_probe_ms"] = Value::Null;
        wait["status"] = json!("ready");
        observation["job"] = wait["job"].clone();
        wait["external_job_outcome"] = observation;
    }
    record_tx(db, &mut wait)?;
    Ok(Some(wait))
}

/// A replacement worker sees the retained external status from the same node
/// and revision. Old status is context only and grants no continuation.
pub fn external_job_wait_history(
    db: &Connection,
    task: &str,
    assignment: Option<&str>,
) -> CoreResult<Vec<Value>> {
    let mut rows = db.prepare(
        "SELECT w.id,w.payload_json FROM runtime_events w
         WHERE w.task_id=?1 AND w.type='WORKER_WAIT_CHANGED'
         AND json_extract(w.payload_json,'$.kind')='external_job'
         AND (?2 IS NULL OR EXISTS (
            SELECT 1 FROM runtime_nodes n JOIN runtime_tasks t USING(task_id)
            WHERE n.task_id=w.task_id AND n.revision=t.revision AND n.assignment_ref=?2
            AND n.node_id=json_extract(w.payload_json,'$.node_id')
            AND n.revision=json_extract(w.payload_json,'$.revision')))
         AND NOT EXISTS (
            SELECT 1 FROM runtime_events later WHERE later.task_id=w.task_id AND later.type=w.type
            AND later.id>w.id AND json_extract(later.payload_json,'$.wait_id')=json_extract(w.payload_json,'$.wait_id'))
         ORDER BY w.id DESC LIMIT 4",
    )?;
    let mut rows = rows.query((task, assignment))?;
    let mut history = Vec::new();
    while let Some(row) = rows.next()? {
        let mut wait: Value = serde_json::from_str(&row.get::<_, String>(1)?)?;
        restore_external_job_poll(db, row.get(0)?, &mut wait)?;
        history.push(json!({"job":wait["job"],"wait_state":wait["status"],
            "attempt":wait["attempt_id"],"deadline_ms":wait["deadline_ms"],
            "last_observation":wait["last_observation"],"outcome":wait["external_job_outcome"]}));
    }
    Ok(history)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::channels::Identity;

    fn connection() -> Connection {
        let db = Connection::open_in_memory().unwrap();
        seed(&db);
        db
    }

    fn seed(db: &Connection) {
        db.execute_batch(include_str!("../../store/schema.sql"))
            .unwrap();
        db.execute_batch("INSERT INTO tasks VALUES ('t','/project','now');
            INSERT INTO runtime_tasks(task_id,state,revision,goal,created_at,updated_at)
              VALUES ('t','EXECUTING',1,'work','now','now');
            INSERT INTO task_owners VALUES ('t','owner',1,'now');
            INSERT INTO runtime_nodes VALUES ('t',1,'n','worker-backend-dev','Work','[]','[]','execution','running','a',NULL);
            INSERT INTO delegation_provisioning(idempotency_key,task_id,attempt_id,role_id,step,status,channel_id,engine_session_ref,owner_epoch,created_at,updated_at)
              VALUES ('a','t','attempt','worker-backend-dev','ready','ready','channel','session',1,'now','now');
            INSERT INTO trusted_channels(channel_id,secret_hash,task_id,principal_thread_id,role,attempt_id,owner_epoch,issued_at,assignment_id)
              VALUES ('channel','fixture','t','thread','worker','attempt',1,'now','a');").unwrap();
    }

    fn worker(read_only: bool) -> Identity {
        Identity {
            task: "t".into(),
            attempt: "attempt".into(),
            principal: "thread".into(),
            epoch: 1,
            role: "worker".into(),
            profile: Some("worker-backend-dev".into()),
            stage: Some("execution".into()),
            read_only,
            assignment: Some("a".into()),
            session: Some("session".into()),
        }
    }

    fn request(db: &Transaction<'_>, path: &str, run: &str, key: &str) -> CoreResult<Value> {
        request_external_job_tx(db, &worker(true), "channel", "session", path, run, key, 5)
    }

    #[test]
    fn unchanged_external_polls_keep_a_bounded_event_history() {
        let mut db = connection();
        let db = db.transaction().unwrap();
        let original = request_external_job_tx(
            &db,
            &worker(true),
            "channel",
            "session",
            "ci/status.json",
            "run-41",
            "key",
            3600,
        )
        .unwrap();
        let wait_id = original["wait_id"].as_str().unwrap();
        let deadline = original["deadline_ms"].as_i64().unwrap();
        let mut wait = exact_tx(&db, "t", "a", wait_id).unwrap().unwrap();
        for index in 1..=1000 {
            let now = deadline - 3_600_000 + index * PROBE_INTERVAL_MS;
            wait = observe_at_tx(
                &db,
                "t",
                "a",
                wait_id,
                external_job_probe_version(&wait).unwrap(),
                "running",
                None,
                now,
            )
            .unwrap()
            .unwrap();
            assert_eq!(wait["last_observation"]["observed_at_ms"], now);
            assert_eq!(wait["next_probe_ms"], now + PROBE_INTERVAL_MS);
        }
        let count = |db: &Connection| {
            db.query_row(
                "SELECT count(*) FROM runtime_events WHERE task_id='t' AND type='WORKER_WAIT_CHANGED'",
                [],
                |row| row.get::<_, i64>(0),
            )
            .unwrap()
        };
        assert_eq!(count(&db), 2, "only opening and first running observation");
        let done = observe_at_tx(
            &db,
            "t",
            "a",
            wait_id,
            external_job_probe_version(&wait).unwrap(),
            "running",
            None,
            deadline,
        )
        .unwrap()
        .unwrap();
        assert_eq!(done["external_job_outcome"]["state"], "deadline");
        assert_eq!(count(&db), 3);
    }

    #[test]
    fn external_poll_generation_fences_stale_probes_across_reopen_and_transitions() {
        struct Scratch(std::path::PathBuf);
        impl Drop for Scratch {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let scratch = Scratch(std::env::temp_dir().join(format!(
            "cortex-external-poll-{}",
            uuid::Uuid::new_v4().simple()
        )));
        std::fs::create_dir(&scratch.0).unwrap();
        let path = scratch.0.join("state.db");
        let mut connection = Connection::open(&path).unwrap();
        seed(&connection);
        let db = connection.transaction().unwrap();
        let original = request(&db, "ci/status.json", "run-41", "key").unwrap();
        let wait_id = original["wait_id"].as_str().unwrap();
        let deadline = original["deadline_ms"].as_i64().unwrap();
        let opening = exact_tx(&db, "t", "a", wait_id).unwrap().unwrap();
        let observe = |db: &Transaction<'_>, wait: &Value, state, reason, now| {
            observe_at_tx(
                db,
                "t",
                "a",
                wait_id,
                external_job_probe_version(wait).unwrap(),
                state,
                reason,
                now,
            )
            .unwrap()
        };
        let pending = observe(&db, &opening, "pending", Some("missing"), deadline - 4999).unwrap();
        let revised = observe(
            &db,
            &pending,
            "pending",
            Some("different_run"),
            deadline - 4000,
        )
        .unwrap();
        assert_ne!(pending["event_id"], revised["event_id"]);
        assert_eq!(revised["last_observation"]["reason"], "different_run");
        let latest = observe(
            &db,
            &revised,
            "pending",
            Some("different_run"),
            deadline - 2200,
        )
        .unwrap();
        assert_eq!(latest["event_id"], revised["event_id"]);
        assert_ne!(
            external_job_probe_version(&latest).unwrap(),
            external_job_probe_version(&revised).unwrap()
        );
        assert_eq!(latest["next_probe_ms"], deadline - 200);
        db.commit().unwrap();
        drop(connection);

        let mut connection = Connection::open(&path).unwrap();
        let db = connection.transaction().unwrap();
        let retained = super::super::current_tx(&db, "t", "a").unwrap().unwrap();
        assert_eq!(retained, latest);
        assert_eq!(retained["deadline_ms"], deadline);
        assert_eq!(retained["next_probe_ms"], deadline - 200);
        assert_eq!(
            external_job_wait_history(&db, "t", Some("a")).unwrap()[0]["last_observation"],
            latest["last_observation"],
        );
        assert_eq!(
            request(&db, "ci/status.json", "run-41", "key").unwrap()["next_probe_ms"],
            deadline - 200
        );
        assert!(observe(&db, &revised, "success", None, deadline - 200).is_none());
        let running = observe(&db, &retained, "running", None, deadline - 200).unwrap();
        assert!(running["last_observation"].get("reason").is_none());
        assert_ne!(retained["event_id"], running["event_id"]);
        assert!(observe(&db, &retained, "failure", None, deadline - 199).is_none());
        // The schedule is now clamped at the same deadline. A newer
        // checkpoint at the same clock tick must still fence an older probe.
        let again = observe(&db, &running, "running", None, deadline - 199).unwrap();
        let newest = observe(&db, &again, "running", None, deadline - 199).unwrap();
        assert_eq!(again["next_probe_ms"], newest["next_probe_ms"]);
        assert_eq!(again["last_observation"], newest["last_observation"]);
        assert!(observe(&db, &again, "failure", None, deadline - 198).is_none());
        let success = observe(&db, &newest, "success", None, deadline - 198).unwrap();
        assert_eq!(success["status"], "ready");
        assert_eq!(success["external_job_outcome"]["state"], "success");
        assert!(observe(&db, &newest, "failure", None, deadline - 197).is_none());
        let checkpoints: i64 = db
            .query_row(
                "SELECT count(*) FROM external_job_poll_checkpoints",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(checkpoints, 0);
    }

    #[test]
    fn exact_event_cas_deadline_and_single_delivery() {
        let mut db = connection();
        let db = db.transaction().unwrap();
        for path in [
            "/status.json",
            "../status.json",
            "a//status.json",
            "status.txt",
        ] {
            assert_eq!(
                request(&db, path, "run-41", "bad").unwrap_err().code(),
                "invalid_external_job_wait"
            );
        }
        let original = request(&db, "ci/status.jsonl", "run-41", "key").unwrap();
        let wait_id = original["wait_id"].as_str().unwrap();
        let deadline = original["deadline_ms"].as_i64().unwrap();
        assert_eq!(
            request(&db, "ci/status.jsonl", "run-41", "key").unwrap(),
            original
        );
        assert_eq!(
            request(&db, "ci/status.jsonl", "run-42", "key")
                .unwrap_err()
                .code(),
            "payload_conflict"
        );
        assert_eq!(
            request(&db, "ci/status.jsonl", "run-41", "second")
                .unwrap_err()
                .code(),
            "external_job_wait_already_requested"
        );
        assert_eq!(
            super::super::check_mutation_tx(&db, "t", "a")
                .unwrap_err()
                .code(),
            "worker_waiting_for_external_job"
        );
        let first = external_job_probe_version(&exact_tx(&db, "t", "a", wait_id).unwrap().unwrap())
            .unwrap();
        assert!(observe_at_tx(
            &db,
            "t",
            "wrong",
            wait_id,
            first,
            "success",
            None,
            deadline - 3000
        )
        .unwrap()
        .is_none());
        let running = observe_at_tx(
            &db,
            "t",
            "a",
            wait_id,
            first,
            "running",
            None,
            deadline - 3000,
        )
        .unwrap()
        .unwrap();
        assert_eq!(running["next_probe_ms"], deadline - 1000);
        assert!(observe_at_tx(
            &db,
            "t",
            "a",
            wait_id,
            first,
            "success",
            None,
            deadline - 1000
        )
        .unwrap()
        .is_none());
        let event = external_job_probe_version(&running).unwrap();
        assert!(observe_at_tx(
            &db,
            "t",
            "a",
            wait_id,
            event,
            "deadline",
            None,
            deadline - 1
        )
        .unwrap()
        .is_none());
        let finished = observe_at_tx(&db, "t", "a", wait_id, event, "success", None, deadline)
            .unwrap()
            .unwrap();
        assert_eq!(finished["status"], "ready");
        assert_eq!(finished["external_job_outcome"]["state"], "deadline");
        assert_eq!(
            request(&db, "ci/status.jsonl", "run-41", "key").unwrap()["state"],
            "deadline"
        );
        let delivery = super::super::claim_tx(&db, "t", "a", "session")
            .unwrap()
            .unwrap();
        assert!(delivery["answer"].as_str().unwrap().contains("producer"));
        assert!(super::super::claim_tx(&db, "t", "a", "session")
            .unwrap()
            .is_none());
        let id = delivery["wait"]["delivery_id"].as_str().unwrap();
        let writer = request_external_job_tx(
            &db,
            &worker(false),
            "channel",
            "session",
            "ci/status.jsonl",
            "run-41",
            "writer-window",
            5,
        );
        assert_eq!(
            writer.unwrap_err().code(),
            "external_job_wait_requires_read_only_observer"
        );
        let next = request(&db, "ci/status.jsonl", "run-41", "next-window").unwrap();
        assert_eq!(next["state"], "waiting");
        assert_eq!(next["job"], original["job"]);
        assert_ne!(next["wait_id"], original["wait_id"]);
        assert_eq!(
            request(&db, "ci/status.jsonl", "run-41", "key").unwrap()["state"],
            "deadline"
        );
        assert_eq!(
            request(&db, "ci/status.jsonl", "run-41", "duplicate")
                .unwrap_err()
                .code(),
            "external_job_wait_already_requested"
        );
        assert!(super::super::finish_tx(&db, "t", wait_id, id, None).unwrap());
        assert!(!super::super::finish_tx(&db, "t", wait_id, id, None).unwrap());
    }

    #[test]
    fn revoked_or_rebound_sessions_cannot_record_or_replay_prior_results() {
        let mut db = connection();
        let db = db.transaction().unwrap();
        let original = request(&db, "ci/status.json", "run-41", "key").unwrap();
        let wait_id = original["wait_id"].as_str().unwrap();
        let deadline = original["deadline_ms"].as_i64().unwrap();
        let event = external_job_probe_version(&exact_tx(&db, "t", "a", wait_id).unwrap().unwrap())
            .unwrap();
        let ready = observe_at_tx(
            &db,
            "t",
            "a",
            wait_id,
            event,
            "success",
            Some("sensitive prose"),
            deadline - 1,
        )
        .unwrap()
        .unwrap();
        assert!(ready["external_job_outcome"].get("reason").is_none());

        let mut interrupted = ready;
        interrupted["owner_paused"] = json!(true);
        interrupted["continuation_required"] = json!(true);
        super::super::change_tx(&db, &mut interrupted).unwrap();
        db.execute(
            "UPDATE trusted_channels SET revoked_at='now' WHERE channel_id='channel'",
            [],
        )
        .unwrap();
        assert!(super::super::claim_tx(&db, "t", "a", "session")
            .unwrap()
            .is_none());
        assert_eq!(super::super::cancel_lost_tx(&db, "t").unwrap(), 1);
        assert_eq!(
            exact_tx(&db, "t", "a", wait_id).unwrap().unwrap()["status"],
            "cancelled"
        );
        assert_eq!(
            request(&db, "ci/status.json", "run-41", "key")
                .unwrap_err()
                .code(),
            "stale_worker_authority"
        );
        db.execute(
            "UPDATE runtime_nodes SET assignment_ref='replacement' WHERE assignment_ref='a'",
            [],
        )
        .unwrap();
        let history = external_job_wait_history(&db, "t", Some("replacement")).unwrap();
        assert_eq!(history[0]["job"]["run_id"], "run-41");
        assert_eq!(history[0]["wait_state"], "cancelled");
        assert_eq!(history[0]["outcome"]["state"], "success");
        assert!(external_job_wait_history(&db, "t", Some("other"))
            .unwrap()
            .is_empty());
    }

    fn renewing(db: &Transaction<'_>, key: &str, window: u64, overall: u64) -> CoreResult<Value> {
        request_external_job_renewing_tx(
            db,
            &worker(true),
            "channel",
            "session",
            "ci/status.json",
            "run-77",
            key,
            window,
            overall,
        )
    }

    fn events(db: &Connection, kind: &str) -> i64 {
        db.query_row(
            "SELECT count(*) FROM runtime_events WHERE task_id='t' AND type=?",
            [kind],
            |row| row.get(0),
        )
        .unwrap()
    }

    #[test]
    fn a_running_job_renews_its_window_without_waking_the_model() {
        let mut db = connection();
        let db = db.transaction().unwrap();
        let original = renewing(&db, "key", 5, 17).unwrap();
        assert_eq!(original["state"], "waiting");
        let wait_id = original["wait_id"].as_str().unwrap();
        let first_deadline = original["deadline_ms"].as_i64().unwrap();
        let overall = original["overall_deadline_ms"].as_i64().unwrap();
        assert_eq!(overall, first_deadline + 12_000);
        let mut wait = exact_tx(&db, "t", "a", wait_id).unwrap().unwrap();
        let observe = |wait: &Value, state: &str, now: i64| {
            observe_at_tx(
                &db,
                "t",
                "a",
                wait_id,
                external_job_probe_version(wait).unwrap(),
                state,
                None,
                now,
            )
            .unwrap()
            .unwrap()
        };
        wait = observe(&wait, "running", first_deadline - 1_000);
        // At the window's end the job is still running: the runtime renews the window.
        wait = observe(&wait, "running", first_deadline);
        assert_eq!(wait["status"], "open");
        assert_eq!(wait["deadline_ms"], first_deadline + 5_000);
        assert_eq!(wait["renewals"], 1);
        assert!(wait["external_job_outcome"].is_null());
        assert!(super::super::claim_tx(&db, "t", "a", "session")
            .unwrap()
            .is_none());
        assert_eq!(
            super::super::check_mutation_tx(&db, "t", "a")
                .unwrap_err()
                .code(),
            "worker_waiting_for_external_job"
        );
        let second_deadline = first_deadline + 5_000;
        wait = observe(&wait, "running", second_deadline);
        assert_eq!(wait["renewals"], 2);
        assert_eq!(wait["deadline_ms"], second_deadline + 5_000);
        // The last window is cut at the overall deadline.
        wait = observe(&wait, "running", second_deadline + 5_000);
        assert_eq!(wait["renewals"], 3);
        assert_eq!(wait["deadline_ms"], overall);
        // The overall deadline wakes the model with the deadline outcome.
        let done = observe(&wait, "running", overall);
        assert_eq!(done["status"], "ready");
        assert_eq!(done["external_job_outcome"]["state"], "deadline");
        assert_eq!(events(&db, "WORKER_WAIT_CHANGED"), 6);
    }

    #[test]
    fn a_window_end_without_a_running_job_wakes_the_model() {
        for (state, expected) in [
            ("pending", "deadline"),
            ("success", "success"),
            ("failure", "failure"),
            ("error", "error"),
        ] {
            let mut db = connection();
            let db = db.transaction().unwrap();
            let original = renewing(&db, "key", 5, 600).unwrap();
            let wait_id = original["wait_id"].as_str().unwrap();
            let deadline = original["deadline_ms"].as_i64().unwrap();
            let wait = exact_tx(&db, "t", "a", wait_id).unwrap().unwrap();
            let done = observe_at_tx(
                &db,
                "t",
                "a",
                wait_id,
                external_job_probe_version(&wait).unwrap(),
                state,
                Some("probe_failed"),
                deadline,
            )
            .unwrap()
            .unwrap();
            assert_eq!(done["status"], "ready", "{state}");
            assert_eq!(done["external_job_outcome"]["state"], expected, "{state}");
        }
    }

    #[test]
    fn the_overall_deadline_is_bounded_and_never_below_the_window() {
        let mut db = connection();
        let db = db.transaction().unwrap();
        for overall in [4, 86_401] {
            assert_eq!(
                renewing(&db, "bad", 5, overall).unwrap_err().code(),
                "invalid_external_job_wait"
            );
        }
        let legacy = request(&db, "ci/legacy.json", "run-1", "legacy").unwrap();
        assert_eq!(legacy["overall_deadline_ms"], legacy["deadline_ms"]);
    }

    fn watch(db: &Transaction<'_>, key: &str, safety: u64) -> CoreResult<Value> {
        request_external_job_watch_tx(
            db,
            &worker(false),
            "channel",
            "session",
            "ci/status.json",
            "run-9",
            key,
            safety,
            watch::DEFAULT_STALE_AFTER_SECONDS,
            "/project",
        )
    }

    fn open_watch(db: &Transaction<'_>) -> (String, i64, Value) {
        let original = watch(db, "watch", 7 * 86_400).unwrap();
        let wait_id = original["wait_id"].as_str().unwrap().to_owned();
        let deadline = original["deadline_ms"].as_i64().unwrap();
        let wait = exact_tx(db, "t", "a", &wait_id).unwrap().unwrap();
        (wait_id, deadline, wait)
    }

    fn watched(db: &Transaction<'_>, id: &str, wait: &Value, state: &str, now: i64) -> Value {
        observe_at_tx(
            db,
            "t",
            "a",
            id,
            external_job_probe_version(wait).unwrap(),
            state,
            Some("probe"),
            now,
        )
        .unwrap()
        .unwrap()
    }

    #[test]
    fn a_watch_is_bounded_and_records_the_runtime_probe_root() {
        let mut db = connection();
        let db = db.transaction().unwrap();
        for safety in [0, watch::MAX_SECONDS + 1] {
            assert_eq!(
                watch(&db, "bad", safety).unwrap_err().code(),
                "invalid_external_job_wait"
            );
        }
        let review = Identity {
            stage: Some("review".into()),
            ..worker(true)
        };
        assert_eq!(
            request_external_job_watch_tx(
                &db,
                &review,
                "channel",
                "session",
                "ci/status.json",
                "run-9",
                "k",
                60,
                600,
                "/project",
            )
            .unwrap_err()
            .code(),
            "invalid_external_job_wait"
        );
        assert_eq!(
            request_external_job_watch_tx(
                &db,
                &worker(false),
                "channel",
                "session",
                "ci/status.json",
                "run-9",
                "k",
                60,
                600,
                "",
            )
            .unwrap_err()
            .code(),
            "invalid_external_job_wait"
        );
        for stale in [
            watch::MIN_STALE_AFTER_SECONDS - 1,
            watch::MAX_STALE_AFTER_SECONDS + 1,
        ] {
            assert_eq!(
                request_external_job_watch_tx(
                    &db,
                    &worker(false),
                    "channel",
                    "session",
                    "ci/status.json",
                    "run-9",
                    "k",
                    60,
                    stale,
                    "/project",
                )
                .unwrap_err()
                .code(),
                "invalid_external_job_wait"
            );
        }
        // Defaults and the longest watch are accepted; there is no per-window renewal.
        assert_eq!(watch::DEFAULT_SECONDS, 7 * 86_400);
        assert_eq!(watch::MAX_SECONDS, 14 * 86_400);
        let (id, deadline, wait) = open_watch(&db);
        assert_eq!(wait["watch"], true);
        assert_eq!(wait["probe_root"], "/project");
        assert_eq!(wait["overall_deadline_ms"], deadline);
        assert_eq!(wait["window_ms"], 7 * 86_400_000);
        assert_eq!(wait["probe_interval_ms"], watch::PROBE_INTERVAL_MS);
        assert_eq!(wait["stale_after_ms"], 600_000);
        assert_eq!(
            request_external_job_watch_tx(
                &db,
                &worker(false),
                "channel",
                "session",
                "ci/status.json",
                "run-9",
                "watch",
                7 * 86_400,
                600,
                "/project",
            )
            .unwrap()["wait_id"],
            id
        );
        assert_eq!(
            super::super::check_mutation_tx(&db, "t", "a")
                .unwrap_err()
                .code(),
            "worker_waiting_for_external_job"
        );
    }

    #[test]
    fn a_watch_ignores_pending_and_running_reads_until_a_decisive_change() {
        let mut db = connection();
        let db = db.transaction().unwrap();
        let (id, deadline, mut wait) = open_watch(&db);
        let start = deadline - 7 * 86_400_000;
        // Unconfirmed, then confirmed running for six days at the slow cadence: the wait stays
        // open, never delivers, and unchanged reads add no events.
        wait = watched(&db, &id, &wait, "pending", start + 1_000);
        assert_eq!(
            wait["next_probe_ms"],
            start + 1_000 + watch::PROBE_INTERVAL_MS
        );
        let mut now = start + 61_000;
        wait = watched(&db, &id, &wait, "pending", now);
        wait = watched(&db, &id, &wait, "running", now + 60_000);
        assert_eq!(wait["watch_confirmed"], true);
        let before = events(&db, "WORKER_WAIT_CHANGED");
        for hour in 1..=(6 * 24) {
            now = start + hour * 3_600_000;
            wait = watched(&db, &id, &wait, "running", now);
            assert_eq!(wait["status"], "open", "hour {hour}");
            assert!(wait["external_job_outcome"].is_null());
        }
        assert_eq!(events(&db, "WORKER_WAIT_CHANGED"), before);
        assert!(super::super::claim_tx(&db, "t", "a", "session")
            .unwrap()
            .is_none());
        assert_eq!(wait["renewals"], 0);
    }

    #[test]
    fn a_watch_wakes_on_a_terminal_record_a_changed_status_or_its_safety_deadline() {
        for (observed, expected) in [
            ("success", "success"),
            ("failure", "failure"),
            ("error", "error"),
        ] {
            let mut db = connection();
            let db = db.transaction().unwrap();
            let (id, deadline, wait) = open_watch(&db);
            let done = watched(&db, &id, &wait, observed, deadline - 86_400_000);
            assert_eq!(done["status"], "ready");
            assert_eq!(done["external_job_outcome"]["state"], expected);
        }
        // A confirmed running job that no longer reads running is a changed status.
        let mut db = connection();
        let db = db.transaction().unwrap();
        let (id, deadline, wait) = open_watch(&db);
        let start = deadline - 7 * 86_400_000;
        let running = watched(&db, &id, &wait, "running", start + 1_000);
        let changed = watched(&db, &id, &running, "pending", start + 61_000);
        assert_eq!(changed["status"], "ready");
        assert_eq!(changed["external_job_outcome"]["state"], "changed");
        assert_eq!(changed["external_job_outcome"]["previous"], "running");
        assert_eq!(changed["external_job_outcome"]["observed"], "pending");
        // An unconfirmed job at the safety deadline wakes with the deadline outcome.
        let mut db = connection();
        let db = db.transaction().unwrap();
        let (id, deadline, wait) = open_watch(&db);
        let pending = watched(&db, &id, &wait, "pending", deadline - 61_000);
        let last = watched(&db, &id, &pending, "running", deadline - 1);
        assert_eq!(last["status"], "open");
        let done = watched(&db, &id, &last, "running", deadline);
        assert_eq!(done["status"], "ready");
        assert_eq!(done["external_job_outcome"]["state"], "deadline");
        let delivery = super::super::claim_tx(&db, "t", "a", "session")
            .unwrap()
            .unwrap();
        assert!(delivery["answer"].as_str().unwrap().contains("deadline"));
    }
}

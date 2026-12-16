//! Restart from durable checkpoints, never from an inferred process outcome.
use crate::native_runtime::Runtime;
use cortex_core::{
    lifecycle::{self, domain, waits},
    ownership::{self, OwnerEpoch},
    CoreError, CoreResult, TaskState,
};
use serde_json::{json, Value};
use std::{collections::BTreeMap, sync::Arc};

/// Runs one task's recovery writes inside a savepoint. A failure rolls back only
/// that task's writes and is returned to the caller, so one damaged or legacy task
/// can never fail the recovery (and the opening) of the whole project.
fn isolated<T>(
    db: &rusqlite::Transaction<'_>,
    body: impl FnOnce() -> CoreResult<T>,
) -> CoreResult<T> {
    db.execute_batch("SAVEPOINT native_recovery_task")?;
    match body() {
        Ok(value) => {
            db.execute_batch("RELEASE native_recovery_task")?;
            Ok(value)
        }
        Err(error) => {
            db.execute_batch("ROLLBACK TO native_recovery_task; RELEASE native_recovery_task")?;
            Err(error)
        }
    }
}

/// Whether the task has a runtime record. Runtime events reference it, so a task the
/// retired Python host ran before runtime records existed can never carry one.
fn runtime_record(db: &rusqlite::Transaction<'_>, task: &str) -> CoreResult<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM runtime_tasks WHERE task_id=?)",
        [task],
        |r| r.get(0),
    )?)
}

/// Records a settlement on the task's history when it has one. A task without a
/// runtime record keeps the evidence on the settled rows themselves (the terminated
/// provisioning status and the reservation's release observation).
fn settled_event_tx(db: &rusqlite::Transaction<'_>, task: &str, payload: Value) -> CoreResult<()> {
    if runtime_record(db, task)? {
        lifecycle::event_tx(db, task, "NATIVE_PROCESS_SETTLED", payload)?;
    }
    Ok(())
}

/// The process group and start time (`/proc/<pid>/stat` fields 5 and 22).
fn process_stat(pid: i64) -> Option<(i64, String)> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let fields: Vec<&str> = stat
        .get(stat.rfind(')')? + 1..)?
        .split_whitespace()
        .collect();
    Some((fields.get(2)?.parse().ok()?, (*fields.get(19)?).to_owned()))
}

/// Whether a process recorded in this boot may still run: its exact process (pid with
/// the recorded start time) or any member of its process group. Anything that cannot
/// be observed counts as running.
pub(crate) fn recorded_process_alive(pid: i64, pgid: i64, start: &str) -> bool {
    if pid <= 0 {
        return true;
    }
    if process_stat(pid).is_some_and(|(_, started)| started == start) {
        return true;
    }
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return true;
    };
    pgid > 0
        && entries.flatten().any(|e| {
            e.file_name()
                .to_str()
                .and_then(|n| n.parse::<i64>().ok())
                .and_then(process_stat)
                .is_some_and(|(group, _)| group == pgid)
        })
}

/// Process records of the retired Python host never received an end time when its
/// boot ended, so they kept old tasks "running" forever (Delete refused them). A
/// record from an earlier boot cannot name a live process; a record from this boot is
/// ended only when neither its exact process nor any member of its process group
/// still exists. The row itself keeps the evidence (`termination_reason`).
fn settle_registry_tx(
    db: &rusqlite::Transaction<'_>,
    boot: &str,
    failures: &mut Vec<(String, String)>,
) -> CoreResult<()> {
    let rows = db
        .prepare(
            "SELECT task_id,attempt_id,pid,pgid,start_ticks,boot_id FROM attempt_process_registry
             WHERE terminated_at IS NULL ORDER BY task_id,rowid",
        )?
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, i64>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, String>(5)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    let mut per_task: BTreeMap<String, Vec<(String, &'static str)>> = BTreeMap::new();
    for (task, attempt, pid, pgid, start, recorded_boot) in rows {
        let reason = if recorded_boot != boot {
            "previous_boot"
        } else if !recorded_process_alive(pid, pgid, &start) {
            "process_gone"
        } else {
            continue;
        };
        per_task.entry(task).or_default().push((attempt, reason));
    }
    for (task, ended) in per_task {
        let done = isolated(db, || {
            for (attempt, reason) in &ended {
                db.execute(
                    "UPDATE attempt_process_registry SET terminated_at=?,termination_reason=?
                     WHERE attempt_id=? AND task_id=? AND terminated_at IS NULL",
                    (cortex_core::now(), reason, attempt, &task),
                )?;
            }
            Ok(())
        });
        if let Err(error) = done {
            failures.push((task, error.code().to_owned()));
        }
    }
    Ok(())
}

/// The retired Python host left `failed`/`in_progress` worker rows whose session was
/// never created: no engine session, no process record, and either every capacity
/// reservation of the attempt already released by that host's own process
/// observation, or (`failed`) no capacity at all. No process of such an attempt can
/// run. This host never leaves a row like that: it releases a reservation and
/// terminates its provisioning row in one transaction, and never writes `failed`.
fn settle_released_unstarted_tx(
    db: &rusqlite::Transaction<'_>,
    failures: &mut Vec<(String, String)>,
) -> CoreResult<()> {
    let rows = db
        .prepare(
            "SELECT p.task_id,p.idempotency_key,p.status,p.attempt_id FROM delegation_provisioning p
             WHERE p.status!='terminated' AND p.engine_session_ref IS NULL
             AND NOT EXISTS(SELECT 1 FROM attempt_process_registry a WHERE a.attempt_id=p.attempt_id)
             AND NOT EXISTS(SELECT 1 FROM capacity_reservations r WHERE r.attempt_id=p.attempt_id AND r.state!='released')
             AND (EXISTS(SELECT 1 FROM capacity_reservations r WHERE r.attempt_id=p.attempt_id)
                OR p.status='failed')
             ORDER BY p.task_id,p.rowid",
        )?
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, Option<String>>(3)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    let mut per_task: BTreeMap<String, Vec<(String, String, Option<String>)>> = BTreeMap::new();
    for (task, key, status, attempt) in rows {
        per_task
            .entry(task)
            .or_default()
            .push((key, status, attempt));
    }
    for (task, rows) in per_task {
        let done = isolated(db, || {
            for (key, _, _) in &rows {
                db.execute(
                    "UPDATE delegation_provisioning SET status='terminated',updated_at=?
                     WHERE task_id=? AND idempotency_key=? AND status!='terminated'",
                    (cortex_core::now(), &task, key),
                )?;
            }
            let settled: Vec<Value> = rows
                .iter()
                .map(|(key, status, attempt)| {
                    json!({"delegation":key,"attempt":attempt,"previous_status":status})
                })
                .collect();
            settled_event_tx(
                db,
                &task,
                json!({"count":settled.len(),"delegations":settled,
                    "evidence":"no_engine_session_or_process_and_capacity_released"}),
            )
        });
        if let Err(error) = done {
            failures.push((task, error.code().to_owned()));
        }
    }
    Ok(())
}

/// A delegation left non-terminated (e.g. `ambiguous` by the retired Python host)
/// whose every registered process has terminated or belongs to an earlier boot
/// cannot have a live process: settle it with that evidence. A delegation with no
/// registered process is left to the other rules (fail-closed).
fn settle_registered_tx(
    db: &rusqlite::Transaction<'_>,
    boot: &str,
    failures: &mut Vec<(String, String)>,
) -> CoreResult<()> {
    let gone = db
        .prepare(
            "SELECT p.task_id,p.idempotency_key,p.status FROM delegation_provisioning p
             WHERE p.status!='terminated' AND p.attempt_id IS NOT NULL
             AND EXISTS(SELECT 1 FROM attempt_process_registry r WHERE r.attempt_id=p.attempt_id)
             AND NOT EXISTS(SELECT 1 FROM attempt_process_registry r WHERE r.attempt_id=p.attempt_id
                 AND r.terminated_at IS NULL AND r.boot_id=?)
             ORDER BY p.task_id,p.rowid",
        )?
        .query_map([boot], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    let mut per_task: BTreeMap<String, Vec<(String, String)>> = BTreeMap::new();
    for (task, key, status) in gone {
        per_task.entry(task).or_default().push((key, status));
    }
    for (task, rows) in per_task {
        let done = isolated(db, || {
            for (key, _) in &rows {
                db.execute(
                    "UPDATE delegation_provisioning SET status='terminated',updated_at=? WHERE idempotency_key=? AND task_id=?",
                    (cortex_core::now(), key, &task),
                )?;
            }
            let settled: Vec<Value> = rows
                .iter()
                .map(|(key, status)| json!({"delegation":key,"previous_status":status}))
                .collect();
            settled_event_tx(
                db,
                &task,
                json!({"count":settled.len(),"delegations":settled,
                    "evidence":"registered_processes_terminated_or_previous_boot"}),
            )
        });
        if let Err(error) = done {
            failures.push((task, error.code().to_owned()));
        }
    }
    Ok(())
}

/// A finished desktop task the retired Python host ran was never adopted (adoption
/// only ever took unfinished tasks), so every owner action on it (Request changes,
/// a message, Continue, Retry, Close) was refused as an invalid binding. Adopt it the
/// same way, without replaying anything: a new owner epoch fences the old host and the
/// execution follows it. Only a task whose execution binding is otherwise valid (same
/// owner epoch, session and project root) is adopted.
fn adopt_finished_tx(
    db: &rusqlite::Transaction<'_>,
    failures: &mut Vec<(String, String)>,
) -> CoreResult<()> {
    let rows = db
        .prepare(
            "SELECT r.task_id,r.state,o.owner_ref,o.epoch FROM runtime_tasks r
             JOIN task_owners o ON o.task_id=r.task_id
             JOIN tasks base ON base.id=r.task_id
             JOIN workspace_executions e ON e.runtime_task_id=r.task_id AND e.owner_epoch=o.epoch
             JOIN acp_host_sessions h ON h.session_id=e.acp_session_id AND h.task_id=r.task_id
                AND h.project_root=base.project_root
             WHERE r.state IN ('COMPLETED','CANCELLED','FAILED')
             AND NOT EXISTS(SELECT 1 FROM runtime_events v WHERE v.task_id=r.task_id
                AND v.type IN ('TASK_CREATED','NATIVE_TASK_ADOPTED')
                AND json_extract(v.payload_json,'$.execution_host')='rust')
             ORDER BY r.rowid",
        )?
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, i64>(3)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    for (task, state, owner, epoch) in rows {
        let done = isolated(db, || {
            let adopted = ownership::acquire_tx(db, &task, "native-recovery", Some(epoch))?;
            lifecycle::event_tx(
                db,
                &task,
                "NATIVE_TASK_ADOPTED",
                json!({"execution_host":"rust","previous_host":"python","previous_owner":owner,
                    "previous_epoch":epoch,"owner_epoch":adopted.epoch,"replayed":false,
                    "finished":true,"state":state}),
            )?;
            db.execute(
                "UPDATE workspace_executions SET owner_epoch=?,version=version+1
                 WHERE runtime_task_id=? AND owner_epoch=?",
                (adopted.epoch, &task, epoch),
            )?;
            Ok(())
        });
        if let Err(error) = done {
            failures.push((task, error.code().to_owned()));
        }
    }
    Ok(())
}

/// Releases one attempt's delegation rows and capacity reservations with an
/// explicit observation. Only called with positive evidence that no process of
/// the attempt can still run.
fn release_attempt_tx(
    db: &rusqlite::Transaction<'_>,
    task: &str,
    attempt: &str,
    observation: &str,
) -> CoreResult<bool> {
    use rusqlite::OptionalExtension;
    let channel: Option<String> = db
        .query_row(
            "SELECT json_extract(payload_json,'$.worker_channel') FROM runtime_events
         WHERE task_id=? AND type='WORKER_STOPPED_BY_COORDINATOR'
           AND json_extract(payload_json,'$.attempt')=? ORDER BY id DESC LIMIT 1",
            (task, attempt),
            |r| r.get(0),
        )
        .optional()?;
    // An absent engine is not proof that its supervised commands stopped.
    if let Some(channel) = channel {
        if !domain::coordinator_stop_commands_settled(db, task, &channel)? {
            return Ok(false);
        }
    }
    db.execute(
        "UPDATE delegation_provisioning SET status='terminated',updated_at=?
         WHERE task_id=? AND attempt_id=? AND status!='terminated'",
        (cortex_core::now(), task, attempt),
    )?;
    db.execute(
        "UPDATE capacity_reservations SET state='released',release_observation=?,updated_at=?
         WHERE task_id=? AND attempt_id=? AND state!='released'",
        (observation, cortex_core::now(), task, attempt),
    )?;
    Ok(true)
}

/// A session start that failed before its engine was launched never had an engine
/// process. Earlier builds recorded such a failure as an unknown observation, so the
/// attempt stayed `ambiguous` forever and every later control, continuation and
/// deletion of the task was refused. The durable evidence is the session's own
/// `NATIVE_SESSION_START_FAILED` event, bound to the exact channel:
///
/// - phase `broker`: nothing was started at all;
/// - phase `launch` or `external_mcp` with `authority_refused`/`invalid_arguments`:
///   a policy refusal before the engine launch. `Engine::launch` refuses that way
///   only before it spawns; the current host attaches external servers without
///   failing (a server is withheld instead), so an `external_mcp` refusal is the
///   earlier hosts' pre-launch attachment refusal, after which that host had
///   already stopped any external server it started (process-group kill).
///
/// The session must never have been bound (`engine_session_ref` absent) and the
/// channel must have no other activity. Any other start failure (for example an
/// `io_error`, or any phase after the launch) keeps the attempt fail-closed.
fn settle_unlaunched_tx(
    db: &rusqlite::Transaction<'_>,
    failures: &mut Vec<(String, String)>,
) -> CoreResult<()> {
    let rows = db
        .prepare(
            "SELECT p.task_id,p.idempotency_key,p.status,p.attempt_id,
                json_extract(e.payload_json,'$.phase'),json_extract(e.payload_json,'$.error')
             FROM delegation_provisioning p
             JOIN runtime_events e ON e.task_id=p.task_id AND e.type='NATIVE_SESSION_START_FAILED'
                AND json_extract(e.payload_json,'$.channel_id')=p.channel_id
             WHERE p.status!='terminated' AND p.channel_id IS NOT NULL AND p.attempt_id IS NOT NULL
             AND p.engine_session_ref IS NULL
             AND (json_extract(e.payload_json,'$.phase')='broker'
                OR (json_extract(e.payload_json,'$.phase') IN ('launch','external_mcp')
                    AND json_extract(e.payload_json,'$.error') IN ('authority_refused','invalid_arguments')))
             AND (SELECT count(*) FROM runtime_events f WHERE f.task_id=p.task_id
                AND f.type='NATIVE_SESSION_START_FAILED'
                AND json_extract(f.payload_json,'$.channel_id')=p.channel_id)=1
             AND NOT EXISTS(SELECT 1 FROM runtime_events x WHERE x.task_id=p.task_id
                AND json_extract(x.payload_json,'$.channel_id')=p.channel_id
                AND x.type NOT IN ('NATIVE_SESSION_START_FAILED','NATIVE_EXTERNAL_MCP_WITHHELD'))
             ORDER BY p.rowid",
        )?
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, Option<String>>(4)?,
                r.get::<_, Option<String>>(5)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    let mut per_task: BTreeMap<
        String,
        Vec<(String, String, String, Option<String>, Option<String>)>,
    > = BTreeMap::new();
    for (task, key, status, attempt, phase, error) in rows {
        per_task
            .entry(task)
            .or_default()
            .push((key, status, attempt, phase, error));
    }
    for (task, rows) in per_task {
        let done = isolated(db, || {
            let mut settled = Vec::new();
            for (key, status, attempt, phase, error) in &rows {
                if release_attempt_tx(db, &task, attempt, "never_launched")? {
                    settled.push(json!({"delegation":key,"attempt":attempt,
                        "previous_status":status,"phase":phase,"error":error}));
                }
            }
            if !settled.is_empty() {
                settled_event_tx(
                    db,
                    &task,
                    json!({"count":settled.len(),"delegations":settled,
                        "evidence":"session_start_failed_before_engine_launch"}),
                )?;
            }
            Ok(())
        });
        if let Err(error) = done {
            failures.push((task, error.code().to_owned()));
        }
    }
    Ok(())
}

/// Whether `cmdline` (NUL-separated) is an ACP engine adapter Cortex launches, a
/// process of its session (the Codex App Server Cortex runs, or anything handed a
/// session's MCP relay endpoint, which names a `cortex-mcp-` broker directory), or
/// OpenCode.
fn engine_command(cmdline: &[u8]) -> bool {
    cmdline
        .split(|b| *b == 0)
        .filter(|a| !a.is_empty())
        .any(|arg| {
            let arg = String::from_utf8_lossy(arg);
            arg.contains("codex-acp")
                || arg.contains("claude-agent-acp")
                || arg.contains("--native-codex-runtime")
                || arg.contains("/cortex-mcp-")
                || std::path::Path::new(arg.as_ref())
                    .file_name()
                    .is_some_and(|n| n == "opencode")
        })
}

/// Whether any process of this user other than this service could be an engine
/// session (or one of its processes) working in one of `roots`. Every engine session
/// is launched with the project root as its working directory (`dispatch` refuses any
/// other), and its relays and App Server inherit it. A process whose command line or
/// working directory cannot be read is counted (fail-closed); a process that exited
/// or is a zombie cannot act and is not. An unreadable process table counts. Decisions
/// use [`fence_scan`], which applies these same rules and keeps what held them; this
/// early-exit form is the reference the unit tests compare it with.
#[cfg(test)]
fn engine_process_in(proc_root: &std::path::Path, roots: &[std::path::PathBuf]) -> bool {
    visit_engine_candidates(proc_root, roots, |_, _| true).unwrap_or(true)
}

/// A process the scan cannot rule out, with the reason it was kept (a fixed label and
/// an errno only: never an argument, a path or an environment variable).
#[derive(Clone, Debug)]
struct Candidate {
    pid: u32,
    /// Whether some read about it was refused (so it may be an old peer of the project).
    opaque: bool,
    why: &'static str,
    errno: Option<i32>,
    /// The start identity the peer registry named for this pid, when the scan took the
    /// candidate from a registry. A registry identity is a claim, never an observation.
    expected: Option<String>,
    /// The `/proc/<pid>/stat` field 22 the scan itself read while it decided, or
    /// `None` (unobserved) when that read failed. Captured with the decision and never read
    /// again by bare pid: a later read could meet a process that reused the pid.
    observed: Option<String>,
    /// Kernel `comm` name read next to `observed` and kept only when the pid still had
    /// that start identity afterwards (`?` otherwise).
    comm: String,
}

impl Candidate {
    fn new(pid: u32, opaque: bool, why: &'static str, errno: Option<i32>) -> Self {
        Self {
            pid,
            opaque,
            why,
            errno,
            expected: None,
            observed: None,
            comm: "?".to_owned(),
        }
    }

    /// Attach the identity this decision saw: the registered one (when there is one) and
    /// the start identity the scan itself observed (`None` when it could not).
    fn identified(
        mut self,
        proc_root: &std::path::Path,
        expected: Option<&str>,
        observed: Option<String>,
    ) -> Self {
        self.expected = expected.map(str::to_owned);
        if let Some(start) = &observed {
            self.comm = comm_while(proc_root, self.pid, start);
        }
        self.observed = observed;
        self
    }
}

// Return early when the visitor accepts a candidate. Keep an unreadable process
// table distinct from an opaque candidate with a known PID.
#[cfg(test)]
fn visit_engine_candidates(
    proc_root: &std::path::Path,
    roots: &[std::path::PathBuf],
    mut visit: impl FnMut(u32, bool) -> bool,
) -> std::io::Result<bool> {
    visit_candidates(proc_root, roots, |c| visit(c.pid, c.opaque))
}

/// The test-only live candidate source (feature `restart-census`; the no-paid
/// `test-fast` cargo step and the focused restart runs enable it, no shipped build
/// does). Such a build reads `CORTEX_RESTART_PEER_REGISTRY`, the path of a file in which
/// the test that owns a restart journey records, one `<pid> <start>` line each, the
/// real peer processes it launched or spawned (`start` is `/proc/<pid>/stat` field 22).
/// The fence then looks at exactly those identities instead of listing every process of
/// this user on the host: membership is established from the registry before any file of
/// a process is read, so a process nobody registered is never looked at and can neither
/// hold nor clear a decision. Every rule applied to a member is the production rule
/// (user, command line, working directory, fail-closed on anything unreadable). The
/// registry file outlives the service, so a restarted service reads the same record;
/// a missing, unreadable or malformed registry holds the decision (never a fall back to
/// the host table), and a set variable is honoured whatever it holds.
#[cfg(feature = "restart-census")]
fn registry_from_environment() -> Option<std::path::PathBuf> {
    std::env::var_os("CORTEX_RESTART_PEER_REGISTRY").map(Into::into)
}

#[cfg(not(feature = "restart-census"))]
fn registry_from_environment() -> Option<std::path::PathBuf> {
    None
}

/// The registry the scan of `proc_root` uses, when it has one. In unit tests a table
/// carries its own `.peer-registry` file, so the scan of that table (and of no other)
/// takes its candidates from it.
fn registry_source(proc_root: &std::path::Path) -> Option<std::path::PathBuf> {
    #[cfg(test)]
    {
        let own = proc_root.join(".peer-registry");
        if own.exists() {
            return Some(own);
        }
    }
    #[cfg(not(test))]
    let _ = proc_root;
    registry_from_environment()
}

/// Most identities one registry may name.
const REGISTRY_LIMIT: usize = 1024;

/// The peers a registry names, in file order and without repeats. Each line is exactly
/// `<pid> <start>` (decimal digits); anything else is `InvalidData` so that the decision
/// stays fenced rather than guess what a damaged record meant.
fn parse_registry(text: &str) -> std::io::Result<Vec<(u32, String)>> {
    let bad = |why: &'static str| std::io::Error::new(std::io::ErrorKind::InvalidData, why);
    let mut peers: Vec<(u32, String)> = Vec::new();
    for line in text.lines() {
        let (pid, start) = line.split_once(' ').ok_or_else(|| bad("registry line"))?;
        let pid: u32 = pid.parse().map_err(|_| bad("registry pid"))?;
        if start.is_empty() || start.len() > 20 || !start.bytes().all(|b| b.is_ascii_digit()) {
            return Err(bad("registry start"));
        }
        let peer = (pid, start.to_owned());
        if !peers.contains(&peer) {
            if peers.len() == REGISTRY_LIMIT {
                return Err(bad("registry size"));
            }
            peers.push(peer);
        }
    }
    Ok(peers)
}

/// `/proc/<pid>/stat` field 22 of an already read stat file.
fn stat_start(stat: &str) -> Option<&str> {
    stat.get(stat.rfind(')')? + 1..)?.split_whitespace().nth(19)
}

/// How a decision's process scan finds its candidates: `system` (every process of this
/// user) or, in a build with a peer registry, `registry`.
fn scan_view(proc_root: &std::path::Path) -> &'static str {
    if registry_source(proc_root).is_some() {
        "registry"
    } else {
        "system"
    }
}

/// Candidates of the whole process table of `proc_root`, or, in a build with a peer
/// registry, of the registered peers alone.
fn visit_candidates(
    proc_root: &std::path::Path,
    roots: &[std::path::PathBuf],
    visit: impl FnMut(Candidate) -> bool,
) -> std::io::Result<bool> {
    match registry_source(proc_root) {
        Some(registry) => visit_registered(&registry, proc_root, roots, visit),
        None => visit_table(proc_root, roots, visit),
    }
}

fn visit_table(
    proc_root: &std::path::Path,
    roots: &[std::path::PathBuf],
    mut visit: impl FnMut(Candidate) -> bool,
) -> std::io::Result<bool> {
    let entries = std::fs::read_dir(proc_root)?;
    let me = std::process::id();
    let uid = unsafe { libc::geteuid() };
    for entry in entries.flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|n| n.parse::<u32>().ok())
        else {
            continue;
        };
        if pid == me {
            continue;
        }
        // The identity is read in the same pass as the candidacy, and travels with it.
        let mut named = |candidate: Candidate| {
            let observed = process_start_in(proc_root, pid);
            visit(candidate.identified(proc_root, None, observed))
        };
        if examine(proc_root, pid, uid, roots, &mut named) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// The candidates among the peers `registry` names. The table of `proc_root` is never
/// listed: a registered identity is looked up by its own pid, and only that. A pid whose
/// start identity changed was reused by another process and is no longer the peer.
fn visit_registered(
    registry: &std::path::Path,
    proc_root: &std::path::Path,
    roots: &[std::path::PathBuf],
    mut visit: impl FnMut(Candidate) -> bool,
) -> std::io::Result<bool> {
    let peers = parse_registry(&std::fs::read_to_string(registry)?)?;
    let me = std::process::id();
    let uid = unsafe { libc::geteuid() };
    for (pid, start) in peers {
        if pid == me {
            continue;
        }
        // What this scan observed of the registered pid, kept with the candidate: the
        // registry's identity is the claim, this read is the observation.
        let observed = match std::fs::read_to_string(proc_root.join(pid.to_string()).join("stat")) {
            Ok(stat) => match stat_start(&stat) {
                Some(now) if now == start => now.to_owned(),
                Some(_) => continue,
                None => {
                    let candidate = Candidate::new(pid, true, "registered_stat_unparseable", None)
                        .identified(proc_root, Some(start.as_str()), None);
                    if visit(candidate) {
                        return Ok(true);
                    }
                    continue;
                }
            },
            Err(e) if process_gone(&e) => continue,
            Err(e) => {
                let candidate =
                    Candidate::new(pid, true, "registered_stat_unreadable", e.raw_os_error())
                        .identified(proc_root, Some(start.as_str()), None);
                if visit(candidate) {
                    return Ok(true);
                }
                continue;
            }
        };
        let mut named = |candidate: Candidate| {
            visit(candidate.identified(proc_root, Some(start.as_str()), Some(observed.clone())))
        };
        if examine(proc_root, pid, uid, roots, &mut named) {
            return Ok(true);
        }
    }
    Ok(false)
}

fn process_gone(e: &std::io::Error) -> bool {
    e.kind() == std::io::ErrorKind::NotFound || e.raw_os_error() == Some(libc::ESRCH)
}

/// The production rules for one process: its user, its command line and its working
/// directory, each unreadable one counting (fail-closed) and each vanished one not.
/// Returns whether the visitor stopped the scan.
fn examine(
    proc_root: &std::path::Path,
    pid: u32,
    uid: u32,
    roots: &[std::path::PathBuf],
    visit: &mut impl FnMut(Candidate) -> bool,
) -> bool {
    use std::os::unix::fs::MetadataExt;
    let path = proc_root.join(pid.to_string());
    match std::fs::symlink_metadata(&path) {
        Ok(m) if m.uid() != uid => return false,
        Ok(_) => {}
        Err(e) if process_gone(&e) => return false,
        Err(e) => {
            let why = "metadata_unreadable";
            return visit(Candidate::new(pid, true, why, e.raw_os_error()));
        }
    }
    let cmdline = match std::fs::read(path.join("cmdline")) {
        Ok(c) => c,
        Err(e) if process_gone(&e) => return false,
        Err(e) => {
            let why = "cmdline_unreadable";
            return visit(Candidate::new(pid, true, why, e.raw_os_error()));
        }
    };
    // Empty: a zombie or a kernel thread.
    if cmdline.is_empty() || !engine_command(&cmdline) {
        return false;
    }
    match std::fs::read_link(path.join("cwd")) {
        Ok(cwd) if !roots.iter().any(|r| cwd.starts_with(r)) => false,
        Err(e) if process_gone(&e) => false,
        result => {
            let (why, errno) = match &result {
                Ok(_) => ("cwd_in_project", None),
                Err(e) => ("cwd_unreadable", e.raw_os_error()),
            };
            visit(Candidate::new(pid, result.is_err(), why, errno))
        }
    }
}

/// Most processes one fenced decision names; the rest are only counted.
const HOLDER_LIMIT: usize = 8;

/// A process that kept a recovery decision fenced, exactly as that decision saw it: its
/// pid, the identity the registry expected and the one the scan observed, its kernel
/// name (reduced to a safe alphabet, never the command line) and why it counted.
struct Holder {
    candidate: Candidate,
}

/// Everything one decision's process scan could not rule out. Observed in the same
/// pass that decided, never reconstructed from a later one.
struct Fence {
    holders: Vec<Holder>,
    /// How many candidates the scan found; `holders` keeps the first few.
    total: usize,
    /// The process table itself could not be read (the errno, when there is one).
    table: Option<Option<i32>>,
}

impl Fence {
    fn clear(&self) -> bool {
        self.total == 0 && self.table.is_none()
    }
}

fn process_start_in(proc_root: &std::path::Path, pid: u32) -> Option<String> {
    let stat = std::fs::read_to_string(proc_root.join(pid.to_string()).join("stat")).ok()?;
    let fields: Vec<&str> = stat
        .get(stat.rfind(')')? + 1..)?
        .split_whitespace()
        .collect();
    Some((*fields.get(19)?).to_owned())
}

/// The kernel name of `pid` as read while it still had start identity `start`: a read
/// the pid's identity changed under is not the name of the process the decision saw.
fn comm_while(proc_root: &std::path::Path, pid: u32, start: &str) -> String {
    let comm = safe_comm(proc_root, pid);
    if process_start_in(proc_root, pid).as_deref() == Some(start) {
        comm
    } else {
        "?".to_owned()
    }
}

fn safe_comm(proc_root: &std::path::Path, pid: u32) -> String {
    let raw =
        std::fs::read_to_string(proc_root.join(pid.to_string()).join("comm")).unwrap_or_default();
    let comm: String = raw
        .trim()
        .chars()
        .take(15)
        .map(|c| {
            if c.is_ascii_alphanumeric() || "._-".contains(c) {
                c
            } else {
                '_'
            }
        })
        .collect();
    if comm.is_empty() {
        "?".to_owned()
    } else {
        comm
    }
}

/// The same candidate rules as [`engine_process_in`], collecting what it would stop at.
fn fence_scan(proc_root: &std::path::Path, roots: &[std::path::PathBuf]) -> Fence {
    let mut found: Vec<Candidate> = Vec::new();
    let mut total = 0usize;
    let table = visit_candidates(proc_root, roots, |candidate| {
        total += 1;
        if found.len() < 256 {
            found.push(candidate);
        }
        false
    })
    .err()
    .map(|e| e.raw_os_error());
    // Directory order is arbitrary; name the lowest pids so the line is stable.
    found.sort_by_key(|c| c.pid);
    let holders = found
        .into_iter()
        .take(HOLDER_LIMIT)
        .map(|candidate| Holder { candidate })
        .collect();
    Fence {
        holders,
        total,
        table,
    }
}

/// One bounded, single-line account of a recovery decision for the service log: which
/// decision, its outcome (`clear`, `fenced`, or `unreadable` when the process table
/// itself could not be read), which attempts it was settling, the view its scan had
/// ([`scan_view`]: `system` or `registry`) and each process that held it (pid and start identity, kernel name,
/// why it counted, errno). It carries no command line, path or environment.
fn decision_line(
    decision: &str,
    open: &[(String, String)],
    fence: &Fence,
    at: u64,
    view: &str,
) -> String {
    let clip = |s: &str| s.chars().take(48).collect::<String>();
    let first = open
        .first()
        .map(|(task, attempt)| format!("{}/{}", clip(task), clip(attempt)))
        .unwrap_or_default();
    let outcome = if fence.table.is_some() {
        "unreadable"
    } else if fence.total > 0 {
        "fenced"
    } else {
        "clear"
    };
    let mut line = format!(
        "workspace-service: recovery decision={decision} outcome={outcome} at={at} attempts={} first={first} view={view} holders={}",
        open.len(),
        fence.total
    );
    if let Some(errno) = fence.table {
        line.push_str(&format!(" table_unreadable errno={}", errno.unwrap_or(0)));
    }
    for holder in &fence.holders {
        let c = &holder.candidate;
        // `start` is what the scan itself read of that pid while it decided, `unobserved`
        // when that read failed. `registered` is the identity a peer registry expected,
        // when the scan took the candidate from one; the two differ when the registry's
        // claim was not confirmed. Neither is read again after the decision.
        line.push_str(&format!(
            " [pid={} start={} comm={} why={} errno={}",
            c.pid,
            c.observed.as_deref().unwrap_or("unobserved"),
            c.comm,
            c.why,
            c.errno.unwrap_or(0),
        ));
        if let Some(registered) = &c.expected {
            line.push_str(&format!(" registered={registered}"));
        }
        line.push(']');
    }
    if fence.total > fence.holders.len() {
        line.push_str(&format!(" more={}", fence.total - fence.holders.len()));
    }
    line
}

impl crate::Service {
    /// Read-only process diagnostics for the real-binary recovery test, using
    /// exactly the same candidate rules as startup recovery. The caller cannot
    /// supply a process table or override a recovery decision.
    #[doc(hidden)]
    pub fn recovery_process_observation(
        roots: &[std::path::PathBuf],
    ) -> std::io::Result<(bool, std::collections::BTreeSet<(u32, String)>)> {
        observation_of(|visit| visit_candidates(std::path::Path::new(SYSTEM_PROC), roots, visit))
    }

    /// The same observation over the peers one test registry names (a `restart-census`
    /// build only), for the failure diagnostics of a journey whose decisions use that
    /// registry. Read-only; it decides nothing.
    #[doc(hidden)]
    #[cfg(feature = "restart-census")]
    pub fn recovery_registry_observation(
        registry: &std::path::Path,
        roots: &[std::path::PathBuf],
    ) -> std::io::Result<(bool, std::collections::BTreeSet<(u32, String)>)> {
        observation_of(|visit| {
            visit_registered(registry, std::path::Path::new(SYSTEM_PROC), roots, visit)
        })
    }
}

/// Whether a project peer is visible and which opaque candidates (pid with start
/// identity) one scan found.
fn observation_of(
    scan: impl FnOnce(&mut dyn FnMut(Candidate) -> bool) -> std::io::Result<bool>,
) -> std::io::Result<(bool, std::collections::BTreeSet<(u32, String)>)> {
    let mut visible = false;
    let mut opaque = std::collections::BTreeSet::new();
    let mut unidentified = false;
    scan(&mut |candidate| {
        if !candidate.opaque {
            visible = true;
        } else if let Some((_, start)) = process_stat(i64::from(candidate.pid)) {
            opaque.insert((candidate.pid, start));
        } else {
            unidentified = true;
        }
        false
    })?;
    if unidentified {
        return Err(std::io::Error::other(
            "opaque candidate has no process identity",
        ));
    }
    Ok((visible, opaque))
}

/// The roots an engine of these tasks could work in: the project and every task's
/// own project root and workspace, each as recorded and canonical.
fn engine_roots_tx(
    db: &rusqlite::Transaction<'_>,
    root: &std::path::Path,
) -> CoreResult<Vec<std::path::PathBuf>> {
    let mut roots: Vec<std::path::PathBuf> = vec![root.to_path_buf()];
    let recorded = db
        .prepare("SELECT project_root FROM tasks UNION SELECT workspace_root FROM task_workspaces")?
        .query_map([], |r| r.get::<_, Option<String>>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    roots.extend(
        recorded
            .into_iter()
            .flatten()
            .filter(|r| !r.is_empty())
            .map(Into::into),
    );
    let canonical: Vec<_> = roots.iter().filter_map(|r| r.canonicalize().ok()).collect();
    roots.extend(canonical);
    roots.sort();
    roots.dedup();
    Ok(roots)
}

/// A service that dies (for example by SIGKILL) leaves its running attempts open:
/// delegation `ready`/`ambiguous`, reservation `reserved`/`ambiguous`, and no process
/// record (this host records engine processes only through these rows), so their
/// exit could never be confirmed in the same boot and every later message, Stop,
/// Resume and Delete of the task was refused. Recovery runs only under this
/// project's exclusive scheduler lease, before any session of the project starts, so
/// the service that drove these attempts is gone. When no engine process can be
/// observed working in the project ([`engine_process_in`]), none of those attempts
/// can still run: each is settled as terminated with that evidence and its task is
/// returned so recovery holds it as interrupted instead of driving it on its own.
/// While a candidate process exists, the rows stay fail-closed (the boot rule below
/// still applies). Attempts with a process record are left to the registry rules,
/// and tasks without a runtime record are left as they were.
fn settle_without_engine_tx(
    db: &rusqlite::Transaction<'_>,
    root: &std::path::Path,
    engine_proc: &std::path::Path,
    failures: &mut Vec<(String, String)>,
) -> CoreResult<std::collections::BTreeSet<String>> {
    let open = db
        .prepare(
            "SELECT task_id,attempt_id FROM (
                SELECT task_id,attempt_id FROM delegation_provisioning
                    WHERE status!='terminated' AND attempt_id IS NOT NULL
                UNION SELECT task_id,attempt_id FROM capacity_reservations WHERE state!='released') o
             WHERE EXISTS(SELECT 1 FROM runtime_tasks t WHERE t.task_id=o.task_id)
             AND NOT EXISTS(SELECT 1 FROM attempt_process_registry a WHERE a.attempt_id=o.attempt_id)
             ORDER BY 1,2",
        )?
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
        .collect::<Result<Vec<_>, _>>()?;
    if open.is_empty() || !no_engine_process_tx(db, root, engine_proc, "startup", &open)? {
        return Ok(Default::default());
    }
    settle_without_engine_attempts_tx(
        db,
        open,
        "service_gone_and_no_engine_process_in_project",
        None,
        failures,
    )
}

/// The process evidence both settlements of an attempt without a process record rely
/// on: no engine process ([`engine_process_in`]) works in the project or any task's
/// root. Fail-closed: anything unreadable counts as such a process. Every decision
/// writes one bounded line to the service log with its outcome and, when fenced, each
/// process that held it, taken from the very scan that decided (`decision` is
/// `startup` or `recheck`; `open` the attempts it was settling).
fn no_engine_process_tx(
    db: &rusqlite::Transaction<'_>,
    root: &std::path::Path,
    engine_proc: &std::path::Path,
    decision: &str,
    open: &[(String, String)],
) -> CoreResult<bool> {
    let fence = fence_scan(engine_proc, &engine_roots_tx(db, root)?);
    let at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let view = scan_view(engine_proc);
    eprintln!("{}", decision_line(decision, open, &fence, at, view));
    Ok(fence.clear())
}

/// Settles each `(task, attempt)` once [`no_engine_process_tx`] holds: the delegation
/// becomes `terminated`, the reservation `released` with observation
/// `no_engine_process`, and each task gets one `NATIVE_PROCESS_SETTLED` event naming
/// `evidence`. One task's failed writes roll back alone. Returns the settled tasks.
fn settle_without_engine_attempts_tx(
    db: &rusqlite::Transaction<'_>,
    open: Vec<(String, String)>,
    evidence: &str,
    driven: Option<&std::collections::BTreeSet<String>>,
    failures: &mut Vec<(String, String)>,
) -> CoreResult<std::collections::BTreeSet<String>> {
    let mut settled_tasks = std::collections::BTreeSet::new();
    let mut per_task: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (task, attempt) in open {
        per_task.entry(task).or_default().push(attempt);
    }
    for (task, attempts) in per_task {
        let done = isolated(db, || {
            let mut settled = Vec::new();
            for attempt in &attempts {
                if let Some(driven) = driven {
                    if !live_release_allowed_tx(db, &task, attempt, driven.contains(&task))? {
                        continue;
                    }
                }
                if release_attempt_tx(db, &task, attempt, "no_engine_process")? {
                    settled.push(json!({"attempt":attempt}));
                }
            }
            if settled.is_empty() {
                return Ok(false);
            }
            lifecycle::event_tx(
                db,
                &task,
                "NATIVE_PROCESS_SETTLED",
                json!({"count":settled.len(),"delegations":settled,"evidence":evidence}),
            )?;
            Ok(true)
        });
        match done {
            Ok(true) => {
                settled_tasks.insert(task);
            }
            Ok(false) => {}
            Err(error) => failures.push((task, error.code().to_owned())),
        }
    }
    Ok(settled_tasks)
}

/// The attempts a running service may settle by itself: each one's every unsettled
/// row is a recorded unconfirmed exit (`ambiguous`, so nothing of it is still being
/// started or stopped), it has no process record (those are the registry rules',
/// at startup), its task has a runtime record, and it is bound to its task's current
/// owner epoch (a provisioning row or channel exists, and none names another epoch).
/// A stopped task can also have an orphaned, fully bound session after a duplicate
/// launch refusal. Only the exact channel and reservation from before that stop
/// qualify. Starting sessions cannot be inferred dead from an empty process scan.
fn unconfirmed_attempts(db: &rusqlite::Connection) -> CoreResult<Vec<(String, String)>> {
    Ok(db
        .prepare(
            "SELECT o.task_id,o.attempt_id FROM (
                SELECT task_id,attempt_id FROM delegation_provisioning
                    WHERE status='ambiguous' AND attempt_id IS NOT NULL
                UNION SELECT task_id,attempt_id FROM capacity_reservations WHERE state='ambiguous') o
             JOIN task_owners w ON w.task_id=o.task_id
             WHERE EXISTS(SELECT 1 FROM runtime_tasks t WHERE t.task_id=o.task_id)
             AND NOT EXISTS(SELECT 1 FROM attempt_process_registry a WHERE a.attempt_id=o.attempt_id)
             AND NOT EXISTS(SELECT 1 FROM delegation_provisioning p WHERE p.attempt_id=o.attempt_id
                AND p.status NOT IN ('terminated','ambiguous'))
             AND NOT EXISTS(SELECT 1 FROM capacity_reservations r WHERE r.attempt_id=o.attempt_id
                AND r.state NOT IN ('released','ambiguous'))
             AND (EXISTS(SELECT 1 FROM delegation_provisioning p WHERE p.attempt_id=o.attempt_id AND p.task_id=o.task_id)
                OR EXISTS(SELECT 1 FROM trusted_channels c WHERE c.attempt_id=o.attempt_id AND c.task_id=o.task_id))
             AND NOT EXISTS(SELECT 1 FROM delegation_provisioning p WHERE p.attempt_id=o.attempt_id
                AND p.owner_epoch!=w.epoch)
             AND NOT EXISTS(SELECT 1 FROM trusted_channels c WHERE c.attempt_id=o.attempt_id
                AND c.owner_epoch!=w.epoch)
             UNION
             SELECT p.task_id,p.attempt_id FROM runtime_tasks t
             JOIN task_owners w ON w.task_id=t.task_id
             JOIN delegation_provisioning p ON p.task_id=t.task_id AND p.owner_epoch=w.epoch
             JOIN trusted_channels c ON c.channel_id=p.channel_id AND c.task_id=t.task_id
                AND c.attempt_id=p.attempt_id AND c.owner_epoch=w.epoch
             JOIN capacity_reservations r ON r.task_id=t.task_id AND r.attempt_id=p.attempt_id
                AND r.kind=c.role AND r.assignment_ref IS c.assignment_id
             JOIN runtime_events e ON e.id=(SELECT max(id) FROM runtime_events
                WHERE task_id=t.task_id AND type='AUTOMATIC_CONTINUATION')
             WHERE t.state='RECOVERING' AND t.blocker='automatic_continuation_pending'
               AND json_extract(e.payload_json,'$.reason')='session_already_provisioned'
               AND p.step='ready' AND p.status='ready' AND length(p.engine_session_ref)>0
               AND r.state='reserved' AND p.updated_at<=e.created_at AND r.reserved_at<=e.created_at
               AND ((c.role='worker' AND p.idempotency_key=c.assignment_id)
                 OR (c.role='coordinator' AND c.assignment_id IS NULL AND p.role_id='orchestrator'
                     AND p.idempotency_key='native:'||c.channel_id))
               AND NOT EXISTS(SELECT 1 FROM attempt_process_registry a WHERE a.attempt_id=p.attempt_id)
               AND NOT EXISTS(SELECT 1 FROM delegation_provisioning x WHERE x.attempt_id=p.attempt_id AND x.rowid!=p.rowid)
               AND NOT EXISTS(SELECT 1 FROM trusted_channels x WHERE x.attempt_id=p.attempt_id AND x.rowid!=c.rowid)
               AND NOT EXISTS(SELECT 1 FROM capacity_reservations x WHERE x.attempt_id=p.attempt_id AND x.rowid!=r.rowid)
             ORDER BY 1,2",
        )?
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
        .collect::<Result<Vec<_>, _>>()?)
}

/// Called only after the project scan proves absence. A duplicate dispatch
/// never authorizes sending a prompt again or assuming a command completed.
fn live_release_allowed_tx(
    db: &rusqlite::Transaction<'_>,
    task: &str,
    attempt: &str,
    driven: bool,
) -> CoreResult<bool> {
    // A shutdown may have revoked the channel before the command supervisor
    // delivered its receipt. Both records must identify the same channel.
    let (channel, ready): (Option<String>, bool) = db.query_row(
        "SELECT CASE WHEN count(DISTINCT channel_id)=1 THEN min(channel_id) END,
                coalesce(max(ready),0)
         FROM (SELECT channel_id,status='ready' AS ready FROM delegation_provisioning
                  WHERE task_id=?1 AND attempt_id=?2
               UNION ALL SELECT channel_id,0 FROM trusted_channels
                  WHERE task_id=?1 AND attempt_id=?2)",
        (task, attempt),
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let Some(channel) = channel.filter(|id| !id.is_empty()) else {
        return Ok(false);
    };
    if (ready && driven) || !domain::coordinator_stop_commands_settled(db, task, &channel)? {
        return Ok(false);
    }
    if ready {
        cortex_core::channels::revoke_tx(db, &channel)?;
    }
    Ok(true)
}

/// Backoff of the live re-check while its evidence stays inconclusive. A changed set
/// of unconfirmed attempts is looked at at once.
#[derive(Default, Debug)]
pub(crate) struct ExitRecheck {
    attempts: Vec<(String, String)>,
    next: Option<std::time::Instant>,
    delay: std::time::Duration,
}
pub(crate) const RECHECK_FIRST: std::time::Duration = std::time::Duration::from_secs(15);
const RECHECK_MAX: std::time::Duration = std::time::Duration::from_secs(600);

/// Bound the initial wait without treating elapsed time as evidence of exit.
/// A later positive observation still wakes the original continuation.
fn record_exit_timeout_tx(
    db: &rusqlite::Transaction<'_>,
    task: &str,
    attempt: &str,
    now: &str,
) -> CoreResult<()> {
    use rusqlite::OptionalExtension;
    let stop: Option<i64> = db.query_row(
        "SELECT e.id FROM runtime_tasks t JOIN runtime_events e ON e.id=(
           SELECT max(id) FROM runtime_events WHERE task_id=t.task_id AND type='AUTOMATIC_CONTINUATION')
         WHERE t.task_id=? AND t.state='RECOVERING' AND t.blocker='automatic_continuation_pending'
           AND json_extract(e.payload_json,'$.reason') IN ('session_already_provisioned','native_shutdown_unconfirmed')
           AND unixepoch(?)-unixepoch(e.created_at)>=?
           AND NOT EXISTS(SELECT 1 FROM runtime_events x WHERE x.task_id=t.task_id
              AND x.type='NATIVE_EXIT_RECHECK_TIMEOUT' AND x.id>e.id)",
        (task, now, RECHECK_FIRST.as_secs() as i64), |r| r.get(0),
    ).optional()?;
    if let Some(stop) = stop {
        lifecycle::event_tx(
            db,
            task,
            "NATIVE_EXIT_RECHECK_TIMEOUT",
            json!({"attempt":attempt,"continuation_event":stop,"wait_seconds":RECHECK_FIRST.as_secs()}),
        )?;
    }
    Ok(())
}

/// Backoff of the live re-settle of orphaned command receipts, with the same bounds
/// as the exit re-check. A changed set of receipts is looked at at once.
#[derive(Default, Debug)]
pub(crate) struct CommandRecheck {
    rows: Vec<String>,
    next: Option<std::time::Instant>,
    delay: std::time::Duration,
}

impl Runtime {
    /// Live re-settle of `command_run`/`outside_command` receipts left unsettled
    /// (a lost call, channel or supervisor), on the sprint scheduler's passes. Commands
    /// this service still runs or observes are skipped; each other receipt is settled
    /// only on proof that its process is gone ([`crate::native_command_handles::resettle_row`]),
    /// never as a success. While some stay open the check backs off (15 s, doubling to
    /// 10 min). Returns how many receipts were settled.
    pub(crate) async fn resettle_orphaned_commands(self: &Arc<Self>) -> CoreResult<usize> {
        if *self.stop.borrow() {
            return Ok(0);
        }
        let busy: std::collections::BTreeSet<String> =
            self.host.commands.lock().await.keys().cloned().collect();
        let skip = busy.clone();
        let rows: Vec<String> = self
            .host
            .executor
            .read_store(move |store| {
                Ok(store
                    .orphan_commands()?
                    .into_iter()
                    .filter(|(task, actor, key, reference)| {
                        crate::native_command_handles::eligible_for_resettle(
                            store,
                            &skip,
                            task,
                            actor,
                            key,
                            reference.as_deref(),
                        )
                    })
                    .map(|(t, a, k, _)| format!("{t}\u{0}{a}\u{0}{k}"))
                    .collect())
            })?
            .await
            .map_err(|_| CoreError::Refused("native_host_closed"))??;
        {
            let mut recheck = self
                .command_recheck
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if rows.is_empty() {
                *recheck = CommandRecheck::default();
                return Ok(0);
            }
            if recheck.rows != rows {
                *recheck = CommandRecheck {
                    rows: rows.clone(),
                    ..CommandRecheck::default()
                };
            }
            if recheck
                .next
                .is_some_and(|at| std::time::Instant::now() < at)
            {
                return Ok(0);
            }
        }
        let (settled, left) = self
            .host
            .executor
            .publication(move |store| crate::native_command_handles::resettle(store, &busy, false))?
            .await
            .map_err(|_| CoreError::Refused("native_host_closed"))??;
        let mut recheck = self
            .command_recheck
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if left.is_empty() {
            *recheck = CommandRecheck::default();
        } else {
            recheck.rows = left;
            recheck.delay = if recheck.delay.is_zero() {
                RECHECK_FIRST
            } else {
                (recheck.delay * 2).min(RECHECK_MAX)
            };
            recheck.next = Some(std::time::Instant::now() + recheck.delay);
        }
        Ok(settled)
    }
}

/// A broker directory (`cortex-mcp-` and 24 hex digits) of a service that died is
/// never removed by that service. One no socket of this system is bound in (as
/// `/proc/net/unix` lists) and that has not changed for a minute belongs to no live
/// broker: it is removed. Nothing is removed when the socket table is unreadable.
fn remove_stale_brokers(directory: &std::path::Path) {
    use std::os::unix::fs::MetadataExt;
    let Ok(sockets) = std::fs::read_to_string("/proc/net/unix") else {
        return;
    };
    let Ok(entries) = std::fs::read_dir(directory) else {
        return;
    };
    let uid = unsafe { libc::geteuid() };
    let now = std::time::SystemTime::now();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let Some(token) = name.strip_prefix("cortex-mcp-") else {
            continue;
        };
        if token.len() != 24
            || !token
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
        {
            continue;
        }
        let Ok(meta) = entry.path().symlink_metadata() else {
            continue;
        };
        let old = meta
            .modified()
            .ok()
            .and_then(|m| now.duration_since(m).ok())
            .is_some_and(|age| age >= std::time::Duration::from_secs(60));
        if !meta.is_dir() || meta.uid() != uid || !old || sockets.contains(&format!("/{name}/")) {
            continue;
        }
        if let Err(error) = std::fs::remove_dir_all(entry.path()) {
            eprintln!(
                "workspace-service: a stale broker directory was kept ({})",
                error.kind()
            );
        }
    }
}

/// An attempt that recovery could not confirm is stamped once per boot with this
/// boot's identity (`NATIVE_PROCESS_UNCONFIRMED`). An attempt is only ever driven by
/// the service that provisioned it and is never relaunched, so any process it had
/// existed during the stamped boot at the latest. When a later recovery runs in a
/// different boot, no such process can still run: the attempt is settled with that
/// evidence. Within the same boot it stays fail-closed unless no engine process works
/// in the project any more ([`settle_without_engine_tx`]). The stamp is a runtime event,
/// so a task without a runtime record is never stamped and its rows stay unsettled.
fn settle_previous_boot_tx(
    db: &rusqlite::Transaction<'_>,
    boot: &str,
    failures: &mut Vec<(String, String)>,
) -> CoreResult<()> {
    let open = db
        .prepare(
            "SELECT task_id,attempt_id FROM delegation_provisioning
                WHERE status!='terminated' AND attempt_id IS NOT NULL
             UNION SELECT task_id,attempt_id FROM capacity_reservations WHERE state!='released'
             ORDER BY 1,2",
        )?
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
        .collect::<Result<Vec<_>, _>>()?;
    let stamped = |task: &str, attempt: &str, same_boot: bool| -> CoreResult<bool> {
        Ok(db.query_row(
            "SELECT EXISTS(SELECT 1 FROM runtime_events e, json_each(json_extract(e.payload_json,'$.attempts')) a
                WHERE e.task_id=? AND e.type='NATIVE_PROCESS_UNCONFIRMED' AND a.value=?
                AND (json_extract(e.payload_json,'$.boot_id')=?)=?)",
            (task, attempt, boot, same_boot),
            |r| r.get(0),
        )?)
    };
    let mut per_task: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (task, attempt) in open {
        per_task.entry(task).or_default().push(attempt);
    }
    for (task, attempts) in per_task {
        let done = isolated(db, || {
            if !runtime_record(db, &task)? {
                return Ok(());
            }
            let mut settled = Vec::new();
            let mut stamp = Vec::new();
            for attempt in attempts {
                if stamped(&task, &attempt, false)? {
                    if release_attempt_tx(db, &task, &attempt, "previous_boot")? {
                        settled.push(json!({"attempt":attempt}));
                    }
                } else if !stamped(&task, &attempt, true)? {
                    stamp.push(attempt);
                }
            }
            if !settled.is_empty() {
                lifecycle::event_tx(
                    db,
                    &task,
                    "NATIVE_PROCESS_SETTLED",
                    json!({"count":settled.len(),"delegations":settled,
                        "evidence":"unconfirmed_attempt_from_previous_boot"}),
                )?;
            }
            if !stamp.is_empty() {
                lifecycle::event_tx(
                    db,
                    &task,
                    "NATIVE_PROCESS_UNCONFIRMED",
                    json!({"boot_id":boot,"attempts":stamp}),
                )?;
            }
            Ok(())
        });
        if let Err(error) = done {
            failures.push((task, error.code().to_owned()));
        }
    }
    Ok(())
}

/// The hold recovery records for a command an earlier host started
/// (`COMMAND_PROCESS_STARTED`) with no recorded exit.
const LEGACY_EFFECT: &str = "legacy_effect_outcome_unknown";

/// Earlier hosts recorded a command's start and exit as two events; a service that
/// died between them left the start without its exit, and recovery held the task
/// for it on every restart, forever. Such a start is settled, and its missing exit
/// recorded once (`COMMAND_PROCESS_EXITED` with `recovered: true` and its
/// `evidence`), when real evidence shows the process can no longer run:
/// - its own receipt (same task, channel and call reference) is complete
///   (`receipt_complete`, with the receipt's exit code) or settled
///   (`receipt_settled`; its outcome stays what the receipt says, never a success);
/// - or the runtime recorded an event in another boot after the start
///   (`previous_boot`): a process of an earlier boot cannot run in this one. Its
///   outcome is not known (`outcome_not_recorded`, no exit code).
///
/// A start without a call reference, or with none of this evidence, stays unknown.
fn settle_legacy_starts_tx(
    db: &rusqlite::Transaction<'_>,
    task: &str,
    boot: Option<&str>,
) -> CoreResult<usize> {
    use rusqlite::OptionalExtension;
    let starts = db
        .prepare(
            "SELECT i.id,i.actor,json_extract(i.payload_json,'$.tool_call_ref') FROM runtime_events i
             WHERE i.task_id=?1 AND i.type='COMMAND_PROCESS_STARTED'
             AND json_type(i.payload_json,'$.tool_call_ref')='text'
             AND NOT EXISTS(SELECT 1 FROM runtime_events f WHERE f.task_id=i.task_id AND f.id>i.id
                AND f.type='COMMAND_PROCESS_EXITED'
                AND json_extract(f.payload_json,'$.tool_call_ref')=json_extract(i.payload_json,'$.tool_call_ref'))
             ORDER BY i.id",
        )?
        .query_map([task], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    let mut settled = 0;
    for (start, actor, reference) in starts {
        let receipt: Option<String> = db
            .query_row(
                "SELECT result_json FROM runtime_requests WHERE task_id=? AND actor=?
                 AND operation IN ('command_run','outside_command') AND json_valid(result_json)
                 AND ?3 IN (json_extract(result_json,'$.tool_call_ref'),json_extract(result_json,'$.receipt.tool_call_ref'))
                 AND (json_extract(result_json,'$.complete') IS 1 OR json_extract(result_json,'$.status') IS 'complete'
                    OR json_extract(result_json,'$.settled') IS 1)
                 ORDER BY rowid DESC LIMIT 1",
                (task, &actor, &reference),
                |r| r.get(0),
            )
            .optional()?;
        let exit = if let Some(raw) = receipt {
            let receipt: Value = serde_json::from_str(&raw)?;
            let field = |name: &str| {
                Some(&receipt[name])
                    .filter(|v| !v.is_null())
                    .or_else(|| Some(&receipt["receipt"][name]).filter(|v| !v.is_null()))
                    .cloned()
                    .unwrap_or(Value::Null)
            };
            let complete = receipt["complete"] == true || receipt["status"] == "complete";
            let exit_code = field("exit_code");
            let failure = match field("failure") {
                Value::Null if !complete || !exit_code.is_i64() => json!("outcome_not_recorded"),
                failure => failure,
            };
            json!({"exit_code":exit_code,"failure":failure,
                "evidence":if complete {"receipt_complete"} else {"receipt_settled"}})
        } else {
            let earlier_boot = match boot {
                Some(boot) => db.query_row(
                    "SELECT EXISTS(SELECT 1 FROM runtime_events b WHERE b.id>?1 AND (
                        (b.type='NATIVE_PROCESS_UNCONFIRMED'
                            AND coalesce(json_extract(b.payload_json,'$.boot_id'),'') NOT IN ('',?2))
                        OR (b.type='NATIVE_COMMAND_PROCESS'
                            AND coalesce(json_extract(b.payload_json,'$.process_identity.boot_id'),'') NOT IN ('',?2))))",
                    (start, boot),
                    |r| r.get::<_, bool>(0),
                )?,
                None => false,
            };
            if !earlier_boot {
                continue;
            }
            json!({"exit_code":null,"failure":"outcome_not_recorded","evidence":"previous_boot"})
        };
        let mut payload = exit;
        payload["tool_call_ref"] = json!(reference);
        payload["recovered"] = json!(true);
        payload["start_event"] = json!(start);
        lifecycle::event_tx(db, task, "COMMAND_PROCESS_EXITED", payload)?;
        settled += 1;
    }
    Ok(settled)
}

/// A restart that finds a task at the same point this many times without progress
/// (`boot_recovery` loop key: reason and plan revision) pauses it for the runtime's
/// own recheck instead of resuming it again.
const BOOT_RECOVERY_LIMIT: i64 = 3;
/// Records `NATIVE_RECOVERY_REQUIRED` once per restart burst: a later restart that
/// finds the task held for the same reason in the same state, with nothing recorded
/// for it since but recovery bookkeeping, records nothing again.
fn recovery_required_once_tx(
    db: &rusqlite::Transaction<'_>,
    task: &str,
    required: Value,
) -> CoreResult<()> {
    use rusqlite::OptionalExtension;
    let latest: Option<(i64, String)> = db
        .query_row(
            "SELECT id,payload_json FROM runtime_events WHERE task_id=? AND type='NATIVE_RECOVERY_REQUIRED'
             ORDER BY id DESC LIMIT 1",
            [task],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    if let Some((id, raw)) = latest {
        let previous: Value = serde_json::from_str(&raw).unwrap_or(Value::Null);
        let quiet: bool = db.query_row(
            "SELECT NOT EXISTS(SELECT 1 FROM runtime_events WHERE task_id=? AND id>? AND type NOT IN
                ('NATIVE_PROCESS_SETTLED','NATIVE_PROCESS_UNCONFIRMED','NATIVE_GUIDANCE_SETTLED',
                 'NATIVE_CONTROL_OUTCOME_UNKNOWN','NATIVE_START_RECONCILED','TASK_STATE_CHANGED'))",
            (task, id),
            |r| r.get(0),
        )?;
        if quiet
            && previous["reason"] == required["reason"]
            && previous["previous"] == required["previous"]
            && previous["continued"] == required["continued"]
            && previous["question_command"] == required["question_command"]
        {
            return Ok(());
        }
    }
    lifecycle::event_tx(db, task, "NATIVE_RECOVERY_REQUIRED", required)?;
    Ok(())
}
/// How a restart found a task: resumed on its rung, paused for a recheck, or left to
/// the ordinary recovery rules.
enum RestartResume {
    Resumed,
    Paused,
    NotApplicable,
}

/// A service restart is infrastructure, never the model's failure. A task whose plan
/// was being planned, executed or reviewed, whose every owned process is confirmed
/// gone, resumes in the same state on the same ladder rung without a new plan
/// revision: what the gone sessions left with an unknown outcome is settled once for
/// re-verification (`settled_by: runtime_reverify`), each lost attempt is recorded as
/// ended by the restart (`runtime_restart`), and the current phase resumes with
/// its recorded evidence. An interrupted worker requires a coordinator decision. A restart that finds
/// the task at the same point [`BOOT_RECOVERY_LIMIT`] times without progress pauses
/// it (`pause_kind: infrastructure`) instead. A command still unsettled, unconfirmed
/// processes or any other unknown keep the ordinary recovery rules.
fn restart_resume_tx(
    db: &rusqlite::Transaction<'_>,
    task: &str,
    state: TaskState,
    reason: &str,
    boot: Option<&str>,
) -> CoreResult<RestartResume> {
    if lifecycle::automatic::require_processes_gone(db, task).is_err() {
        return Ok(RestartResume::NotApplicable);
    }
    let (_, revision) = domain::task_tx(db, task)?;
    // Resumes at this same point (the plan revision; the reason label differs between
    // restarts of one crash loop) since the task last progressed or the owner spoke.
    let resumed: i64 = db.query_row(
        "SELECT count(*) FROM runtime_events WHERE task_id=?1 AND type='NATIVE_RECOVERY_RESUMED'
           AND json_extract(payload_json,'$.restart_resume')=1 AND json_extract(payload_json,'$.revision')=?2
           AND id>coalesce((SELECT max(id) FROM runtime_events WHERE task_id=?1 AND type IN
             ('TASK_PROGRESS','TASK_REOPENED','USER_STEERING','USER_ANSWER_RECEIVED','OWNER_TASK_RESUMED')),0)",
        (task, revision),
        |r| r.get(0),
    )?;
    let key = cortex_core::scheduler::retry::loop_key(
        "boot_recovery",
        "",
        &format!("{}|{revision}", state.as_str()),
    );
    if resumed >= BOOT_RECOVERY_LIMIT {
        lifecycle::event_tx(
            db,
            task,
            "LOOP_BROKEN",
            json!({"key":key,"kind":"boot_recovery","node":null,"count":resumed + 1,
                "action":"infrastructure_pause","limits":[],"reason":reason,"revision":revision}),
        )?;
        cortex_core::scheduler::retry::infrastructure_pause_tx(
            db,
            task,
            json!({"reason":"boot_recovery_loop","restart_reason":reason,"key":key,"count":resumed + 1}),
        )?;
        return Ok(RestartResume::Paused);
    }
    let uncertainty = match lifecycle::automatic::settle_unknown_effects_tx(db, task) {
        Ok(uncertainty) => uncertainty,
        Err(CoreError::Refused("native_command_outcome_pending")) => {
            return Ok(RestartResume::NotApplicable)
        }
        Err(error) => return Err(error),
    };
    // Record the exact retired attempts for the current phase and its coordinator.
    let lost = restart_lost_attempts_tx(db, task)?;
    record_restart_lost_tx(db, task, &lost, reason, boot)?;
    if resumed > 0 {
        lifecycle::event_tx(
            db,
            task,
            "LOOP_OBSERVED",
            json!({"key":key,"kind":"boot_recovery","node":null,"count":resumed + 1}),
        )?;
    }
    lifecycle::event_tx(
        db,
        task,
        "NATIVE_RECOVERY_RESUMED",
        json!({"state":state,"restart_resume":true,"restart_reason":reason,"revision":revision,
            "uncertainty":uncertainty,"lost_attempts":lost.len(),"replayed":false}),
    )?;
    Ok(RestartResume::Resumed)
}

/// The worker attempts of the current plan revision whose process is settled while
/// their node still runs without a result: what a previous service instance left.
fn restart_lost_attempts_tx(
    db: &rusqlite::Transaction<'_>,
    task: &str,
) -> CoreResult<Vec<(String, String)>> {
    Ok(db
        .prepare(
            "SELECT n.assignment_ref,p.attempt_id FROM runtime_nodes n JOIN runtime_tasks t USING(task_id)
             JOIN delegation_provisioning p ON p.task_id=n.task_id AND p.idempotency_key=n.assignment_ref
             WHERE n.task_id=? AND n.revision=t.revision AND n.status='running' AND n.result_json IS NULL
             AND p.status='terminated' AND p.attempt_id IS NOT NULL",
        )?
        .query_map([task], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
        .collect::<Result<Vec<_>, _>>()?)
}

/// Records each of `lost` as ended by the restart (`runtime_restart`): its node is
/// retained for the coordinator without counting a route loss or spending the
/// infrastructure retry budget. An ending the earlier instance already recorded (an engine crash, a
/// refusal) is kept as it was (`record_attempt_ending_tx` writes one ending per
/// attempt). Returns how many endings this call recorded.
fn record_restart_lost_tx(
    db: &rusqlite::Transaction<'_>,
    task: &str,
    lost: &[(String, String)],
    reason: &str,
    boot: Option<&str>,
) -> CoreResult<usize> {
    let mut recorded = 0;
    for (assignment, attempt) in lost {
        if cortex_core::scheduler::retry::record_attempt_ending_tx(
            db,
            task,
            assignment,
            attempt,
            "service_restarted",
            "runtime_restart",
            &json!({"cause":"service_restarted","restart_reason":reason,"boot_id":boot}),
        )? {
            recorded += 1;
        }
    }
    Ok(recorded)
}

fn question_identity(w: &Value) -> Value {
    let members = w["questions"].as_array().map(|questions| {
        questions
            .iter()
            .map(|q| &q["question_id"])
            .collect::<Vec<_>>()
    });
    json!({"wait_id":w["wait_id"],"assignment":w["assignment_ref"],
        "attempt":w["attempt_id"],"session":w["engine_session_ref"],"node":w["node_id"],
        "revision":w["revision"],"epoch":w["owner_epoch"],"channel":w["channel_id"],
        "question_id":w["question_id"],"members":members})
}

/// Remember only the identity of the single command holding this worker's
/// question. A later receipt cannot explain an unrelated or older barrier.
fn pending_question_command(
    db: &rusqlite::Connection,
    task: &str,
    waits: &[Value],
) -> CoreResult<Option<Value>> {
    let effects = lifecycle::automatic::unknown_effects(db, task)?;
    let [effect] = effects.as_slice() else {
        return Ok(None);
    };
    let (Some(channel), Some(call)) = (effect["actor"].as_str(), effect["tool_call_ref"].as_str())
    else {
        return Ok(None);
    };
    if call.is_empty()
        || !matches!(
            effect["operation"].as_str(),
            Some("command_run" | "outside_command")
        )
    {
        return Ok(None);
    }
    let Some(command) = waits::command_receipt(db, task, channel, call)? else {
        return Ok(None);
    };
    if effect["request"] != command.request_key
        || effect["operation"] != command.operation
        || command.record["settled"] == true
    {
        return Ok(None);
    }
    for w in waits {
        if w["channel_id"] == channel && waits::restart_question_current(db, w)? {
            let digest: String = db.query_row(
                "SELECT digest FROM runtime_requests WHERE task_id=? AND actor=? AND request_key=?",
                (task, channel, &command.request_key),
                |row| row.get(0),
            )?;
            return Ok(Some(json!({"wait":question_identity(w),"channel":channel,
                "request":command.request_key,"operation":command.operation,"call":call,"digest":digest})));
        }
    }
    Ok(None)
}

/// This read only schedules a recheck. The writer repeats it and validates
/// the receipt and question in the same transaction as the state transition.
fn late_question_commands(
    db: &rusqlite::Connection,
    task: Option<&str>,
) -> CoreResult<BTreeMap<String, String>> {
    Ok(db.prepare(
        "SELECT t.task_id,e.payload_json FROM runtime_tasks t
         CROSS JOIN runtime_events e ON e.id=(SELECT max(id) FROM runtime_events
            WHERE task_id=t.task_id AND type='NATIVE_RECOVERY_REQUIRED')
         CROSS JOIN runtime_requests r ON r.task_id=t.task_id
            AND r.actor=json_extract(e.payload_json,'$.question_command.channel')
            AND r.request_key=json_extract(e.payload_json,'$.question_command.request')
         WHERE (?1 IS NULL OR t.task_id=?1) AND t.state='RECOVERING'
           AND t.blocker='native_outside_outcome_unknown' AND e.actor='runtime'
           AND json_extract(e.payload_json,'$.reason')=t.blocker
           AND r.digest=json_extract(e.payload_json,'$.question_command.digest')
           AND r.operation=json_extract(e.payload_json,'$.question_command.operation')
           AND CASE WHEN json_valid(r.result_json) THEN
               json_extract(r.result_json,'$.tool_call_ref')=json_extract(e.payload_json,'$.question_command.call')
               AND json_type(r.result_json,'$.settled')='true' AND json_type(r.result_json,'$.exit_code')='integer'
               AND json_extract(r.result_json,'$.launched') IS NOT 0 END
           AND (SELECT count(*) FROM runtime_events s WHERE s.task_id=t.task_id
                AND s.id>e.id AND s.type='TASK_STATE_CHANGED')=1
           AND NOT EXISTS(SELECT 1 FROM runtime_events s WHERE s.task_id=t.task_id
                AND s.id>e.id AND s.type IN ('NATIVE_CONTROL_OUTCOME_UNKNOWN','USER_STEERING','TASK_REOPENED'))"
    )?.query_map([task], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<Result<_, _>>()?)
}

fn late_question_wait(
    db: &rusqlite::Transaction<'_>,
    task: &str,
    waits: &[Value],
) -> CoreResult<Option<Value>> {
    use lifecycle::transition::question::RestartDecision;
    let Some(raw) = late_question_commands(db, Some(task))?.remove(task) else {
        return Ok(None);
    };
    let required: Value = serde_json::from_str(&raw)?;
    let binding = &required["question_command"];
    let (Some(channel), Some(call)) = (binding["channel"].as_str(), binding["call"].as_str())
    else {
        return Ok(None);
    };
    let Some(command) = waits::command_receipt(db, task, channel, call)? else {
        return Ok(None);
    };
    if binding["request"] != command.request_key
        || binding["operation"] != command.operation
        || command.record["settled"] != true
        || command.record["launched"] == false
        || !command.record["exit_code"].is_i64()
        || !command.record["signal"].is_null()
        || lifecycle::automatic::has_unsettled_execution_effects(db, task)?
        || !lifecycle::automatic::unknown_effects(db, task)?.is_empty()
    {
        return Ok(None);
    }
    let mut matched = false;
    for w in waits {
        if w["wait_id"] == binding["wait"]["wait_id"] {
            matched = w["task_id"] == task && w["channel_id"] == channel
                && question_identity(w) == binding["wait"]
                && matches!(waits::restart_question_decision(db, w)?,
                    RestartDecision::WaitForOwner | RestartDecision::Answered)
                && db.query_row(
                    "SELECT EXISTS(SELECT 1 FROM trusted_channels c JOIN delegation_provisioning p
                       ON p.channel_id=c.channel_id AND p.task_id=c.task_id AND p.owner_epoch=c.owner_epoch
                      AND p.idempotency_key=c.assignment_id AND p.attempt_id=c.attempt_id
                      WHERE c.task_id=? AND c.channel_id=? AND c.role='worker' AND c.revoked_at IS NOT NULL
                        AND c.assignment_id=? AND c.attempt_id=? AND c.owner_epoch=?)",
                    rusqlite::params![task, channel, w["assignment_ref"].as_str(),
                        w["attempt_id"].as_str(), w["owner_epoch"].as_i64()], |row| row.get::<_, bool>(0),
                )?;
        } else if w["reason"] == "answer_continuation_unconfirmed"
            || matches!(w["status"].as_str(), Some("open" | "ready" | "resuming"))
                && !waits::restart_question_current(db, w)?
        {
            return Ok(None);
        }
    }
    Ok(matched.then_some(required))
}

/// Restore the interrupted phase when the exit that held a worker question is
/// confirmed on a later scheduler pass. The original owner and revision must
/// still have authority over the exact question.
fn resume_settled_question_tx(
    db: &rusqlite::Transaction<'_>,
    task: &str,
    exit_settled: bool,
) -> CoreResult<Option<OwnerEpoch>> {
    use rusqlite::OptionalExtension;
    let held = db
        .query_row(
            "SELECT o.owner_ref,o.epoch,t.blocker FROM runtime_tasks t JOIN task_owners o USING(task_id)
         WHERE t.task_id=? AND t.state='RECOVERING'
           AND t.blocker IN ('native_session_outcome_unknown','native_outside_outcome_unknown')",
            [task],
            |row| {
                Ok((OwnerEpoch {
                    owner: row.get(0)?,
                    epoch: row.get(1)?,
                }, row.get::<_, String>(2)?))
            },
        )
        .optional()?;
    let Some((owner, reason)) = held else {
        return Ok(None);
    };
    if !exit_settled && reason == "native_session_outcome_unknown" {
        return Ok(None);
    }
    let waits = waits::projection_tx(db, task)?;
    let required = if reason == "native_outside_outcome_unknown" {
        let Some(required) = late_question_wait(db, task, &waits)? else {
            return Ok(None);
        };
        Some(required)
    } else {
        None
    };
    for wait in waits {
        if required
            .as_ref()
            .is_some_and(|r| r["question_command"]["wait"]["wait_id"] != wait["wait_id"])
        {
            continue;
        }
        if !waits::restart_question_current(db, &wait)? {
            continue;
        }
        let phase: String = db.query_row(
            "SELECT stage FROM runtime_nodes WHERE task_id=? AND revision=? AND node_id=?",
            rusqlite::params![task, wait["revision"].as_i64(), wait["node_id"].as_str()],
            |row| row.get(0),
        )?;
        let state = match phase.as_str() {
            "execution" => TaskState::Executing,
            "review" => TaskState::Reviewing,
            _ => continue,
        };
        if required
            .as_ref()
            .is_some_and(|r| r["previous"] != state.as_str())
        {
            return Ok(None);
        }
        if matches!(
            restart_resume_tx(db, task, state, &reason, None)?,
            RestartResume::Resumed
        ) {
            domain::settle_recovery_tx(db, task, state)?;
            return Ok(Some(owner));
        }
        break;
    }
    Ok(None)
}

/// Recovers one unfinished task from its durable checkpoints. Returns the task to
/// drive when nothing about it is unknown. A held task is recorded once: a restart
/// that finds it already held for the same reason adds no new event. `interrupted`:
/// this recovery settled the task's attempts because the service that ran them died
/// ([`settle_without_engine_tx`]); the task is held for the owner, never driven on.
#[allow(clippy::too_many_arguments)]
fn recover_task_tx(
    db: &rusqlite::Transaction<'_>,
    task: &str,
    state: &str,
    owner: String,
    epoch: i64,
    legacy: bool,
    interrupted: bool,
    boot: Option<&str>,
    archive_fenced: bool,
) -> CoreResult<Option<(String, OwnerEpoch, TaskState)>> {
    let state: TaskState = state.parse().map_err(CoreError::Refused)?;
    // A node result that is not JSON (an empty string an older build stored) makes
    // every `json_extract` over the task's nodes fail with "malformed JSON", which
    // surfaced as `storage_unavailable` and failed this recovery on every start. It
    // carries no report, so it becomes the empty object and the evidence reads again.
    db.execute(
        "UPDATE runtime_nodes SET result_json='{}' WHERE task_id=? AND result_json IS NOT NULL AND NOT json_valid(result_json)",
        [task],
    )?;
    let owner = if legacy {
        let adopted = ownership::acquire_tx(db, &task, "native-recovery", Some(epoch))?;
        // Preserve creation provenance; ownership transfer is a separate event.
        lifecycle::event_tx(
            db,
            &task,
            "NATIVE_TASK_ADOPTED",
            json!({
                "execution_host":"rust","previous_host":"python","previous_owner":owner,
                "previous_epoch":epoch,"owner_epoch":adopted.epoch,"replayed":false}),
        )?;
        db.execute(
            "UPDATE workspace_executions SET owner_epoch=?,version=version+1
                WHERE runtime_task_id=? AND owner_epoch=?",
            (adopted.epoch, &task, epoch),
        )?;
        for mut w in waits::projection_tx(db, &task)? {
            if matches!(w["status"].as_str(), Some("open" | "ready" | "resuming"))
                && w["owner_epoch"] == epoch
            {
                w["owner_epoch"] = json!(adopted.epoch);
                waits::change_tx(db, &mut w)?;
            }
        }
        adopted
    } else {
        OwnerEpoch { owner, epoch }
    };
    crate::native_documents::reconcile_legacy_draft_writes(db, task)?;
    // Resolve a bound legacy owner close before touching any stale wait
    // projection. This is intentionally the first recovery decision so a
    // restart cannot create a replacement question ahead of the terminal
    // receipt.
    if state == TaskState::Recovering
        && !archive_fenced
        && cortex_core::workspace::control::recover_owner_close_as_is_tx(db, task)?
    {
        return Ok(None);
    }
    // Even a committed result does not establish that its process exited.
    // Keep reservations occupied until a real process observation settles them.
    let unknown: bool = db.query_row(
        "SELECT
            EXISTS(SELECT 1 FROM delegation_provisioning WHERE task_id=? AND status!='terminated')
            OR EXISTS(SELECT 1 FROM capacity_reservations WHERE task_id=? AND state!='released')",
        (&task, &task),
        |r| r.get(0),
    )?;
    settle_legacy_starts_tx(db, task, boot)?;
    let legacy_effect_unknown: bool = db.query_row("SELECT EXISTS(
            SELECT 1 FROM runtime_events i WHERE i.task_id=?
            AND ((i.type='CHECK_EXECUTION_STARTED' AND NOT EXISTS(
                SELECT 1 FROM runtime_events f WHERE f.task_id=i.task_id AND f.id>i.id
                AND f.type IN ('CHECK_EXECUTION_FINISHED','CHECK_EXECUTION_ABORTED')
                AND json_extract(f.payload_json,'$.command_ref')=json_extract(i.payload_json,'$.command_ref')))
            OR (i.type='COMMAND_PROCESS_STARTED' AND NOT EXISTS(
                SELECT 1 FROM runtime_events f WHERE f.task_id=i.task_id AND f.id>i.id
                AND f.type='COMMAND_PROCESS_EXITED'
                AND json_extract(f.payload_json,'$.tool_call_ref')=json_extract(i.payload_json,'$.tool_call_ref')))))",
            [&task], |r|r.get(0))?;
    let verification_unknown: bool = db.query_row(
        "SELECT EXISTS(
            SELECT 1 FROM runtime_requests i JOIN runtime_tasks t USING(task_id)
            WHERE i.task_id=? AND i.operation='native_verification_intent'
            AND json_extract(i.result_json,'$.revision')=t.revision
            AND NOT EXISTS(SELECT 1 FROM runtime_requests f WHERE f.task_id=i.task_id
                AND f.actor='native-verifier-finish' AND f.request_key=i.request_key))",
        [&task],
        |r| r.get(0),
    )?;
    db.execute(
        "UPDATE trusted_channels SET revoked_at=? WHERE task_id=? AND revoked_at IS NULL",
        (cortex_core::now(), &task),
    )?;
    db.execute(
        "UPDATE delegation_provisioning SET status='ambiguous',updated_at=?
            WHERE task_id=? AND status!='terminated'",
        (cortex_core::now(), &task),
    )?;
    db.execute("UPDATE capacity_reservations SET state='ambiguous',
            release_observation='termination_unconfirmed',updated_at=? WHERE task_id=? AND state!='released'",
            (cortex_core::now(),&task))?;
    let delivery_unknown = waits::active_delivery_unknown_tx(db, task)?;
    waits::recover_session_waits_tx(db, &task)?;
    // The old coordinator channel was revoked above. Settle its exact open
    // handoff before a new plan can supersede the failed assignment. This
    // records the interruption only. Effect and exit barriers still apply.
    if let Some(trigger) = lifecycle::obstacles::handoff_trigger(db, task)? {
        let started: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM runtime_events WHERE task_id=? AND type='HANDOFF_COORDINATOR_STARTED'
               AND json_extract(payload_json,'$.node')=? AND json_extract(payload_json,'$.assignment_ref')=?)",
            (task, &trigger.node, &trigger.assignment),
            |r| r.get(0),
        )?;
        if started {
            lifecycle::obstacles::fallback_handoff_tx(
                db,
                task,
                &trigger,
                "handoff_recovered_started",
                None,
            )?;
        }
    }
    for mut w in waits::projection_tx(db, &task)? {
        // A wait an earlier restart already marked lost is not re-recorded.
        if matches!(w["status"].as_str(), Some("open" | "ready"))
            && !(w["continuation_required"] == true && w["reason"] == "native_session_lost")
        {
            w["continuation_required"] = json!(true);
            w["reason"] = json!("native_session_lost");
            if w["kind"] == "external_job" || w["kind"].is_null() || w["kind"] == "question" {
                // The producer may still be running, but the exact worker that
                // asked to be resumed is gone. Preserve the pending card or
                // observation for recovery and retire this delivery without
                // signalling the old session.
                w["status"] = json!("orphaned");
                w["next_probe_ms"] = Value::Null;
            }
            waits::change_tx(db, &mut w)?;
        }
    }
    // Guidance can no longer reach the exact old session. Never replay it.
    let guidance=db.prepare("SELECT json_extract(q.payload_json,'$.request') FROM runtime_events q
            WHERE q.task_id=? AND q.type='NATIVE_GUIDANCE_QUEUED'
            AND NOT EXISTS(SELECT 1 FROM runtime_events e WHERE e.task_id=q.task_id
                AND e.type='NATIVE_GUIDANCE_SETTLED'
                AND json_extract(e.payload_json,'$.request')=json_extract(q.payload_json,'$.request'))")?
            .query_map([&task], |r|r.get::<_,String>(0))?.collect::<Result<Vec<_>,_>>()?;
    for request in guidance {
        lifecycle::event_tx(
            db,
            &task,
            "NATIVE_GUIDANCE_SETTLED",
            json!({"request":request,"delivered":false,"reason":"service_restarted"}),
        )?;
    }
    let control_unknown: bool = db.query_row("SELECT EXISTS(
            SELECT 1 FROM runtime_requests i WHERE i.task_id=? AND i.operation='native_desktop_control'
            AND NOT EXISTS(SELECT 1 FROM runtime_requests f WHERE f.task_id=i.task_id
                AND f.actor='native-desktop-finish' AND f.request_key=i.request_key))",
            [&task], |r|r.get(0))?;
    if control_unknown {
        // Surface each unfinished admission once. Its finish slot closes as an
        // explicit unknown outcome bound to the current revision, so it cannot
        // force RECOVERING again on every later restart. The same request keeps
        // replaying as `native_control_outcome_unknown`; Retry clears the hold.
        let (_, revision) = domain::task_tx(db, &task)?;
        let pending = db
            .prepare(
                "SELECT i.request_key,i.digest FROM runtime_requests i
                WHERE i.task_id=? AND i.operation='native_desktop_control'
                AND NOT EXISTS(SELECT 1 FROM runtime_requests f WHERE f.task_id=i.task_id
                    AND f.actor='native-desktop-finish' AND f.request_key=i.request_key)",
            )?
            .query_map([&task], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        for (request, digest) in pending {
            lifecycle::event_tx(
                db,
                &task,
                "NATIVE_CONTROL_OUTCOME_UNKNOWN",
                json!({"request":request,"reason":"service_restarted","revision":revision}),
            )?;
            db.execute("INSERT INTO runtime_requests VALUES (?,?,'native-desktop-finish','native_desktop_finished',?,?)",
                    (&task,&request,&digest,json!({"outcome":"unknown","native":true,
                        "reason":"service_restarted","revision":revision,
                        "settledAt":cortex_core::now()}).to_string()))?;
        }
    }
    // Startup must reconcile old authority and receipts even when the task is
    // shelved. Do not change its lifecycle into a continuation or resume it.
    if archive_fenced {
        return Ok(None);
    }
    let state = if lifecycle::automatic::mediate_legacy_stop_tx(db, task)? {
        TaskState::Recovering
    } else {
        state
    };
    // A legacy build could leave an answered close-as-is card in RECOVERING.
    // Apply that exact, still-current owner decision before any tree re-check or
    // recovery stop can create another question. The helper is transactional and
    // idempotent; conflicting steering, comments, and reopened tasks do not bind.
    let outside_unknown = lifecycle::automatic::has_unsettled_execution_effects(db, task)?;
    let held: Option<String> = db.query_row(
        "SELECT blocker FROM runtime_tasks WHERE task_id=?",
        [task],
        |r| r.get(0),
    )?;
    // An earlier restart held the task only for a legacy command start that the
    // evidence now settles ([`settle_legacy_starts_tx`]). That barrier no longer
    // stands: the task is held for what its facts still show, and otherwise as the
    // interrupted turn it is (the owner's message, Retry, Resume and Close work).
    let legacy_settled = held.as_deref() == Some(LEGACY_EFFECT) && !legacy_effect_unknown;
    let reason = if delivery_unknown {
        Some("native_answer_delivery_outcome_unknown")
    } else if legacy_effect_unknown {
        Some(LEGACY_EFFECT)
    } else if outside_unknown {
        Some("native_outside_outcome_unknown")
    } else if verification_unknown {
        Some("native_verification_outcome_unknown")
    } else if control_unknown {
        Some("native_control_outcome_unknown")
    } else if unknown
        || legacy_settled
        || (interrupted
            && ((state == TaskState::WaitingUser
                && !lifecycle::question_routing::pending(db, task)?)
                || waits::projection_tx(db, &task)?
                    .iter()
                    .any(|w| matches!(w["status"].as_str(), Some("open" | "ready")))))
    {
        // An interrupted turn with a question or wait keeps that wait's authority (a
        // barrier); any other interrupted turn continues below.
        Some("native_session_outcome_unknown")
    } else {
        None
    };
    // Reconcile an already authenticated repair before scheduling another
    // consultation. Never cross an interruption or an unresolved effect.
    if !legacy
        && !interrupted
        && reason.is_none()
        && matches!(state, TaskState::Paused | TaskState::Recovering)
        && lifecycle::automatic::recover_targeted_decision_tx(db, task)?
    {
        return Ok(None);
    }
    // An obsolete runtime stop can become an actionable delivery question
    // without starting an engine or manufacturing an owner Resume. Archive
    // and unsettled-effect barriers take precedence over this repair.
    if !legacy && !interrupted && reason.is_none() && held.is_none() && state == TaskState::Paused {
        if let Some(pause) =
            domain::pause_saved_tx(db, task)?.and_then(|saved| saved["runtimePause"].as_i64())
        {
            lifecycle::automatic::route_prior_exhaustion_tx(db, task, pause)?;
        }
        return Ok(None);
    }
    // The durable answer obligation alone relaunches the coordinator.
    if state == TaskState::WaitingUser
        && held.as_deref() == Some("delivery_input_required")
        && reason.is_none()
    {
        return Ok(None);
    }
    if !legacy && reason.is_none() && state == TaskState::Recovering {
        // The continuation service owns an admitted scoped decision, including
        // settlement of a decision the coordinator recorded before shutdown.
        if lifecycle::automatic::held(db, task)? {
            return Ok(None);
        }
        // A crash between an ordinary graph handoff and the coordinator's
        // first turn must not strand that handoff. Its existing driver checks
        // the owner epoch and reconciles the cancelled assignments again.
        if held.is_none()
            && lifecycle::automatic::require_processes_gone(db, task).is_ok()
            && lifecycle::effects::assess(db, task, lifecycle::effects::Purpose::Delivery)?
                != lifecycle::effects::Verdict::Blocked
            && lifecycle::scheduling_watchdog::registered_wait(db, task)?.is_none()
            && db.query_row(
            "SELECT EXISTS(SELECT 1 FROM runtime_events r WHERE r.task_id=?1 AND r.actor='runtime'
              AND r.type='RETURNED_TO_COORDINATOR'
              AND NOT EXISTS(SELECT 1 FROM runtime_events e WHERE e.task_id=r.task_id AND e.id>r.id
                AND (e.type IN ('NATIVE_COORDINATOR_CONTINUED','TASK_REOPENED','PLAN_ACCEPTED','PLAN_AMENDED')
                  OR (e.type='TASK_STATE_CHANGED' AND json_extract(e.payload_json,'$.state')
                      NOT IN ('RECOVERING','PAUSED')))))
             AND NOT EXISTS(SELECT 1 FROM pending_questions WHERE task_id=?1 AND status='open')",
            [task], |r| r.get::<_,bool>(0),
        )? {
            return Ok(Some((task.to_owned(), owner, state)));
        }
    }
    // A restart is infrastructure: a plan being planned, executed, reviewed or
    // verified resumes in its state on the same rung without a new revision once its
    // processes are confirmed gone ([`restart_resume_tx`]). A verification run the
    // restart interrupted is settled as unknown and rerun by the runtime when the
    // driver verifies again (`completion::settle_interrupted_verification_tx`), never
    // a continuation. Answers, legacy starts, desktop controls, questions and waits
    // keep their own rules.
    let restart_reason = match reason {
        Some(
            r @ ("native_session_outcome_unknown"
            | "native_outside_outcome_unknown"
            | "native_verification_outcome_unknown"),
        ) => Some(r),
        None if interrupted => Some("native_service_interrupted"),
        _ => None,
    };
    let mut question_command = None;
    if let Some(restart_reason) = restart_reason.filter(|r| {
        !legacy
            && match state {
                TaskState::Planning
                | TaskState::Executing
                | TaskState::Reviewing
                | TaskState::Reconciling => *r != "native_verification_outcome_unknown",
                TaskState::Verifying => true,
                _ => false,
            }
    }) {
        let waits = waits::projection_tx(db, &task)?;
        let mut waiting = false;
        for w in &waits {
            if matches!(w["status"].as_str(), Some("open" | "ready" | "resuming"))
                && !cortex_core::lifecycle::waits::restart_question_current(db, w)?
            {
                waiting = true;
                break;
            }
        }
        if !waiting {
            match restart_resume_tx(db, task, state, restart_reason, boot)? {
                RestartResume::Resumed => return Ok(Some((task.to_owned(), owner, state))),
                RestartResume::Paused => return Ok(None),
                RestartResume::NotApplicable => {}
            }
            if restart_reason == "native_outside_outcome_unknown"
                && matches!(state, TaskState::Executing | TaskState::Reviewing)
                && held.is_none()
                && !verification_unknown
                && !control_unknown
            {
                question_command = pending_question_command(db, task, &waits)?;
            }
        }
    }
    if let Some(reason) = reason {
        // No-stop policy (every task): the unknown outcome becomes a continuation that
        // records the uncertainty for the next coordinator, which re-verifies it once
        // the host has settled the processes. Only a paused or waiting task, or one
        // with an open wait, keeps the barrier for its own authority.
        let was_held = lifecycle::automatic::held(db, task)?;
        if lifecycle::automatic::continue_unsettled_tx(db, task, reason)? {
            if !was_held {
                let mut required =
                    json!({"reason":reason,"previous":state,"replayed":false,"continued":true});
                if legacy_settled {
                    required["settled_barrier"] = json!(LEGACY_EFFECT);
                }
                recovery_required_once_tx(db, task, required)?;
            }
            return Ok(None);
        }
        // Already held for exactly this (the effective) reason in the state it
        // would be held in: an earlier restart recorded it; record nothing again.
        let effective = match held.as_deref() {
            Some(existing) if existing.ends_with("outcome_unknown") && !legacy_settled => existing,
            _ => reason,
        };
        let target = if matches!(state, TaskState::Paused | TaskState::WaitingUser) {
            state
        } else {
            TaskState::Recovering
        };
        if !(state == target && held.as_deref() == Some(effective)) {
            let mut required = json!({"reason":reason,"previous":state,"replayed":false});
            if let Some(binding) = question_command {
                required["question_command"] = binding;
            }
            if legacy_settled {
                required["settled_barrier"] = json!(LEGACY_EFFECT);
                recovery_required_once_tx(db, task, required)?;
                domain::native_barrier_settled_tx(db, &task, LEGACY_EFFECT, reason)?;
            } else {
                recovery_required_once_tx(db, task, required)?;
                domain::native_recovery_required_tx(db, &task, reason)?;
            }
        }
    } else if interrupted && !matches!(state, TaskState::Paused | TaskState::WaitingUser) {
        domain::stop_tx(db, task, "native_service_interrupted")?;
    } else if matches!(
        state,
        TaskState::Planning
            | TaskState::PlanReady
            | TaskState::Executing
            | TaskState::Reviewing
            | TaskState::Verifying
            | TaskState::Reconciling
            | TaskState::WaitingUser
            | TaskState::AnswerReady
    ) {
        // A worker the previous service instance ended while it stopped, before that
        // instance recorded why (its start was cut short, or the instance was killed
        // first), ended with that instance: a restart, never a lost worker.
        let lost = if legacy {
            0
        } else {
            let lost = restart_lost_attempts_tx(db, task)?;
            record_restart_lost_tx(db, task, &lost, "previous_service_ended", boot)?
        };
        // Restore the wait driver without claiming that an existing owner wait resumed.
        if state != TaskState::WaitingUser || legacy {
            let mut resumed = json!({"state":state});
            if lost > 0 {
                resumed["lost_attempts"] = json!(lost);
            }
            lifecycle::event_tx(db, &task, "NATIVE_RECOVERY_RESUMED", resumed)?;
        }
        return Ok(Some((task.to_owned(), owner, state)));
    } else if state == TaskState::Recovering && descriptive_command_hold_tx(db, task)? {
        // Earlier builds held a verified, synthesized result as interrupted when a
        // worker's descriptive check command differed from its receipt. Completion
        // no longer refuses that, so the held result is checked again with every
        // evidence gate; a real gap takes the coordinator's stop path. A refused
        // settle (an unconfirmed worker) leaves the hold exactly as it was.
        if isolated(db, || {
            domain::settle_recovery_tx(db, task, TaskState::Reconciling)
        })
        .is_ok()
        {
            lifecycle::event_tx(
                db,
                &task,
                "NATIVE_RECOVERY_RESUMED",
                json!({"state":TaskState::Reconciling,"reason":"completion_rechecked"}),
            )?;
            return Ok(Some((task.to_owned(), owner, TaskState::Reconciling)));
        }
    } else if state == TaskState::Recovering {
        // A crash between a passed verification and the coordinator's
        // follow-up must revisit the local Git intent before replanning.
        if !legacy && held.is_none() && db.query_row(
            "SELECT EXISTS(SELECT 1 FROM runtime_events r WHERE r.task_id=?1 AND r.actor='runtime'
               AND r.type='WORKSPACE_VERIFIED_MERGE_READY' AND json_extract(r.payload_json,'$.revision')=?2
               AND NOT EXISTS(SELECT 1 FROM runtime_events e WHERE e.task_id=?1 AND e.id>r.id
                 AND e.type IN ('TASK_STATE_CHANGED','PLAN_ACCEPTED','OWNER_TASK_PAUSED','TASK_REOPENED')))",
            (task, domain::task_tx(db, task)?.1), |r|r.get::<_,bool>(0))? {
            return Ok(Some((task.to_owned(), owner, state)));
        }
        // Earlier builds stopped a task for a work blocker (a lost worker whose retry
        // gave up, a failed check) into RECOVERING to wait for a Retry that no screen
        // offers, and nothing ever asked the owner. Ask now, with the runtime's own
        // stop question and its concrete answers, in the task's language.
        if let Some(blocker) = unasked_stop_tx(db, task)? {
            domain::stop_tx(db, task, &blocker)?;
        }
    }
    Ok(None)
}

/// The blocker of a work stop that returned the task to RECOVERING for the owner
/// (`ASK_USER_REQUIRED`) when nothing followed it: no coordinator turn, question,
/// answer, message, interruption or continuation, no open question and no held reason.
fn unasked_stop_tx(db: &rusqlite::Transaction<'_>, task: &str) -> CoreResult<Option<String>> {
    use rusqlite::OptionalExtension;
    Ok(db.query_row(
        "SELECT json_extract(a.payload_json,'$.blocker') FROM runtime_events a JOIN runtime_tasks t ON t.task_id=a.task_id
         WHERE a.task_id=?1 AND a.type='ASK_USER_REQUIRED' AND t.state='RECOVERING' AND coalesce(t.blocker,'')=''
         AND json_type(a.payload_json,'$.blocker')='text' AND trim(json_extract(a.payload_json,'$.blocker'))!=''
         AND a.id=(SELECT max(id) FROM runtime_events WHERE task_id=?1 AND type='ASK_USER_REQUIRED')
         AND NOT EXISTS(SELECT 1 FROM runtime_events x WHERE x.task_id=?1 AND x.id>a.id AND x.type IN
            ('USER_QUESTION_REQUESTED','USER_ANSWER_RECEIVED','USER_STEERING','TURN_INTERRUPTED','NATIVE_COORDINATOR_CONTINUED',
             'NATIVE_TASK_CONTINUED','NATIVE_RECOVERY_RESUMED','PLAN_ACCEPTED','OWNER_TASK_PAUSED','OWNER_TASK_RESUMED'))
         AND NOT EXISTS(SELECT 1 FROM pending_questions WHERE task_id=?1 AND status='open')",
        [task],
        |r| r.get::<_, String>(0),
    ).optional()?)
}

/// A recovery hold that only the retired descriptive-command completion gate set:
/// a synthesized result whose latest verification passed, held by exactly that code.
fn descriptive_command_hold_tx(db: &rusqlite::Transaction<'_>, task: &str) -> CoreResult<bool> {
    Ok(db.query_row(
        "SELECT t.blocker='completion_worker_check_unverified' AND coalesce(trim(t.synthesis),'')!=''
            AND (SELECT type FROM runtime_events WHERE task_id=t.task_id
                AND type IN ('VERIFICATION_PASSED','VERIFICATION_FAILED') ORDER BY id DESC LIMIT 1)='VERIFICATION_PASSED'
         FROM runtime_tasks t WHERE t.task_id=?",
        [task],
        |r| r.get::<_, Option<bool>>(0),
    )?
    .unwrap_or(false))
}

pub(super) const SYSTEM_PROC: &str = "/proc";

impl Runtime {
    /// Called once after acquiring the project scheduler lease, before publication.
    pub(super) async fn recover_from(
        self: &Arc<Self>,
        engine_proc: &std::path::Path,
    ) -> CoreResult<()> {
        self.host
            .executor
            .publication(|store| {
                crate::native_project::recover_files(store)?;
                crate::native_commands::recover_commands(store)?;
                remove_stale_brokers(&store.key().directory());
                Ok(())
            })?
            .await
            .map_err(|_| CoreError::Refused("native_host_closed"))??;
        crate::native_command_handles::recover(self).await?;
        // No call of an earlier service can still act: settle every orphaned command
        // receipt whose process is provably gone, before the tasks' effects are judged.
        let busy: std::collections::BTreeSet<String> =
            self.host.commands.lock().await.keys().cloned().collect();
        if let Ok(reply) = self
            .host
            .executor
            .publication(move |store| crate::native_command_handles::resettle(store, &busy, true))
        {
            if let Ok(Err(error)) = reply.await {
                eprintln!(
                    "workspace-service: command receipts were not re-settled ({})",
                    error.code()
                );
            }
        }
        let (process_candidates, task_candidates) = self
            .host
            .executor
            .publication(cortex_core::Store::startup_recovery_candidates)?
            .await
            .map_err(|_| CoreError::Refused("native_host_closed"))??;
        let root = self.host.root.clone();
        let engine_proc = engine_proc.to_owned();
        // The retired Python host could leave a desktop start as `unknown` after its runtime
        // task had been created. Native starts are written atomically as `claimed` and never
        // `unknown`. When the execution is validly bound to an existing runtime task (same
        // owner epoch, session and project root), the start provably happened: record it.
        let (mut failures, interrupted) = if process_candidates {
            self
            .host
            .executor
            .write(move |db| {
                let settled = db
                    .prepare(
                        "SELECT s.execution_id,e.runtime_task_id FROM workspace_starts s
                     JOIN workspace_executions e USING(execution_id)
                     JOIN runtime_tasks r ON r.task_id=e.runtime_task_id
                     JOIN tasks base ON base.id=r.task_id
                     JOIN task_owners o ON o.task_id=r.task_id
                     JOIN acp_host_sessions h ON h.session_id=e.acp_session_id
                     WHERE s.state='unknown' AND e.owner_epoch=o.epoch AND h.task_id=r.task_id
                     AND h.project_root=base.project_root AND r.revision>=0",
                    )?
                    .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
                    .collect::<Result<Vec<_>, _>>()?;
                let boot = std::fs::read_to_string("/proc/sys/kernel/random/boot_id")
                    .map(|b| b.trim().to_owned())
                    .unwrap_or_default();
                // Each rule settles per task; a task whose writes fail is rolled back
                // alone and reported, and the project still opens.
                let mut failures = Vec::new();
                if !boot.is_empty() {
                    settle_registry_tx(db, &boot, &mut failures)?;
                    settle_registered_tx(db, &boot, &mut failures)?;
                }
                settle_released_unstarted_tx(db, &mut failures)?;
                settle_unlaunched_tx(db, &mut failures)?;
                let interrupted = settle_without_engine_tx(db, &root, &engine_proc, &mut failures)?;
                if !boot.is_empty() {
                    settle_previous_boot_tx(db, &boot, &mut failures)?;
                }
                for (execution, task) in settled {
                    let done = isolated(db, || {
                        db.execute(
                            "UPDATE workspace_starts SET state='dispatched' WHERE execution_id=? AND state='unknown'",
                            [&execution],
                        )?;
                        lifecycle::event_tx(
                            db,
                            &task,
                            "NATIVE_START_RECONCILED",
                            json!({"execution_id":execution,"previous_state":"unknown",
                                "evidence":"bound_runtime_task","previous_host":"python"}),
                        )
                    });
                    if let Err(error) = done {
                        failures.push((task, error.code().to_owned()));
                    }
                }
                adopt_finished_tx(db, &mut failures)?;
                Ok((failures, interrupted))
            })?
            .await
            .map_err(|_| CoreError::Refused("native_host_closed"))??
        } else {
            Default::default()
        };
        let workspace_state = self.host.workspace_state.clone();
        let checkout_root = self.host.root.clone();
        let (tasks, failures) = if task_candidates {
            self
            .host
            .executor
            .write(move |db| {
                // The boot this recovery runs in: evidence that a process of another one has ended.
                let boot = std::fs::read_to_string("/proc/sys/kernel/random/boot_id")
                    .map(|b| b.trim().to_owned())
                    .ok()
                    .filter(|b| !b.is_empty());
                let rows = db
                    .prepare(
                        "SELECT t.task_id,t.state,o.owner_ref,o.epoch,
                NOT EXISTS(SELECT 1 FROM runtime_events e WHERE e.task_id=t.task_id
                    AND e.type IN ('TASK_CREATED','NATIVE_TASK_ADOPTED')
                    AND json_extract(e.payload_json,'$.execution_host')='rust')
                FROM runtime_tasks t JOIN task_owners o USING(task_id)
                JOIN tasks base ON base.id=t.task_id
                WHERE t.state NOT IN ('COMPLETED','CANCELLED','FAILED') AND base.project_root=?
                ORDER BY t.rowid",
                    )?
                    .query_map([checkout_root.to_str()], |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, String>(2)?,
                            r.get::<_, i64>(3)?,
                            r.get::<_, bool>(4)?,
                        ))
                    })?
                    .collect::<Result<Vec<_>, _>>()?;
                let mut ready = Vec::new();
                let mut unrecovered = Vec::new();
                for (task, state, owner, epoch, legacy) in rows {
                    let fenced = if let Some(workspace) = &workspace_state {
                        match Self::archive_fenced_on(db, workspace, &task, true) {
                            Ok(fenced) => fenced,
                            Err(error) => {
                                // An unreadable disposition is not permission to relaunch.
                                failures.push((task.clone(), error.code().to_owned()));
                                true
                            }
                        }
                    } else {
                        false
                    };
                    // One task's recovery never fails the project: its writes roll back alone.
                    let held = interrupted.contains(&task);
                    match isolated(db, || {
                        recover_task_tx(
                            db,
                            &task,
                            &state,
                            owner,
                            epoch,
                            legacy,
                            held,
                            boot.as_deref(),
                            fenced,
                        )
                    }) {
                        Ok(Some(driven)) => ready.push(driven),
                        Ok(None) => {}
                        Err(error) if fenced => failures.push((task, error.code().to_owned())),
                        Err(error) => unrecovered.push((task, error.code().to_owned())),
                    }
                }
                // A task whose recovery failed is held (never driven) with that reason, once.
                for (task, code) in &unrecovered {
                    let _ = isolated(db, || {
                        let held: Option<String> = db.query_row(
                            "SELECT blocker FROM runtime_tasks WHERE task_id=?",
                            [task],
                            |r| r.get(0),
                        )?;
                        if held.as_deref() == Some("native_recovery_failed") {
                            return Ok(());
                        }
                        // No-stop policy: continue it with a fresh plan when the store
                        // still accepts a continuation; otherwise hold it with the reason.
                        let continued = isolated(db, || {
                            if lifecycle::automatic::held(db, task)? {
                                return Ok(true);
                            }
                            domain::stop_tx(db, task, "native_recovery_failed")?;
                            lifecycle::automatic::held(db, task)
                        });
                        if continued.unwrap_or(false) {
                            return Ok(());
                        }
                        // Recorded once: a restart that fails the same way and finds the
                        // task already held (any reason) adds neither an event nor a state change.
                        recovery_required_once_tx(
                            db,
                            task,
                            json!({"reason":"native_recovery_failed","code":code,"replayed":false}),
                        )?;
                        let (state, _) = domain::task_tx(db, task)?;
                        if state == TaskState::Recovering && held.is_some() {
                            return Ok(());
                        }
                        domain::native_recovery_required_tx(db, task, "native_recovery_failed")
                    });
                }
                failures.extend(unrecovered);
                Ok((ready, failures))
            })?
            .await
            .map_err(|_| CoreError::Refused("native_host_closed"))??
        } else {
            (Vec::new(), failures)
        };
        for (task, code) in failures {
            eprintln!("workspace-service: recovery left task {task} unsettled ({code})");
        }
        if let Some(state) = self.host.workspace_state.clone() {
            self.recover_review_checkouts(state).await;
            self.schedule_checkout_reconcile(None).await;
        }
        for (task, owner, state) in tasks {
            // Recovery can settle old evidence, but an archived or restored-held
            // Workspace task must not be driven on startup.
            if !matches!(self.archive_fenced(&task, true).await, Ok(false)) {
                continue;
            }
            let (cancel, cancelled) = tokio::sync::watch::channel(false);
            let (done, finished) = tokio::sync::watch::channel(false);
            self.install_pump(task.clone(), cancel, finished).await;
            let runtime = self.clone();
            self.spawn_recovery(async move {
                let result = if state == TaskState::Planning {
                    runtime
                        .recover_planning(&task, &owner, cancelled.clone())
                        .await
                } else {
                    runtime.progress(&task, &owner, cancelled.clone()).await
                };
                if let Err(error) = result {
                    // The same path as on a live driver, for every task: the stop is a
                    // continuation on the next rung of the strategy ladder (no-stop
                    // policy), never an "interrupted" hold for the owner.
                    if !*cancelled.borrow() && !*runtime.stop.borrow() {
                        runtime
                            .stop_after_error(&task, &owner, error, cancelled.clone())
                            .await;
                    }
                }
                runtime.driver_ended(&task, &cancelled).await;
                done.send_replace(true);
                runtime.reconcile_after_merge_driver(&task).await;
                runtime.follow_finish_update(&task);
            })
            .await;
        }
        Ok(())
    }

    /// Startup (`None`), when a driver ends (at most once a minute) and from the
    /// scheduler's passes (at most hourly): remove
    /// integrated or provably unchanged worker checkouts, prune vanished ones and
    /// report the rest. Retained copies are only reported; never removed here.
    /// Runs as a background job so a large deletion never delays a pass.
    pub(crate) async fn schedule_checkout_reconcile(
        self: &Arc<Self>,
        within: Option<std::time::Duration>,
    ) {
        use std::sync::{Mutex, OnceLock};
        static LAST: OnceLock<
            Mutex<std::collections::HashMap<std::path::PathBuf, std::time::Instant>>,
        > = OnceLock::new();
        if self.host.workspace_state.is_none() {
            return;
        }
        {
            let mut last = LAST
                .get_or_init(Default::default)
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let key = self.host.root.clone();
            if within.is_some_and(|every| last.get(&key).is_some_and(|at| at.elapsed() < every)) {
                return;
            }
            last.insert(key, std::time::Instant::now());
        }
        let runtime = self.clone();
        self.spawn_recovery(async move { runtime.reconcile_checkouts().await })
            .await;
    }

    async fn reconcile_checkouts(&self) {
        let Some(state) = self.host.workspace_state.clone() else {
            return;
        };
        match crate::machine::reconcile_assignment_checkouts(&self.host.executor, &state).await {
            Ok(report) => {
                if report.removed + report.pruned > 0 || !report.retained.is_empty() {
                    eprintln!(
                        "workspace-service: worker checkouts removed={} pruned={} reclaimed_bytes={} retained={}",
                        report.removed,
                        report.pruned,
                        report.reclaimed_bytes,
                        report.retained.len()
                    );
                    for kept in report.retained.iter().take(16) {
                        eprintln!("workspace-service: worker checkout kept {kept}");
                    }
                }
            }
            Err(error) => eprintln!(
                "workspace-service: worker checkout reconciliation was unavailable for project {} ({})",
                self.host.root.display(),
                error.code()
            ),
        }
    }

    async fn recover_review_checkouts(&self, state: std::path::PathBuf) {
        let mut after: Option<(String, String)> = None;
        loop {
            let state = state.clone();
            let cursor = after.clone();
            let reply = self.host.executor.publication(move |store| {
                let batch = cortex_core::workspace::worktrees::assignments::retired_review_batch(
                    store, cursor.as_ref().map(|(task, assignment)| (task.as_str(), assignment.as_str())),
                )?;
                let mut next = None;
                for (task, owner, assignment) in batch {
                    if let Err(error) =
                        crate::machine::cleanup_review_checkout(store, &state, &task, &owner, &assignment)
                    {
                        eprintln!("workspace-service: recovery retained private review {assignment} for {task} ({})", error.code());
                    }
                    next = Some((task, assignment));
                }
                Ok(next)
            });
            let Ok(reply) = reply else { break };
            match reply.await {
                Ok(Ok(Some(next))) => after = Some(next),
                Ok(Err(error)) => {
                    eprintln!(
                        "workspace-service: review checkout recovery was unavailable ({})",
                        error.code()
                    );
                    break;
                }
                _ => break,
            }
        }
    }
}

/// Live re-check of unconfirmed exits. A session whose shutdown this service could
/// not confirm leaves its rows `ambiguous` ([`crate::native_sessions`]); startup
/// recovery is no longer the only place that settles them.
impl Runtime {
    /// Called on the sprint scheduler's passes (its safety tick and wake-ups). Returns
    /// whether unconfirmed attempts remain to be looked at again.
    pub(crate) async fn resettle_unconfirmed_exits(self: &Arc<Self>) -> CoreResult<bool> {
        // Orphaned command receipts are re-settled on the same passes (own backoff).
        let _ = self.resettle_orphaned_commands().await;
        self.schedule_checkout_reconcile(Some(std::time::Duration::from_secs(3600)))
            .await;
        self.resettle_unconfirmed_exits_from(std::path::Path::new(SYSTEM_PROC))
            .await
    }

    /// When the live re-check of unconfirmed exits next falls due (its own backoff), or
    /// `None` while none is owed. The scheduler passes the project then, so a settled exit
    /// continues its task at the backoff and not on the next 30-second safety tick.
    pub(crate) fn exit_recheck_due(&self) -> Option<std::time::Instant> {
        let recheck = self.exit_recheck.lock().unwrap_or_else(|e| e.into_inner());
        if recheck.attempts.is_empty() {
            None
        } else {
            recheck.next
        }
    }

    /// Whether any attempt qualifies for the live re-check (one read, no process scan).
    pub(crate) async fn unconfirmed_exits_pending(&self) -> CoreResult<bool> {
        self.host
            .executor
            .read_store(|store| {
                if !store.exit_recovery_candidates()?.0 {
                    return Ok(false);
                }
                store.read(|db| Ok(!unconfirmed_attempts(db)?.is_empty()))
            })?
            .await
            .map_err(|_| CoreError::Refused("native_host_closed"))?
    }

    /// Settles [`unconfirmed_attempts`] with the same process evidence, writes and
    /// event as startup recovery's settlement without an engine
    /// ([`no_engine_process_tx`], [`settle_without_engine_attempts_tx`]; evidence
    /// `unconfirmed_exit_and_no_engine_process_in_project`), in one transaction that
    /// re-reads the rows. It never signals, kills or relaunches anything. While an
    /// engine process may still work in the project nothing changes and the check
    /// backs off (15 s, doubling to 10 min; a changed set of attempts is looked at at
    /// once). A settled task that no driver runs and that only that exit held, in
    /// Automatic, continues like any automatic stop
    /// ([`lifecycle::automatic::exit_settled_tx`]); any other task keeps its state and
    /// is an ordinary interrupted turn for its owner, and an answered stop question
    /// owed a relaunch gets it.
    pub(super) async fn resettle_unconfirmed_exits_from(
        self: &Arc<Self>,
        engine_proc: &std::path::Path,
    ) -> CoreResult<bool> {
        if *self.stop.borrow() {
            return Ok(false);
        }
        let (attempts, late) = self
            .host
            .executor
            .read_store(|store| {
                let (exits, late) = store.exit_recovery_candidates()?;
                if !exits && !late {
                    return Ok((Vec::new(), BTreeMap::new()));
                }
                store.read(|db| Ok((unconfirmed_attempts(db)?, late_question_commands(db, None)?)))
            })?
            .await
            .map_err(|_| CoreError::Refused("native_host_closed"))??;
        let scan_exits = {
            let mut recheck = self.exit_recheck.lock().unwrap_or_else(|e| e.into_inner());
            if attempts.is_empty() {
                *recheck = ExitRecheck::default();
            }
            if recheck.attempts != attempts {
                *recheck = ExitRecheck {
                    attempts: attempts.clone(),
                    ..ExitRecheck::default()
                };
            }
            !attempts.is_empty()
                && recheck
                    .next
                    .is_none_or(|at| std::time::Instant::now() >= at)
        };
        if !scan_exits && late.is_empty() {
            return Ok(!attempts.is_empty());
        }
        // The serial lane of automatic continuation and owner controls: no driver of
        // these tasks is started by them while this pass decides.
        let Some(serial) = self.background_control().await else {
            return Ok(false);
        };
        let mut driven = std::collections::BTreeSet::new();
        for task in attempts.iter().map(|(task, _)| task).chain(late.keys()) {
            if self.driven(task).await || self.archive_fenced(task, true).await? {
                driven.insert(task.clone());
            }
        }
        let root = self.host.root.clone();
        let engine_proc = engine_proc.to_owned();
        // The attempts still unconfirmed after this pass, and whether any was settled.
        let (remaining, settled, question_drivers) = self
            .host
            .executor
            .write(move |db| {
                let open = unconfirmed_attempts(db)?;
                let settled = if scan_exits
                    && !open.is_empty()
                    && no_engine_process_tx(db, &root, &engine_proc, "recheck", &open)?
                {
                    let eligible = open
                        .into_iter()
                        .filter(|pair| attempts.binary_search(pair).is_ok())
                        .collect();
                    settle_without_engine_attempts_tx(
                        db,
                        eligible,
                        "unconfirmed_exit_and_no_engine_process_in_project",
                        Some(&driven),
                        &mut Vec::new(),
                    )?
                } else {
                    Default::default()
                };
                let mut candidates = settled.clone();
                candidates.extend(late.into_keys());
                let mut question_drivers = Vec::new();
                for task in candidates.iter().filter(|t| !driven.contains(*t)) {
                    let resumed = isolated(db, || {
                        if let Some(owner) =
                            resume_settled_question_tx(db, task, settled.contains(task))?
                        {
                            return Ok(Some(owner));
                        }
                        if settled.contains(task) {
                            lifecycle::automatic::exit_settled_tx(db, task)?;
                        }
                        Ok(None)
                    });
                    match resumed {
                        Ok(Some(owner)) => question_drivers.push((task.clone(), owner)),
                        Ok(None) => {}
                        Err(error) => eprintln!(
                            "workspace-service: exit recovery left task {task} held ({})",
                            error.code()
                        ),
                    }
                }
                let remaining = unconfirmed_attempts(db)?;
                let now = cortex_core::now();
                for (task, attempt) in &remaining {
                    record_exit_timeout_tx(db, task, attempt, &now)?;
                }
                Ok((remaining, !settled.is_empty(), question_drivers))
            })?
            .await
            .map_err(|_| CoreError::Refused("native_host_closed"))??;
        for (task, owner) in question_drivers {
            if !self.archive_fenced(&task, true).await? {
                self.resume_task(task, owner).await?;
            }
        }
        drop(serial);
        let pending = !remaining.is_empty();
        if scan_exits {
            let mut recheck = self.exit_recheck.lock().unwrap_or_else(|e| e.into_inner());
            if pending {
                recheck.attempts = remaining;
                recheck.delay = if recheck.delay.is_zero() {
                    RECHECK_FIRST
                } else {
                    (recheck.delay * 2).min(RECHECK_MAX)
                };
                recheck.next = Some(std::time::Instant::now() + recheck.delay);
            } else {
                *recheck = ExitRecheck::default();
            }
        }
        if settled {
            let _ = self.continue_owed_tasks().await;
        }
        Ok(pending)
    }
}

#[cfg(test)]
#[path = "native_recovery_legacy_tests.rs"]
mod legacy_tests;

// Recovery unit tests exercise the same scanner against per-project proc entries.
#[cfg(test)]
pub(super) mod fixture {
    use super::*;
    use std::path::{Path, PathBuf};

    pub(crate) fn engine_proc(project: &Path) -> PathBuf {
        let proc_root = project.join("fixture-proc");
        std::fs::create_dir_all(&proc_root).unwrap();
        proc_root
    }

    pub(crate) fn engine(project: &Path, cwd: &Path) -> PathBuf {
        let pid = if std::process::id() == 1 { "2" } else { "1" };
        let entry = engine_proc(project).join(pid);
        std::fs::create_dir(&entry).unwrap();
        std::fs::write(entry.join("cmdline"), b"codex-acp\0").unwrap();
        std::os::unix::fs::symlink(cwd, entry.join("cwd")).unwrap();
        entry
    }

    /// One entry of a scratch proc table: a stat file with the given start identity, an
    /// engine-like command line and a working directory link (or, with `cwd` of `None`,
    /// a plain file there, which reads as an unreadable link). The identity a peer
    /// registry names to make it a member.
    pub(crate) fn peer_entry(table: &Path, pid: u32, start: &str, cwd: Option<&Path>) {
        let entry = table.join(pid.to_string());
        std::fs::create_dir_all(&entry).unwrap();
        std::fs::write(
            entry.join("stat"),
            format!("{pid} (codex-acp) S 1 1 1 0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0 {start} 0"),
        )
        .unwrap();
        std::fs::write(entry.join("cmdline"), b"codex-acp\0").unwrap();
        let link = entry.join("cwd");
        match cwd {
            Some(cwd) => std::os::unix::fs::symlink(cwd, link).unwrap(),
            None => std::fs::write(link, b"not a symlink").unwrap(),
        }
    }

    /// A neighbor the scan of the whole table could not rule out: every file it would
    /// read is unreadable.
    pub(crate) fn unreadable_neighbor(table: &Path, pid: u32) {
        let entry = table.join(pid.to_string());
        std::fs::create_dir_all(&entry).unwrap();
        for name in ["stat", "cmdline", "comm"] {
            std::fs::create_dir(entry.join(name)).unwrap();
        }
        std::fs::write(entry.join("cwd"), b"not a symlink").unwrap();
    }

    impl Runtime {
        pub(crate) async fn recover_fixture(self: &Arc<Self>) -> CoreResult<()> {
            self.recover_from(&engine_proc(&self.host.root)).await
        }
        /// One scheduler pass's re-check of unconfirmed exits, against the fixture table.
        pub(crate) async fn resettle_fixture(self: &Arc<Self>) -> CoreResult<bool> {
            self.resettle_unconfirmed_exits_from(&engine_proc(&self.host.root))
                .await
        }
        /// Lets `elapsed` of the re-check's own backoff pass without waiting for it: the
        /// deadline `exit_recheck_due` reports moves that much earlier, exactly as the
        /// wall clock would have moved it.
        pub(crate) fn elapse_exit_recheck(&self, elapsed: std::time::Duration) {
            let mut recheck = self.exit_recheck.lock().unwrap_or_else(|e| e.into_inner());
            recheck.next = recheck.next.and_then(|at| at.checked_sub(elapsed));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::fixture::{peer_entry, unreadable_neighbor};
    use super::*;
    use crate::{native_runtime::UnqualifiedRoutes, Config, LaunchSpec, Service};
    use std::{
        future::Future,
        os::unix::fs::PermissionsExt,
        task::{Context, Poll, Waker},
        time::Duration,
    };

    #[test]
    fn engine_process_probe_excludes_unrelated_roots_but_not_unreadable_cwd() {
        let scratch =
            std::env::temp_dir().join(format!("engine-probe-{}", crate::identity().unwrap()));
        let root = scratch.join("project");
        let entry = fixture::engine(&root, &scratch);
        let proc_root = fixture::engine_proc(&root);
        assert!(!engine_process_in(&proc_root, std::slice::from_ref(&root)));

        // A non-symlink cwd yields EINVAL, not process-disappeared evidence.
        let cwd = entry.join("cwd");
        std::fs::remove_file(&cwd).unwrap();
        std::fs::write(&cwd, b"not a symlink").unwrap();
        assert!(engine_process_in(&proc_root, std::slice::from_ref(&root)));
        assert!(engine_process_in(&proc_root.join("missing"), &[root]));
        std::fs::remove_dir_all(scratch).unwrap();
    }

    #[test]
    fn a_fenced_decision_names_each_holder_in_one_bounded_sanitized_line() {
        let scratch =
            std::env::temp_dir().join(format!("engine-fence-{}", crate::identity().unwrap()));
        let root = scratch.join("project");
        let proc_root = fixture::engine_proc(&root);
        // Nothing to hold the decision: it is clear.
        assert!(fence_scan(&proc_root, std::slice::from_ref(&root)).clear());
        // Twelve engine-like processes hiding their working directory, hostile names.
        for pid in 4_000_000_000u32..4_000_000_012 {
            let entry = proc_root.join(pid.to_string());
            std::fs::create_dir(&entry).unwrap();
            std::fs::write(
                entry.join("cmdline"),
                b"/secret/bin/codex-acp\0--token=hunter2\0",
            )
            .unwrap();
            std::fs::write(entry.join("cwd"), b"not a symlink").unwrap();
            std::fs::write(entry.join("comm"), format!("evil\ncomm/{pid} with spaces")).unwrap();
            std::fs::write(
                entry.join("stat"),
                format!("{pid} (x y) S 1 1 1 0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0 7{pid} 0"),
            )
            .unwrap();
        }
        let fence = fence_scan(&proc_root, std::slice::from_ref(&root));
        assert!(!fence.clear());
        // The early-exit reference and the collecting scan decide alike.
        assert!(engine_process_in(&proc_root, std::slice::from_ref(&root)));
        assert_eq!((fence.total, fence.holders.len()), (12, HOLDER_LIMIT));
        assert!(fence.table.is_none());
        let line = decision_line(
            "recheck",
            &[("task-1".into(), "attempt-1".into())],
            &fence,
            1_700_000_000,
            "system",
        );
        assert!(
            !line.contains('\n') && line.len() < 1200,
            "{} bytes",
            line.len()
        );
        for expected in [
            "decision=recheck outcome=fenced",
            "at=1700000000",
            "attempts=1 first=task-1/attempt-1 view=system",
            "holders=12",
            "more=4",
            "[pid=4000000000 start=74000000000 comm=evil_comm_40000 why=cwd_unreadable errno=22]",
        ] {
            assert!(line.contains(expected), "{expected} missing from {line}");
        }
        for leaked in ["secret", "hunter2", "spaces", "/"] {
            assert!(
                !line.replace("task-1/attempt-1", "").contains(leaked),
                "{leaked}: {line}"
            );
        }
        // An unreadable table is its own named reason, never a silent clear.
        let missing = fence_scan(&proc_root.join("missing"), std::slice::from_ref(&root));
        assert!(!missing.clear() && missing.table.is_some());
        let unreadable = decision_line("startup", &[], &missing, 1, "system");
        assert!(
            unreadable.contains("outcome=unreadable")
                && unreadable.contains("table_unreadable errno=2")
        );
        // A clear decision is logged too, so "clear" and "no decision" differ afterwards.
        let clear = decision_line(
            "startup",
            &[("t".into(), "a".into())],
            &fence_scan(
                &fixture::engine_proc(&scratch.join("empty").join("project")),
                &[],
            ),
            2,
            "registry",
        );
        assert!(
            clear.contains("decision=startup outcome=clear")
                && clear.contains("view=registry holders=0"),
            "{clear}"
        );
        // A visible process inside the project is the other reason a decision stays fenced.
        let other = scratch.join("other").join("project");
        let visible = fixture::engine(&other, &other);
        let fence = fence_scan(&fixture::engine_proc(&other), std::slice::from_ref(&other));
        assert_eq!(
            (fence.total, fence.holders[0].candidate.why),
            (1, "cwd_in_project")
        );
        assert!(!fence.holders[0].candidate.opaque && fence.holders[0].candidate.errno.is_none());
        drop(visible);
        std::fs::remove_dir_all(scratch).unwrap();
    }

    /// The registry format, on text only: exact `<pid> <start>` lines, repeats listed
    /// once, anything else refused so that a damaged record keeps the decision fenced.
    #[test]
    fn a_peer_registry_accepts_only_exact_identities() {
        assert_eq!(
            parse_registry("10 111\n20 222\n10 111\n").unwrap(),
            [(10, "111".to_owned()), (20, "222".to_owned())]
        );
        assert!(parse_registry("").unwrap().is_empty());
        for bad in [
            "10",
            "10 ",
            "x 1",
            "10 1x",
            "10 1 2",
            " 10 1",
            "10  1",
            "-1 1",
            "10 123456789012345678901",
        ] {
            assert_eq!(
                parse_registry(bad).unwrap_err().kind(),
                std::io::ErrorKind::InvalidData,
                "{bad:?}"
            );
        }
        let many: String = (1..=REGISTRY_LIMIT + 1)
            .map(|pid| format!("{pid} 1\n"))
            .collect();
        assert!(parse_registry(&many).is_err());
        let most: String = (1..=REGISTRY_LIMIT)
            .map(|pid| format!("{pid} 1\n"))
            .collect();
        assert_eq!(parse_registry(&most).unwrap().len(), REGISTRY_LIMIT);
    }

    /// Membership first, then the production rules, on a scratch table: a registered
    /// peer counts while its exact identity lives; a reused pid, a vanished one and an
    /// unregistered neighbor do not; a registered peer that cannot be read counts.
    #[test]
    fn a_registered_peer_counts_only_while_its_exact_identity_lives() {
        let scratch =
            std::env::temp_dir().join(format!("engine-registry-{}", crate::identity().unwrap()));
        let root = scratch.join("project");
        let table = fixture::engine_proc(&root);
        let registry = table.join(".peer-registry");
        let roots = [root.clone()];
        let scan = |text: &str| {
            std::fs::write(&registry, text).unwrap();
            fence_scan(&table, &roots)
        };
        // Nobody registered: clear, whatever else the table holds.
        unreadable_neighbor(&table, 4_000_000_100);
        peer_entry(&table, 4_000_000_101, "501", Some(&root));
        assert!(scan("").clear());
        // A registered, readable peer inside the project holds the decision.
        let held = scan("4000000101 501\n");
        assert_eq!(
            (held.total, held.holders[0].candidate.why),
            (1, "cwd_in_project")
        );
        assert_eq!(held.holders[0].candidate.expected.as_deref(), Some("501"));
        assert_eq!(held.holders[0].candidate.observed.as_deref(), Some("501"));
        assert!(!held.holders[0].candidate.opaque);
        // Its pid reused by another process (other start identity): no longer the peer.
        assert!(scan("4000000101 999\n").clear());
        // Gone: not a candidate either.
        assert!(scan("4000000199 501\n").clear());
        // A registered peer outside every project root does not count (production rule).
        peer_entry(&table, 4_000_000_102, "502", Some(&scratch));
        assert!(scan("4000000102 502\n").clear());
        // An owned peer whose working directory cannot be read counts, with its errno.
        peer_entry(&table, 4_000_000_103, "503", None);
        let opaque = scan("4000000103 503\n");
        assert_eq!(
            (opaque.total, opaque.holders[0].candidate.why),
            (1, "cwd_unreadable")
        );
        assert!(opaque.holders[0].candidate.opaque);
        // An owned peer whose stat cannot be read counts as opaque too (fail-closed).
        let entry = table.join("4000000104");
        std::fs::create_dir_all(entry.join("stat")).unwrap();
        let stat = scan("4000000104 1\n");
        assert_eq!(
            (stat.total, stat.holders[0].candidate.why),
            (1, "registered_stat_unreadable")
        );
        std::fs::remove_dir_all(&entry).unwrap();
        // A damaged or missing registry holds the decision and names the table error.
        let damaged = scan("4000000101\n");
        assert!(!damaged.clear() && damaged.table.is_some());
        std::fs::remove_file(&registry).unwrap();
        // Without a registry the same table is the whole-table scan, and the neighbor holds.
        let whole = fence_scan(&table, &roots);
        assert!(
            !whole.clear()
                && whole
                    .holders
                    .iter()
                    .any(|h| h.candidate.pid == 4_000_000_100)
        );
        std::fs::remove_dir_all(scratch).unwrap();
    }

    /// A fence names its holders as the decision itself saw them: the registered
    /// identity, what the scan observed of that pid, and the reason. Nothing is read by
    /// pid after the decision, so a holder that leaves, or whose pid another process
    /// reuses, is still named by the identity the decision met.
    #[test]
    fn a_holder_keeps_the_identity_its_decision_observed() {
        let scratch =
            std::env::temp_dir().join(format!("engine-identity-{}", crate::identity().unwrap()));
        let root = scratch.join("project");
        let table = fixture::engine_proc(&root);
        let registry = table.join(".peer-registry");
        let roots = [root.clone()];
        let scan = |text: &str| {
            std::fs::write(&registry, text).unwrap();
            fence_scan(&table, &roots)
        };
        let line_of = |fence: &Fence| decision_line("recheck", &[], fence, 1, "registry");

        // (a) A registered peer whose stat cannot be read is still named, with the identity
        // the registry expected and an explicit `unobserved`, never an invented start.
        std::fs::create_dir_all(table.join("4000000104").join("stat")).unwrap();
        let unreadable = scan("4000000104 77\n");
        let holder = &unreadable.holders[0].candidate;
        assert_eq!(
            (holder.pid, holder.why),
            (4_000_000_104, "registered_stat_unreadable")
        );
        assert_eq!(
            (holder.expected.as_deref(), holder.observed.as_deref()),
            (Some("77"), None)
        );
        let line = line_of(&unreadable);
        assert!(
            line.contains(
                "[pid=4000000104 start=unobserved comm=? why=registered_stat_unreadable errno="
            ) && line.contains(" registered=77]"),
            "{line}"
        );
        // The same holds for a stat that is readable but not a stat.
        std::fs::remove_dir_all(table.join("4000000104")).unwrap();
        std::fs::create_dir_all(table.join("4000000105")).unwrap();
        std::fs::write(table.join("4000000105").join("stat"), "garbage").unwrap();
        let garbled = line_of(&scan("4000000105 78\n"));
        assert!(
            garbled.contains("[pid=4000000105 start=unobserved comm=? why=registered_stat_unparseable errno=0 registered=78]"),
            "{garbled}"
        );
        std::fs::remove_dir_all(table.join("4000000105")).unwrap();

        // (b) The peer departs after the decision: the decision's own account is unchanged.
        let entry = peer_entry_at(&table, 4_000_000_106, "601", &root);
        let held = scan("4000000106 601\n");
        let before = line_of(&held);
        assert!(
            before.contains("[pid=4000000106 start=601 comm=codex-acp why=cwd_in_project errno=0 registered=601]"),
            "{before}"
        );
        std::fs::remove_dir_all(&entry).unwrap();
        assert_eq!(line_of(&held), before);

        // (c) The pid is reused after the decision: the successor's start and name never
        // replace the identity the decision met.
        let entry = peer_entry_at(&table, 4_000_000_107, "701", &root);
        let held = scan("4000000107 701\n");
        let before = line_of(&held);
        std::fs::write(
            entry.join("stat"),
            "4000000107 (other) S 1 1 1 0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0 999 0",
        )
        .unwrap();
        std::fs::write(entry.join("comm"), "successor\n").unwrap();
        let after = line_of(&held);
        assert_eq!(after, before);
        assert!(
            after.contains("start=701 comm=codex-acp") && after.contains("registered=701"),
            "{after}"
        );
        assert!(
            !after.contains("999") && !after.contains("successor"),
            "{after}"
        );
        // A name read under a start identity that has since changed is not trusted.
        assert_eq!(comm_while(&table, 4_000_000_107, "701"), "?");
        assert_eq!(comm_while(&table, 4_000_000_107, "999"), "successor");
        std::fs::remove_dir_all(&entry).unwrap();

        // Whole-table view: a candidate whose start cannot be read keeps its pid and reason
        // with `start=unobserved` and no `registered` (no registry claim exists).
        std::fs::remove_file(&registry).unwrap();
        unreadable_neighbor(&table, 4_000_000_108);
        let whole = fence_scan(&table, &roots);
        let line = decision_line("startup", &[], &whole, 1, "system");
        assert!(
            line.contains("[pid=4000000108 start=unobserved comm=? why=")
                && !line.contains("registered="),
            "{line}"
        );
        std::fs::remove_dir_all(scratch).unwrap();
    }

    /// A readable, engine-like peer inside `root` with a `comm` file.
    fn peer_entry_at(
        table: &std::path::Path,
        pid: u32,
        start: &str,
        root: &std::path::Path,
    ) -> std::path::PathBuf {
        peer_entry(table, pid, start, Some(root));
        let entry = table.join(pid.to_string());
        std::fs::write(entry.join("comm"), "codex-acp\n").unwrap();
        entry
    }

    /// The registry never lists the table: its peers are found by pid alone, so a table
    /// directory that can be searched but not listed (mode 0333) changes nothing for a
    /// registered peer, while the whole-table scan of it fails.
    #[test]
    fn a_registry_scan_never_lists_the_process_table() {
        let scratch =
            std::env::temp_dir().join(format!("engine-nolist-{}", crate::identity().unwrap()));
        let root = scratch.join("project");
        let table = fixture::engine_proc(&root);
        peer_entry(&table, 4_000_000_201, "601", Some(&root));
        let registry = scratch.join("peers");
        std::fs::write(&registry, "4000000201 601\n").unwrap();
        let roots = [root.clone()];
        std::fs::set_permissions(&table, std::fs::Permissions::from_mode(0o333)).unwrap();
        let mut named = Vec::new();
        let registered = visit_registered(&registry, &table, &roots, |c| {
            named.push(c.pid);
            false
        });
        // A user that ignores directory modes (root) can list it anyway.
        let listable = std::fs::read_dir(&table).is_ok();
        let whole = visit_table(&table, &roots, |_| false);
        std::fs::set_permissions(&table, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(registered.unwrap(), false);
        assert_eq!(named, [4_000_000_201]);
        assert_eq!(whole.is_ok(), listable);
        std::fs::remove_dir_all(scratch).unwrap();
    }

    /// An excluded neighbor that no read of the whole table could rule out (every file
    /// of it unreadable) cannot hold either real decision, startup or recheck, once the
    /// scan takes its candidates from the registry; the same table without the registry
    /// does fence on it. Only scratch files: no process of the host is involved.
    #[test]
    fn an_excluded_unreadable_neighbor_cannot_hold_startup_or_recheck() {
        use cortex_core::{OpenMode, Store};
        let root =
            std::env::temp_dir().join(format!("engine-neighbor-{}", crate::identity().unwrap()));
        std::fs::create_dir(&root).unwrap();
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
        let store = Store::open(
            crate::native_runtime::key(&root).unwrap(),
            OpenMode::Initialize,
        )
        .unwrap();
        let table = fixture::engine_proc(&root);
        unreadable_neighbor(&table, 4_000_000_301);
        let open = [("t".to_owned(), "a".to_owned())];
        let decide = |decision: &str| {
            store
                .write(|db| no_engine_process_tx(db, &root, &table, decision, &open))
                .unwrap()
        };
        // The whole-table scan has no way to rule the neighbor out: both decisions fence.
        assert!(!decide("startup") && !decide("recheck"));
        // The registry names nobody: the neighbor is not looked at, both decisions clear.
        std::fs::write(table.join(".peer-registry"), "").unwrap();
        assert!(decide("startup") && decide("recheck"));
        // A registered peer that is really there still holds both, and only that peer.
        peer_entry(&table, 4_000_000_302, "701", Some(&root));
        std::fs::write(table.join(".peer-registry"), "4000000302 701\n").unwrap();
        assert!(!decide("startup") && !decide("recheck"));
        let fence = fence_scan(&table, std::slice::from_ref(&root));
        assert_eq!(
            fence
                .holders
                .iter()
                .map(|h| h.candidate.pid)
                .collect::<Vec<_>>(),
            [4_000_000_302]
        );
        drop(store);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn coordinator_stop_recovery_waits_for_the_exact_command_receipt() {
        use cortex_core::{lifecycle::TaskMachine, OpenMode, Store};
        let root =
            std::env::temp_dir().join(format!("coordinator-stop-{}", crate::identity().unwrap()));
        std::fs::create_dir(&root).unwrap();
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
        let store = Store::open(
            crate::native_runtime::key(&root).unwrap(),
            OpenMode::Initialize,
        )
        .unwrap();
        TaskMachine::new(&store)
            .create("t", "Stop recovery", "owner")
            .unwrap();
        store.write(|db| {
            db.execute("INSERT INTO delegation_provisioning(idempotency_key,task_id,attempt_id,role_id,step,status,channel_id,owner_epoch,created_at,updated_at)
                VALUES ('assignment','t','attempt','worker-general','ready','ambiguous','stopped',1,'now','now')", [])?;
            db.execute("INSERT INTO capacity_reservations VALUES ('r','fixture','t','assignment','attempt','worker','ambiguous','0','0',NULL)", [])?;
            lifecycle::event_tx(db, "t", "WORKER_STOPPED_BY_COORDINATOR",
                json!({"attempt":"attempt","worker_channel":"stopped","assignment_ref":"assignment","revision":1}))?;
            for channel in ["stopped", "sibling"] {
                db.execute("INSERT INTO runtime_requests VALUES ('t','command',?,'command_run','bound','{\"complete\":false}')", [channel])?;
            }
            let check = |db: &rusqlite::Transaction<'_>| {
                Ok::<String, CoreError>(db.query_row("SELECT state FROM capacity_reservations WHERE reservation_id='r'", [], |r| r.get(0))?)
            };
            assert!(!release_attempt_tx(db, "t", "attempt", "no_engine_process")?);
            assert_eq!(check(db)?, "ambiguous");
            db.execute("UPDATE runtime_requests SET result_json='{\"settled\":true,\"outcome\":\"unknown\"}' WHERE actor='stopped'", [])?;
            assert!(!release_attempt_tx(db, "t", "attempt", "no_engine_process")?);
            db.execute("UPDATE runtime_requests SET result_json='{\"settled\":true,\"failure\":\"owner_stopped\"}' WHERE actor='stopped'", [])?;
            assert!(release_attempt_tx(db, "t", "attempt", "no_engine_process")?);
            assert_eq!(check(db)?, "released");
            Ok(())
        }).unwrap();
        drop(store);
        std::fs::remove_dir_all(root).unwrap();
    }

    // A local ACP handshake only. It never calls a tool, contacts a provider,
    // or ends a prompt before the test has inspected the recovery coordinator.
    struct RestartPeer;

    impl crate::native_runtime::NativeRoutes for RestartPeer {
        fn route(
            &self,
            root: &std::path::Path,
            role: &str,
        ) -> CoreResult<crate::native_sessions::SessionRoute> {
            use cortex_engine::environment::{EngineKind, LaunchSpec};
            assert_eq!(role, "orchestrator");
            let script = r#"
config='[{"id":"model","type":"select","currentValue":"fixture","options":[{"value":"fixture","name":"Fixture"}]},{"id":"mode","type":"select","currentValue":"read-only","options":[{"value":"read-only","name":"Read Only"}]}]'
while IFS= read -r line; do
    id=${line#*\"id\":}
    id=${id%%,*}
    id=${id%%\}*}
    case "$line" in
        *'"method":"initialize"'*)
            printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":1,"agentCapabilities":{}}}\n' "$id" ;;
        *'"method":"session/new"'*)
            printf '{"jsonrpc":"2.0","id":%s,"result":{"sessionId":"coordinator-wire-session","configOptions":%s}}\n' "$id" "$config" ;;
        *'"method":"session/set_config_option"'*)
            printf '{"jsonrpc":"2.0","id":%s,"result":{"configOptions":%s}}\n' "$id" "$config" ;;
    esac
done
"#;
            Ok(crate::native_sessions::SessionRoute {
                launch: LaunchSpec {
                    engine: EngineKind::Codex,
                    executable: "/bin/sh".into(),
                    args: vec!["-c".into(), script.into()],
                    cwd: root.into(),
                    native_home: root.into(),
                    credential_directory: root.into(),
                    base_environment: Default::default(),
                    codex_launcher: None,
                    confinement: None,
                },
                relay: "/bin/false".into(),
                broker_parent: crate::native_runtime::key(root)?.directory(),
                connection: "fixture".into(),
                connection_limit: 1,
                model: "fixture".into(),
                parameters: Default::default(),
                instructions: "Local restart fixture".into(),
                deadline: Duration::from_secs(5),
            })
        }
    }

    async fn restart_unregistered_worker(opaque: bool, excluded_neighbor: bool) {
        let root =
            std::env::temp_dir().join(format!("restart-worker-{}", crate::identity().unwrap()));
        std::fs::create_dir(&root).unwrap();
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
        let key = crate::native_runtime::key(&root).unwrap();
        let store =
            cortex_core::Store::open(key.clone(), cortex_core::OpenMode::Initialize).unwrap();
        cortex_core::lifecycle::TaskMachine::new(&store)
            .create("t", "Fixture", "owner")
            .unwrap();
        store.write(|db| {
            db.execute("UPDATE runtime_tasks SET state='EXECUTING',revision=1 WHERE task_id='t'", [])?;
            lifecycle::event_tx(db, "t", "NATIVE_TASK_ADOPTED", json!({"execution_host":"rust"}))?;
            db.execute("INSERT INTO runtime_nodes VALUES ('t',1,'node','worker-backend-dev','Work','[]','[\"src\"]','execution','running','old-assignment',NULL)", [])?;
            db.execute("INSERT INTO delegation_provisioning
                (idempotency_key,task_id,attempt_id,role_id,step,status,channel_id,engine_session_ref,owner_epoch,created_at,updated_at)
                VALUES ('old-assignment','t','old-attempt','worker-backend-dev','ready','ready','old-channel','old-wire-session',1,'now','now')", [])?;
            db.execute("INSERT INTO trusted_channels(channel_id,secret_hash,task_id,principal_thread_id,role,assignment_id,attempt_id,owner_epoch,issued_at)
                VALUES ('old-channel','fixture','t','thread','worker','old-assignment','old-attempt',1,'now')", [])?;
            db.execute("INSERT INTO capacity_reservations
                VALUES ('old-slot','fixture','t','old-assignment','old-attempt','worker','reserved','now','now',NULL)", [])?;
            Ok(())
        }).unwrap();
        drop(store);
        let proc_root = fixture::engine_proc(&root);
        if opaque {
            let entry = fixture::engine(&root, &root);
            let cwd = entry.join("cwd");
            std::fs::remove_file(&cwd).unwrap();
            std::fs::write(cwd, "not a symlink").unwrap();
        }
        if excluded_neighbor {
            // A neighbor no read of the whole table could rule out, which the registry
            // (naming nobody) leaves unlooked-at: startup recovery decides without it.
            unreadable_neighbor(&proc_root, 4_000_000_401);
            std::fs::write(proc_root.join(".peer-registry"), "").unwrap();
        }
        let path = root.clone();
        let runtime = Arc::new(
            tokio::task::spawn_blocking(move || {
                Runtime::open(&path, "project", Arc::new(RestartPeer))
            })
            .await
            .unwrap()
            .unwrap(),
        );
        let store = cortex_core::Store::open(key, cortex_core::OpenMode::LiveReadOnly).unwrap();
        runtime.recover_from(&proc_root).await.unwrap();
        if !opaque {
            tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    let ready = store.read(|db| Ok(db.query_row(
                        "SELECT EXISTS(SELECT 1 FROM delegation_provisioning p
                            JOIN runtime_events e ON e.task_id=p.task_id AND e.type='NATIVE_SESSION_CONFIGURED'
                                AND json_extract(e.payload_json,'$.channel_id')=p.channel_id
                            WHERE p.task_id='t' AND p.role_id='orchestrator' AND p.status='ready')",
                        [], |r| r.get::<_, bool>(0),
                    )?)).unwrap();
                    if ready {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            }).await.unwrap_or_else(|_| {
                let events = store.read(|db| Ok(db.query_row(
                    "SELECT group_concat(type || ':' || coalesce(json_extract(payload_json,'$.reason'),json_extract(payload_json,'$.error'),''))
                     FROM runtime_events WHERE task_id='t'", [], |r| r.get::<_, String>(0),
                )?));
                panic!("confirmed exit did not provision the recovery coordinator: {events:?}");
            });
        }
        store.read(|db| {
            let old: (String, String, bool, String) = db.query_row(
                "SELECT p.status,c.state,ch.revoked_at IS NOT NULL,p.engine_session_ref
                 FROM delegation_provisioning p JOIN capacity_reservations c USING(attempt_id)
                 JOIN trusted_channels ch USING(channel_id) WHERE p.attempt_id='old-attempt'",
                [], |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?)),
            )?;
            assert!(old.2, "old channel must be fenced in both branches");
            assert_eq!(old.3, "old-wire-session");
            let total: i64 = db.query_row("SELECT count(*) FROM delegation_provisioning", [], |r| r.get(0))?;
            if opaque {
                assert_eq!((&*old.0, &*old.1, total), ("ambiguous", "ambiguous", 1));
                assert!(db.query_row(
                    "SELECT EXISTS(SELECT 1 FROM runtime_events e, json_each(e.payload_json,'$.attempts') a
                        WHERE e.task_id='t' AND e.type='NATIVE_PROCESS_UNCONFIRMED' AND a.value='old-attempt')",
                    [], |r| r.get::<_, bool>(0),
                )?);
                assert!(db.query_row(
                    "SELECT EXISTS(SELECT 1 FROM runtime_events WHERE task_id='t' AND type='NATIVE_RECOVERY_REQUIRED'
                        AND json_extract(payload_json,'$.reason')='native_session_outcome_unknown')",
                    [], |r| r.get::<_, bool>(0),
                )?);
                assert_eq!(db.query_row("SELECT count(*) FROM trusted_channels WHERE revoked_at IS NULL", [], |r| r.get::<_, i64>(0))?, 0);
            } else {
                assert_eq!((&*old.0, &*old.1, total), ("terminated", "released", 2));
                assert!(db.query_row(
                    "SELECT EXISTS(SELECT 1 FROM runtime_events e, json_each(e.payload_json,'$.delegations') a
                        WHERE e.task_id='t' AND e.type='NATIVE_PROCESS_SETTLED'
                        AND json_extract(e.payload_json,'$.evidence')='service_gone_and_no_engine_process_in_project'
                        AND json_extract(a.value,'$.attempt')='old-attempt')",
                    [], |r| r.get::<_, bool>(0),
                )?);
                assert!(db.query_row(
                    "SELECT EXISTS(SELECT 1 FROM runtime_nodes n
                     JOIN runtime_events f ON f.task_id=n.task_id AND f.type='WORKER_FAILED'
                        AND json_extract(f.payload_json,'$.assignment_ref')=n.assignment_ref
                        AND json_extract(f.payload_json,'$.attempt_id')='old-attempt'
                        AND json_extract(f.payload_json,'$.failure_class')='runtime_restart'
                     JOIN runtime_events r ON r.task_id=n.task_id AND r.type='RETURNED_TO_COORDINATOR'
                        AND r.id>f.id AND json_extract(r.payload_json,'$.reason')='runtime_restart'
                        AND json_extract(r.payload_json,'$.handoff.assignment_ref')=n.assignment_ref
                        AND json_extract(r.payload_json,'$.worker_ending.attempt_id')='old-attempt'
                     WHERE n.task_id='t' AND n.revision=1 AND n.node_id='node'
                        AND n.assignment_ref='old-assignment' AND n.status='failed')",
                    [], |r| r.get::<_, bool>(0),
                )?);
                let fresh: (String, String, String) = db.query_row(
                    "SELECT p.attempt_id,p.engine_session_ref,ch.channel_id
                     FROM delegation_provisioning p
                     JOIN trusted_channels ch ON ch.task_id=p.task_id
                        AND ch.channel_id=p.channel_id AND ch.attempt_id=p.attempt_id
                     JOIN runtime_events e ON e.task_id=p.task_id AND e.type='NATIVE_SESSION_CONFIGURED'
                        AND json_extract(e.payload_json,'$.engine_session_ref')='native:'||p.attempt_id||':'||p.engine_session_ref
                        AND json_extract(e.payload_json,'$.channel_id')=ch.channel_id
                     WHERE p.task_id='t' AND p.role_id='orchestrator' AND p.status='ready'
                        AND ch.role='coordinator' AND ch.assignment_id IS NULL AND ch.revoked_at IS NULL",
                    [], |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?)),
                )?;
                assert_ne!(fresh.0, "old-attempt");
                assert_eq!(fresh.1, "coordinator-wire-session");
                assert_ne!(fresh.2, "old-channel");
            }
            Ok(())
        }).unwrap();

        runtime.shutdown().await;
        drop(runtime);
        drop(store);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn restart_unregistered_worker_with_proven_exit_returns_to_coordinator() {
        restart_unregistered_worker(false, false).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn restart_unregistered_worker_with_opaque_peer_fences_without_replacement() {
        restart_unregistered_worker(true, false).await;
    }

    /// The startup decision, end to end, with an excluded unreadable neighbor in the
    /// table: recovery returns to the coordinator just as with a clean table.
    #[tokio::test(flavor = "multi_thread")]
    async fn restart_unregistered_worker_ignores_an_excluded_unreadable_neighbor() {
        restart_unregistered_worker(false, true).await;
    }

    // Exercise the runtime stop and a fresh startup against one disposable store.
    // The snapshots model the durable writer commit immediately before delivery;
    // no adapter, owner store or host command is needed to reproduce this window.
    #[tokio::test]
    async fn restart_recovers_claimed_command_waits_without_answer_replan() {
        use std::os::unix::fs::DirBuilderExt;

        struct Scratch(std::path::PathBuf);
        impl Drop for Scratch {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let path = std::env::temp_dir().join(format!(
            "command-wait-restart-{}",
            crate::identity().unwrap()
        ));
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&path)
            .unwrap();
        let _scratch = Scratch(path.clone());
        let open = || {
            let path = path.clone();
            tokio::task::spawn_blocking(move || {
                Arc::new(Runtime::open(&path, "project", Arc::new(UnqualifiedRoutes)).unwrap())
            })
        };
        let runtime = open().await.unwrap();
        runtime
            .host
            .executor
            .publication(|store| {
                for task in ["unknown", "exited", "ready", "open", "answer", "ordinary"] {
                    cortex_core::lifecycle::TaskMachine::new(store)
                        .create(task, "Restart fixture", "owner")?;
                    store.write(|db| {
                        db.execute("UPDATE runtime_tasks SET state='EXECUTING',revision=1 WHERE task_id=?", [task])?;
                        lifecycle::event_tx(db, task, "NATIVE_TASK_ADOPTED", json!({"execution_host":"rust"}))?;
                        let (assignment, attempt, channel) =
                            (format!("{task}-assignment"), format!("{task}-attempt"), format!("{task}-channel"));
                        db.execute("INSERT INTO runtime_nodes VALUES (?,1,'work','worker-backend-dev','Work','[]','[]','execution','running',?,NULL)",
                            (task, &assignment))?;
                        db.execute("INSERT INTO delegation_provisioning
                            (idempotency_key,task_id,attempt_id,role_id,step,status,channel_id,engine_session_ref,owner_epoch,created_at,updated_at)
                            VALUES (?,?,?,'worker-backend-dev','ready','ready',?,'wire',1,'now','now')",
                            (&assignment, task, &attempt, &channel))?;
                        db.execute("INSERT INTO trusted_channels
                            (channel_id,secret_hash,task_id,principal_thread_id,role,assignment_id,attempt_id,owner_epoch,issued_at)
                            VALUES (?,'fixture',?,'thread','worker',?,?,1,'now')",
                            (&channel, task, &assignment, &attempt))?;
                        if task == "ordinary" {
                            return Ok(());
                        }
                        if task == "answer" {
                            let form = waits::QuestionForm {
                                question: "Which output?".into(), description: None,
                                options: vec![json!("Short"), json!("Long")],
                            };
                            let question = waits::request_tx_bound(db, task, &channel, "ask", &[form])?;
                            assert!(waits::answer_tx(db, task, question["question_id"].as_str().unwrap(), "Short", "text", Some("wire"))?);
                        } else {
                            let reference = format!("{task}-command");
                            db.execute("INSERT INTO runtime_requests VALUES (?,'launch',?,'command_run','fixture',?)",
                                (task, &channel, json!({"tool_call_ref":reference,"complete":false,"settled":false}).to_string()))?;
                            let identity = cortex_core::channels::Identity {
                                task: task.into(), attempt: attempt.clone(), principal: "thread".into(),
                                epoch: 1, role: "worker".into(), profile: Some("worker-backend-dev".into()),
                                stage: Some("execution".into()), read_only: false,
                                assignment: Some(assignment.clone()), session: Some("wire".into()),
                            };
                            assert_eq!(waits::request_command_tx(db, &identity, &channel, "wire", &reference, "wait")?["state"], "waiting");
                            if matches!(task, "exited" | "ready") {
                                db.execute("UPDATE runtime_requests SET result_json=? WHERE task_id=? AND request_key='launch'",
                                    (json!({"tool_call_ref":reference,"complete":true,"settled":true,"exit_code":7}).to_string(), task))?;
                            } else {
                                // Process absence is provable after boot changes, not its exit or effects.
                                lifecycle::event_tx(db, task, "NATIVE_COMMAND_PROCESS",
                                    json!({"ref":reference,"process_identity":{
                                        "boot_id":"00000000-0000-0000-0000-000000000001","pid":4242,
                                        "group":4242,"start_ticks":12345
                                    }}))?;
                            }
                            if task == "open" {
                                return Ok(());
                            }
                            let mut wait = waits::current_tx(db, task, &assignment)?.unwrap();
                            waits::refresh_command_tx(db, &mut wait, true)?;
                            if task == "ready" {
                                assert_eq!(wait["status"], "ready");
                                return Ok(());
                            }
                        }
                        let claimed = waits::claim_tx(db, task, &assignment, "wire")?.expect(task);
                        assert_eq!(claimed["wait"]["status"], "resuming");
                        assert_eq!(claimed["wait"]["question_id"].is_null(), task != "answer");
                        assert_eq!(claimed["wait"]["answer_ref"].is_null(), task != "answer");
                        Ok(())
                    })?;
                }
                Ok(())
            })
            .unwrap().await.unwrap().unwrap();
        runtime.shutdown().await;
        drop(runtime);

        let replacement = open().await.unwrap();
        replacement.recover_fixture().await.unwrap();
        replacement.shutdown().await;
        replacement.host.executor.read(|db| {
            for task in ["unknown", "exited", "ready", "open", "answer", "ordinary"] {
                let waits = waits::projection_tx(db, task)?;
                let answer_barrier: bool = db.query_row(
                    "SELECT EXISTS(SELECT 1 FROM runtime_events WHERE task_id=? AND type='NATIVE_RECOVERY_REQUIRED'
                        AND json_extract(payload_json,'$.reason')='native_answer_delivery_outcome_unknown')",
                    [task], |row| row.get(0))?;
                assert_eq!(answer_barrier, task == "answer", "{task}");
                let revision = domain::task_tx(db, task)?.1;
                assert_eq!(revision, 1, "{task}");
                if task == "ordinary" {
                    assert!(waits.is_empty());
                } else {
                    assert_eq!(waits.len(), 1);
                    assert_eq!(waits[0]["status"], "orphaned");
                    let claims: i64 = db.query_row(
                        "SELECT count(*) FROM runtime_events WHERE task_id=? AND type='WORKER_CONTINUATION_STARTED'",
                        [task], |row| row.get(0))?;
                    assert_eq!(claims, i64::from(!matches!(task, "open" | "ready")), "{task}: must not replay old delivery");
                }
                if task != "answer" {
                    let resumed: bool = db.query_row(
                        "SELECT EXISTS(SELECT 1 FROM runtime_events WHERE task_id=? AND type='NATIVE_RECOVERY_RESUMED'
                            AND json_extract(payload_json,'$.restart_resume')=1
                            AND json_extract(payload_json,'$.state')='EXECUTING'
                            AND json_extract(payload_json,'$.revision')=1)",
                        [task], |row| row.get(0))?;
                    assert!(resumed, "{task}");
                } else {
                    assert_eq!(waits[0]["reason"], "answer_continuation_unconfirmed");
                }
                if matches!(task, "unknown" | "exited" | "ready" | "open") {
                    let reference = format!("{task}-command");
                    let reason = if matches!(task, "ready" | "open") {
                        assert!(waits[0]["delivery_id"].is_null());
                        "native_session_lost"
                    } else {
                        "command_continuation_interrupted"
                    };
                    assert_eq!(waits[0]["reason"], reason);
                    assert_eq!(waits[0]["tool_call_ref"], reference);
                    assert_eq!(waits[0]["command_outcome"]["tool_call_ref"], reference);
                    let history = waits::command_wait_history(db, task, None)?;
                    assert_eq!(history[0]["tool_call_ref"], reference);
                    let observation = &history[0]["outcome"];
                    if matches!(task, "unknown" | "open") {
                        assert_eq!(observation["state"], "incomplete");
                        assert_eq!(observation["complete"], false);
                        assert!(observation["exit_code"].is_null());
                        assert_eq!(observation["failure"], "outcome_not_recorded");
                    } else {
                        assert_eq!(observation["state"], "exited");
                        assert_eq!(observation["exit_code"], 7);
                    }
                    assert_eq!(waits[0]["command_outcome"], *observation);
                    let runs: i64 = db.query_row(
                        "SELECT count(*) FROM runtime_requests WHERE task_id=? AND operation='command_run'",
                        [task], |row| row.get(0))?;
                    assert_eq!(runs, 1, "{task}: must not rerun command");
                }
            }
            Ok(())
        }).unwrap().await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn legacy_adoption_is_fenced_and_never_replays_unknown_effects() {
        use cortex_core::{lifecycle::TaskMachine, ownership::SchedulerOwner, OpenMode, Store};
        let root =
            std::env::temp_dir().join(format!("legacy-adoption-{}", crate::identity().unwrap()));
        std::fs::create_dir(&root).unwrap();
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
        let project = root.join("project");
        std::fs::create_dir(&project).unwrap();
        crate::project_guard::reserve(&project).unwrap();
        let key = crate::native_runtime::key(&project).unwrap();
        let store = Store::open(key.clone(), OpenMode::Initialize).unwrap();
        for (task, state) in [
            ("planning", "PLANNING"),
            ("worker", "EXECUTING"),
            ("review", "REVIEWING"),
            ("verification", "VERIFYING"),
            ("command", "PLANNING"),
            ("claimed", "EXECUTING"),
            ("outside", "EXECUTING"),
            ("paused", "PAUSED"),
            ("terminal", "COMPLETED"),
        ] {
            TaskMachine::new(&store)
                .create(task, "Fixture", "python-owner")
                .unwrap();
            store.write(|db| {
                db.execute("UPDATE runtime_tasks SET state=? WHERE task_id=?",(state,task))?;
                if ["planning","worker","review"].contains(&task) {
                    db.execute("INSERT INTO delegation_provisioning
                        (idempotency_key,task_id,attempt_id,role_id,step,status,owner_epoch,created_at,updated_at)
                        VALUES (?,?,?,'worker-backend-dev','ready','ready',1,'fixture','fixture')",
                        (task,task,task))?;
                    db.execute("INSERT INTO capacity_reservations VALUES (?,?,?,NULL,?,'worker','reserved','fixture','fixture',NULL)",
                        (task,"fake",task,task))?;
                }
                if task=="verification" {
                    lifecycle::event_tx(db,task,"CHECK_EXECUTION_STARTED",json!({"command_ref":"lost-check","revision":0}))?;
                }
                if task=="command" {
                    lifecycle::event_tx(db,task,"COMMAND_PROCESS_STARTED",json!({"tool_call_ref":"lost-command"}))?;
                }
                if task=="claimed" {
                    db.execute("INSERT INTO runtime_nodes(task_id,revision,node_id,role,objective,dependencies_json,scope_json,stage,status,assignment_ref)
                        VALUES (?,0,'impl','worker-backend-dev','work','[]','[]','execution','running','a')",[task])?;
                    db.execute("INSERT INTO delegation_provisioning
                        (idempotency_key,task_id,attempt_id,role_id,step,status,owner_epoch,created_at,updated_at)
                        VALUES ('a',?,'attempt','worker-backend-dev','ready','terminated',1,'fixture','fixture')",[task])?;
                    let mut wait=json!({"wait_id":"lost-delivery","task_id":task,"assignment_ref":"a",
                        "attempt_id":"attempt","revision":0,"status":"resuming","owner_epoch":1,"delivery_id":"delivery"});
                    waits::change_tx(db,&mut wait)?;
                }
                if task=="outside" {
                    db.execute("INSERT INTO runtime_requests VALUES (?,'lost','channel','outside_write','fixture','{}')",[task])?;
                }
                Ok(())
            }).unwrap();
        }
        let service = Service::bind_native(
            Config {
                runtime_dir: root.join("runtime"),
                state_dir: root.join("state"),
                allowed_root: root.clone(),
                launch: LaunchSpec::bare(),
                request_timeout: Duration::from_secs(2),
                shutdown_timeout: Duration::from_secs(1),
                event_capacity: 32,
            },
            Arc::new(UnqualifiedRoutes),
        )
        .await
        .unwrap();
        let registered = service.register(&project, "Legacy").await.unwrap();
        let id = registered["projectId"].as_str().unwrap();
        let lease = SchedulerOwner::acquire(&key).unwrap();
        let engine_proc = fixture::engine_proc(&project);
        assert_eq!(
            service
                .activate_inner(id, &engine_proc)
                .await
                .unwrap_err()
                .to_string(),
            "scheduler_owner_busy"
        );
        store
            .read(|db| {
                assert_eq!(
                    db.query_row(
                        "SELECT count(*) FROM runtime_events WHERE type='NATIVE_TASK_ADOPTED'",
                        [],
                        |r| r.get::<_, i64>(0)
                    )?,
                    0
                );
                Ok(())
            })
            .unwrap();
        drop(lease);
        // The rejected activation leaves the legacy store untouched. Release
        // its writer before the successful activation acquires the cutover fence.
        drop(store);
        assert_eq!(
            service.activate_inner(id, &engine_proc).await.unwrap()["executionHost"],
            "rust"
        );
        service.stop().await.unwrap();
        let store = Store::open(key, OpenMode::LiveReadOnly).unwrap();
        store.read(|db| {
            for (task,reason) in [("planning","native_session_outcome_unknown"),("worker","native_session_outcome_unknown"),
                ("review","native_session_outcome_unknown"),("verification","legacy_effect_outcome_unknown"),
                ("command","legacy_effect_outcome_unknown"),("claimed","native_answer_delivery_outcome_unknown"),
                ("outside","native_outside_outcome_unknown")] {
                let (state,blocker,epoch):(String,String,i64)=db.query_row(
                    "SELECT t.state,t.blocker,o.epoch FROM runtime_tasks t JOIN task_owners o USING(task_id) WHERE t.task_id=?",
                    [task],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?)))?;
                // No-stop policy: the unknown outcome is a continuation that carries it
                // for the coordinator, never a hold for the owner.
                assert_eq!(state,"RECOVERING");
                assert_eq!(blocker,"automatic_continuation_pending","{task}");
                assert_eq!(epoch,2);
                let continued:String=db.query_row(
                    "SELECT json_extract(payload_json,'$.reason') FROM runtime_events WHERE task_id=? AND type='AUTOMATIC_CONTINUATION' ORDER BY id DESC LIMIT 1",
                    [task],|r|r.get(0))?;
                assert!(continued==reason || reason=="native_session_outcome_unknown" && continued=="native_service_interrupted","{task}: {continued}");
            }
            assert_eq!(db.query_row("SELECT count(*) FROM delegation_provisioning",[],|r|r.get::<_,i64>(0))?,4);
            // The host that ran them is gone and no engine works in the project: the
            // attempts are settled, and their tasks are held as interrupted, not driven.
            assert_eq!(db.query_row("SELECT count(*) FROM delegation_provisioning WHERE status='terminated'",[],|r|r.get::<_,i64>(0))?,4);
            assert_eq!(db.query_row("SELECT count(*) FROM capacity_reservations WHERE state='released' AND release_observation='no_engine_process'",[],|r|r.get::<_,i64>(0))?,3);
            assert_eq!(db.query_row("SELECT count(*) FROM runtime_events WHERE type='NATIVE_RECOVERY_RESUMED'",[],|r|r.get::<_,i64>(0))?,0);
            assert_eq!(db.query_row("SELECT state FROM runtime_tasks WHERE task_id='paused'",[],|r|r.get::<_,String>(0))?,"PAUSED");
            assert_eq!(db.query_row("SELECT epoch FROM task_owners WHERE task_id='terminal'",[],|r|r.get::<_,i64>(0))?,1);
            Ok(())
        }).unwrap();
        // A second recovery records neither another adoption nor a new epoch.
        service
            .state
            .lock()
            .await
            .native
            .get(id)
            .unwrap()
            .recover_fixture()
            .await
            .unwrap();
        store.read(|db| {
            assert_eq!(db.query_row("SELECT count(*) FROM runtime_events WHERE type='NATIVE_TASK_ADOPTED'",[],|r|r.get::<_,i64>(0))?,8);
            assert!(db.query_row("SELECT EXISTS(SELECT 1 FROM runtime_events WHERE type='WORKER_WAIT_CHANGED' AND json_extract(payload_json,'$.status')='orphaned')",[],|r|r.get::<_,bool>(0))?);
            Ok(())
        }).unwrap();
        drop(service);
        drop(store);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn stop_fences_a_native_activation_waiting_to_open_its_owner() {
        let root =
            std::env::temp_dir().join(format!("native-activation-stop-{}", std::process::id()));
        std::fs::create_dir(&root).unwrap();
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
        let project = root.join("project");
        std::fs::create_dir(&project).unwrap();
        let service = Service::bind_native(
            Config {
                runtime_dir: root.join("runtime"),
                state_dir: root.join("state"),
                allowed_root: root.clone(),
                launch: LaunchSpec::bare(),
                request_timeout: Duration::from_secs(2),
                shutdown_timeout: Duration::from_secs(1),
                event_capacity: 32,
            },
            Arc::new(UnqualifiedRoutes),
        )
        .await
        .unwrap();
        let registered = service.register(&project, "Late activation").await.unwrap();
        let id = registered["projectId"].as_str().unwrap();
        {
            // Hold the actual owner-opening boundary, then queue both public actions.
            // Polling gives deterministic order; elapsed sleep is not the evidence.
            let gate = service.native_activation.write().await;
            let activation = service.activate(id);
            tokio::pin!(activation);
            let mut cx = Context::from_waker(Waker::noop());
            assert!(matches!(activation.as_mut().poll(&mut cx), Poll::Pending));
            let stop = service.stop();
            tokio::pin!(stop);
            assert!(
                matches!(stop.as_mut().poll(&mut cx), Poll::Pending),
                "Stop returned while a native activation could still open an owner"
            );
            drop(gate);
            tokio::time::timeout(Duration::from_secs(2), async {
                let (activation, stop) = tokio::join!(&mut activation, &mut stop);
                assert_eq!(activation.unwrap_err().to_string(), "service_stopping");
                stop.unwrap();
            })
            .await
            .unwrap();
            assert!(service.state.lock().await.native.is_empty());
            assert!(
                !project
                    .join(if workspace_protocol::channel::current().is_dev() {
                        ".cortex-dev"
                    } else {
                        ".cortex"
                    })
                    .join("cortex.sqlite3")
                    .exists(),
                "late activation opened a database after Stop"
            );
            drop(activation);
            drop(stop);
        }
        drop(service);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn orphaned_command_receipts_settle_at_startup_and_on_live_passes() {
        use cortex_core::{lifecycle::TaskMachine, OpenMode, Store};
        let root =
            std::env::temp_dir().join(format!("command-orphans-{}", crate::identity().unwrap()));
        std::fs::create_dir(&root).unwrap();
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
        let project = root.join("project");
        std::fs::create_dir(&project).unwrap();
        crate::project_guard::reserve(&project).unwrap();
        let key = crate::native_runtime::key(&project).unwrap();
        let store = Store::open(key.clone(), OpenMode::Initialize).unwrap();
        TaskMachine::new(&store)
            .create("held", "Fixture", "owner")
            .unwrap();
        let orphan = |db: &rusqlite::Transaction<'_>, key: &str| -> CoreResult<()> {
            db.execute("INSERT INTO runtime_requests VALUES ('held',?,'ended-channel','command_run','d',?)",
                (key, json!({"complete":false,"tool_call_ref":format!("native-command:{key}"),
                    "argv":["npm","run","typecheck"]}).to_string()))?;
            Ok(())
        };
        let settled = |store: &Store, key: &str| {
            store
                .read(|db| {
                    Ok(db.query_row("SELECT json_extract(result_json,'$.settled') IS 1 FROM runtime_requests WHERE request_key=?",
                        [key], |r| r.get::<_, bool>(0))?)
                })
                .unwrap()
        };
        store
            .write(|db| {
                db.execute(
                    "UPDATE runtime_tasks SET state='PAUSED' WHERE task_id='held'",
                    [],
                )?;
                orphan(db, "before-restart")
            })
            .unwrap();
        drop(store);
        let service = Service::bind_native(
            Config {
                runtime_dir: root.join("runtime"),
                state_dir: root.join("state"),
                allowed_root: root.clone(),
                launch: LaunchSpec::bare(),
                request_timeout: Duration::from_secs(2),
                shutdown_timeout: Duration::from_secs(1),
                event_capacity: 32,
            },
            Arc::new(UnqualifiedRoutes),
        )
        .await
        .unwrap();
        let registered = service.register(&project, "Orphans").await.unwrap();
        let id = registered["projectId"].as_str().unwrap();
        service
            .activate_inner(id, &fixture::engine_proc(&project))
            .await
            .unwrap();
        let store = Store::open(key, OpenMode::LiveReadOnly).unwrap();
        // Startup settles the receipt before the task's effects are judged.
        assert!(settled(&store, "before-restart"));
        let blocker: Option<String> = store
            .read(|db| {
                Ok(db.query_row(
                    "SELECT blocker FROM runtime_tasks WHERE task_id='held'",
                    [],
                    |r| r.get(0),
                )?)
            })
            .unwrap();
        assert_ne!(blocker.as_deref(), Some("native_outside_outcome_unknown"));
        let runtime = service.state.lock().await.native.get(id).unwrap().clone();
        // A receipt orphaned while the service runs (its call or channel ended).
        let flight = crate::native_commands::Flight::new("native-command:in-flight");
        runtime
            .host
            .executor
            .write(move |db| {
                orphan(db, "while-running")?;
                orphan(db, "in-flight")
            })
            .unwrap()
            .await
            .unwrap()
            .unwrap();
        assert_eq!(runtime.resettle_orphaned_commands().await.unwrap(), 1);
        assert!(settled(&store, "while-running"));
        assert!(
            !settled(&store, "in-flight"),
            "a call still in flight is left alone"
        );
        drop(flight);
        assert_eq!(runtime.resettle_orphaned_commands().await.unwrap(), 1);
        assert!(settled(&store, "in-flight"));
        store
            .read(|db| {
                cortex_core::lifecycle::automatic::require_settled_execution(db, "held")?;
                assert_eq!(db.query_row("SELECT count(*) FROM runtime_requests WHERE json_extract(result_json,'$.failure')='command_not_started'
                    AND json_extract(result_json,'$.complete') IS 0",[],|r|r.get::<_,i64>(0))?, 3);
                Ok(())
            })
            .unwrap();
        assert_eq!(runtime.resettle_orphaned_commands().await.unwrap(), 0);
        drop(runtime);
        service.stop().await.unwrap();
        drop(service);
        drop(store);
        std::fs::remove_dir_all(root).unwrap();
    }
}

#[cfg(test)]
mod restart_tests {
    use super::*;
    use cortex_core::{lifecycle::TaskMachine, OpenMode, ProjectKey, Store, StoreChannel};
    use std::os::unix::fs::PermissionsExt;
    fn empty_store() -> (std::path::PathBuf, Store) {
        let root = std::env::temp_dir().join(format!(
            "native-restart-resume-{}",
            crate::native_effects::identity().unwrap()
        ));
        std::fs::create_dir(&root).unwrap();
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
        let store = Store::open(
            ProjectKey::new(&root, StoreChannel::Dev).unwrap(),
            OpenMode::Initialize,
        )
        .unwrap();
        TaskMachine::new(&store)
            .create("t", "goal", "owner")
            .unwrap();
        (root, store)
    }
    fn store() -> (std::path::PathBuf, Store) {
        let (root, store) = empty_store();
        store
            .write(|db| {
                db.execute("UPDATE runtime_tasks SET state='EXECUTING',revision=4", [])?;
                // A worker the dead service ran, settled by this recovery: no result.
                db.execute("INSERT INTO runtime_nodes(task_id,revision,node_id,role,objective,dependencies_json,scope_json,stage,status,assignment_ref)
                    VALUES ('t',4,'impl','worker-backend-dev','work','[]','[\"src\"]','execution','running','a1')",[])?;
                db.execute("INSERT INTO delegation_provisioning(idempotency_key,task_id,attempt_id,role_id,step,status,channel_id,engine_session_ref,owner_epoch,created_at,updated_at)
                    VALUES ('a1','t','x1','worker-backend-dev','ready','terminated','c1','es','1','now','now')",[])?;
                db.execute("INSERT INTO trusted_channels(channel_id,secret_hash,task_id,principal_thread_id,role,assignment_id,attempt_id,owner_epoch,issued_at)
                    VALUES ('c1','fixture','t','thread','worker','a1','x1',1,'now')",[])?;
                // A write the gone session left without a final receipt.
                db.execute("INSERT INTO runtime_requests VALUES ('t','w1','c1','project_write','digest','{\"path\":\"src/lib.rs\"}')",[])?;
                Ok(())
            })
            .unwrap();
        (root, store)
    }
    fn count(store: &Store, kind: &str) -> i64 {
        store
            .read(|db| {
                Ok(db.query_row(
                    "SELECT count(*) FROM runtime_events WHERE task_id='t' AND type=?",
                    [kind],
                    |r| r.get(0),
                )?)
            })
            .unwrap()
    }

    #[test]
    fn late_command_receipt_releases_only_its_restart_question_once() {
        for answer_first in [true, false] {
            let (root, store) = store();
            let second = store
                .write(|db| {
                    db.execute("UPDATE delegation_provisioning SET status='ready'", [])?;
                    db.execute(
                        "UPDATE runtime_requests SET operation='outside_command',result_json=?
                    WHERE request_key='w1'",
                        [json!({"tool_call_ref":"cmd","complete":false,
                        "settled":false})
                        .to_string()],
                    )?;
                    let forms =
                        ["First choice?", "Second choice?"].map(|question| waits::QuestionForm {
                            question: question.into(),
                            description: None,
                            options: vec![json!("Detailed"), json!("Brief")],
                        });
                    let batch = waits::request_tx_bound(db, "t", "c1", "ask", &forms)?;
                    assert!(waits::answer_selected_tx(
                        db,
                        "t",
                        batch["questions"][0]["question_id"].as_str().unwrap(),
                        "Detailed",
                        "text",
                        Some("owner"),
                        Some(0),
                    )?);
                    db.execute("UPDATE delegation_provisioning SET status='terminated'", [])?;
                    assert!(recover_task_tx(
                        db,
                        "t",
                        "EXECUTING",
                        "owner".into(),
                        1,
                        false,
                        true,
                        Some("boot"),
                        false
                    )?
                    .is_none());
                    assert_eq!(domain::task_tx(db, "t")?, (TaskState::Recovering, 4));
                    assert!(unconfirmed_attempts(db)?.is_empty());
                    assert!(late_question_commands(db, None)?.is_empty());
                    Ok(batch["questions"][1]["question_id"]
                        .as_str()
                        .unwrap()
                        .to_owned())
                })
                .unwrap();
            let answer = |db: &rusqlite::Transaction<'_>| {
                waits::answer_selected_tx(db, "t", &second, "Brief", "text", Some("owner"), Some(1))
            };
            if answer_first {
                assert!(store.write(answer).unwrap());
            }
            store.write(|db| {
                assert!(resume_settled_question_tx(db, "t", false)?.is_none());
                for receipt in [
                    json!({"tool_call_ref":"other","settled":true,"exit_code":0}),
                    json!({"tool_call_ref":"cmd","settled":true,"complete":true}),
                    json!({"tool_call_ref":"cmd","settled":true,"exit_code":0,"outcome_unknown":true}),
                ] {
                    db.execute("UPDATE runtime_requests SET result_json=? WHERE request_key='w1'",
                        [receipt.to_string()])?;
                    assert!(resume_settled_question_tx(db, "t", false)?.is_none());
                }
                db.execute("UPDATE runtime_requests SET result_json=? WHERE request_key='w1'",
                    [json!({"tool_call_ref":"cmd","settled":true,"complete":true,"exit_code":1}).to_string()])?;
                assert!(late_question_commands(db, None)?.contains_key("t"));
                db.execute("UPDATE delegation_provisioning SET attempt_id='other'", [])?;
                assert!(resume_settled_question_tx(db, "t", false)?.is_none());
                db.execute("UPDATE delegation_provisioning SET attempt_id='x1'", [])?;
                db.execute("UPDATE task_owners SET epoch=2", [])?;
                assert!(resume_settled_question_tx(db, "t", false)?.is_none());
                db.execute("UPDATE task_owners SET epoch=1", [])?;
                assert!(resume_settled_question_tx(db, "t", false)?.is_some());
                assert!(resume_settled_question_tx(db, "t", false)?.is_none());
                assert_eq!(domain::task_tx(db, "t")?, (TaskState::Executing, 4));
                if !answer_first {
                    assert!(answer(db)?);
                }
                assert_eq!(db.query_row("SELECT count(*) FROM pending_questions
                    WHERE task_id='t' AND status='answered'", [], |r| r.get::<_, i64>(0))?, 2);
                Ok(())
            }).unwrap();
            assert_eq!(count(&store, "NATIVE_RECOVERY_RESUMED"), 1);
            drop(store);
            std::fs::remove_dir_all(root).unwrap();
        }
    }

    #[test]
    fn legacy_draft_recovery_requires_exact_payload_attempt_and_impossible_write() {
        let (root, store) = store();
        store.write(|db| {
            db.execute("INSERT INTO acp_host_sessions VALUES ('h','fixture','t','{}','{}','[]','now',NULL)",[])?;
            for (seq,key,call,content) in [
                (0,"invalid","x1:0","wrong marker"),
                (1,"clipped","x1:1","wrong marker"),
                (2,"other-attempt","x2:2","wrong marker"),
                (3,"possible-write","x1:3","Cortex draft ID: `d`\n\nMaybe replaced"),
            ] {
                let mut args=json!({"draft_id":"d","content":content,"request_key":key});
                lifecycle::request_tx(db,"t","c1",key,"draft_write",&args,||Ok(json!({"status":"pending","source_revision":2})))?;
                if key=="clipped" {args["content"]=json!("wrong [Content clipped]");}
                db.execute("INSERT INTO host_updates VALUES ('h',?,?,'now')",
                    (seq,json!({"toolCallId":call,"rawInput":args}).to_string()))?;
            }
            crate::native_documents::reconcile_legacy_draft_writes(db,"t")?;
            crate::native_documents::reconcile_legacy_draft_writes(db,"t")?;
            let proof:String=db.query_row("SELECT result_json FROM runtime_requests WHERE request_key='invalid'",[],|r|r.get(0))?;
            let proof:Value=serde_json::from_str(&proof)?;
            assert_eq!(proof["outcome"],"not_started");
            assert_eq!(proof["source_revision"],2);
            let remaining:i64=db.query_row("SELECT count(*) FROM runtime_requests WHERE operation='draft_write' AND json_extract(result_json,'$.status')='pending'",[],|r|r.get(0))?;
            assert_eq!(remaining,3);
            Ok(())
        }).unwrap();
        assert_eq!(count(&store, "DRAFT_WRITE_REFUSED"), 1);
        drop(store);
        std::fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn recovering_applies_only_typed_owner_close_and_is_idempotent() {
        for typed in [true, false] {
            let (root, store) = empty_store();
            store
                .write(|db| {
                    db.execute("UPDATE runtime_tasks SET state='PLANNING', revision=1 WHERE task_id='t'", [])?;
                    let mut args = json!({
                        "question": "Close this task?",
                        "options": ["Close task as is", "Continue working"],
                        "recommended": 1,
                        "request_key": if typed { "typed-close" } else { "ordinary-question" }
                    });
                    if typed {
                        args["owner_action"] = json!("close_as_is");
                    }
                    let question = cortex_core::lifecycle::skill_proposals::request(
                        db, &root, "t", "coordinator", "recovery-close", &args,
                    )?;
                    let id = question["question_id"].as_str().unwrap();
                    assert!(cortex_core::lifecycle::waits::answer_selected_tx(
                        db, "t", id, "Close task as is", "text", Some("owner"), Some(0),
                    )?);
                    db.execute(
                        "UPDATE runtime_tasks SET state='RECOVERING', blocker='restart' WHERE task_id='t'",
                        [],
                    )?;
                    let result = recover_task_tx(
                        db, "t", "RECOVERING", "owner".into(), 1, false, false,
                        Some("boot"), false,
                    )?;
                    assert!(result.is_none());
                    let state: String = db.query_row(
                        "SELECT state FROM runtime_tasks WHERE task_id='t'", [], |r| r.get(0),
                    )?;
                    let resolved: i64 = db.query_row(
                        "SELECT count(*) FROM runtime_events WHERE task_id='t' AND type='OWNER_TASK_RESOLVED'",
                        [], |r| r.get(0),
                    )?;
                    if typed {
                        assert_eq!(state, "CANCELLED");
                        assert_eq!(resolved, 1);
                        recover_task_tx(
                            db, "t", "RECOVERING", "owner".into(), 1, false, false,
                            Some("boot-again"), false,
                        )?;
                        assert_eq!(db.query_row(
                            "SELECT count(*) FROM runtime_events WHERE task_id='t' AND type='OWNER_TASK_RESOLVED'",
                            [], |r| r.get::<_, i64>(0),
                        )?, 1);
                    } else {
                        assert_eq!(state, "RECOVERING");
                        assert_eq!(resolved, 0);
                    }
                    Ok(())
                })
                .unwrap();
            drop(store);
            std::fs::remove_dir_all(root).unwrap();
        }
    }

    /// Owner store 2026-11-26 (t_1a47c7660a94): a completed node with an empty
    /// `result_json` made recovery fail with `storage_unavailable` on every start.
    #[test]
    fn a_node_with_a_malformed_result_does_not_fail_recovery() {
        let (root, store) = empty_store();
        store
            .write(|db| {
                db.execute("UPDATE runtime_tasks SET state='RECOVERING',revision=4,blocker='native_outside_outcome_unknown'", [])?;
                db.execute("INSERT INTO runtime_nodes(task_id,revision,node_id,role,objective,dependencies_json,scope_json,stage,status,assignment_ref,result_json)
                    VALUES ('t',4,'n','worker-backend-dev','work','[]','[\"src\"]','execution','completed','a1','')",[])?;
                db.execute("INSERT INTO runtime_requests VALUES ('t','w1','c1','outside_write','digest','{\"complete\":false}')",[])?;
                Ok(())
            })
            .unwrap();
        for _ in 0..2 {
            store
                .write(|db| {
                    recover_task_tx(
                        db,
                        "t",
                        "RECOVERING",
                        "owner".into(),
                        1,
                        false,
                        false,
                        Some("boot"),
                        false,
                    )
                })
                .unwrap();
        }
        assert!(count(&store, "NATIVE_RECOVERY_REQUIRED") <= 1);
        let valid: bool = store
            .read(|db| {
                Ok(db.query_row(
                    "SELECT json_valid(result_json) FROM runtime_nodes WHERE node_id='n'",
                    [],
                    |r| r.get(0),
                )?)
            })
            .unwrap();
        assert!(valid);
        drop(store);
        std::fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn legacy_runtime_stop_is_mediated_once_after_restart_and_keeps_credential_prompts() {
        let (root, store) = empty_store();
        TaskMachine::new(&store)
            .create("credential", "Install", "owner")
            .unwrap();
        store.write(|db| {
            for (task, id, key, credential) in [
                ("t", "legacy-stop", "runtime:stop:legacy-stop", false),
                ("credential", "credential-card", "sudo:credential-card", true),
            ] {
                db.execute(
                    "UPDATE runtime_tasks SET state='WAITING_USER',blocker='native_session_start_failed' WHERE task_id=?",
                    [task],
                )?;
                db.execute(
                    "INSERT INTO pending_questions(id,task_id,dedup_key,text,options_json,status,created_at)
                     VALUES (?,?,?,'Retained original question','[]','open','now')",
                    (id, task, key),
                )?;
                // Seed the persisted event as it was written by the old service.
                db.execute(
                    "INSERT INTO runtime_events(task_id,type,actor,payload_json,created_at)
                     VALUES (?,'USER_QUESTION_REQUESTED','runtime',?,'now')",
                    (task, json!({"question_id":id,"revision":0,"asked_by":"runtime","runtime_stop":!credential,
                        "blocker":"native_session_start_failed","credential_prompt":credential}).to_string()),
                )?;
            }
            Ok(())
        }).unwrap();
        drop(store);
        for boot in ["first", "second"] {
            let store = Store::open(
                ProjectKey::new(&root, StoreChannel::Dev).unwrap(),
                OpenMode::Initialize,
            )
            .unwrap();
            store
                .write(|db| {
                    for task in ["t", "credential"] {
                        let state = domain::task_tx(db, task)?.0;
                        recover_task_tx(
                            db,
                            task,
                            state.as_str(),
                            "owner".into(),
                            1,
                            false,
                            false,
                            Some(boot),
                            false,
                        )?;
                    }
                    let owed = lifecycle::automatic::owed(db, "t")?.unwrap();
                    assert_eq!(
                        owed.evidence["strategy"],
                        lifecycle::automatic::TECHNICAL_CONSULTATION
                    );
                    assert_eq!(owed.evidence["legacy_question"], "legacy-stop");
                    let old: String = db.query_row(
                        "SELECT status FROM pending_questions WHERE id='legacy-stop'",
                        [],
                        |r| r.get(0),
                    )?;
                    let credential: String = db.query_row(
                        "SELECT status FROM pending_questions WHERE id='credential-card'",
                        [],
                        |r| r.get(0),
                    )?;
                    assert_eq!((old.as_str(), credential.as_str()), ("superseded", "open"));
                    Ok(())
                })
                .unwrap();
            assert_eq!(
                count(&store, "RUNTIME_QUESTION_SUPERSEDED_FOR_MEDIATION"),
                1
            );
            assert_eq!(count(&store, "USER_QUESTION_REQUESTED"), 1);
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn technical_delivery_upgrade_preserves_owner_pauses_and_recovery_barriers() {
        for barrier in ["owner", "archive", "interrupted", "unknown_effect", "stale"] {
            let (root, store) = empty_store();
            store.write(|db| {
                let outcomes = json!([{"id":"export","statement":"Publish the export to the approved destination"}]);
                db.execute("UPDATE runtime_tasks SET state='PLANNING',revision=4,plan_json=?",
                    [json!({"outcomes":outcomes}).to_string()])?;
                lifecycle::runtime_pause::pause_tx(db, "t", lifecycle::runtime_pause::Report {
                    situation:"loop_exhausted".into(), reason:"goal_not_met".into(),
                    node:String::new(), tried:vec!["repair".into()], blocked:"Missing export destination".into(),
                    evidence:json!({"details":{"undelivered":outcomes}}),
                })?;
                match barrier {
                    "owner" => {
                        lifecycle::event_tx(db, "t", "OWNER_TASK_PAUSED",
                            json!({"initiator":"owner","previous":"PLANNING","resumeState":"PLANNING","waitIds":[],"questionIds":[]}))?;
                    }
                    "unknown_effect" => {
                        db.execute("INSERT INTO runtime_requests VALUES ('t','w1','c1','project_write','digest','{}')", [])?;
                    }
                    "stale" => {db.execute("UPDATE runtime_tasks SET revision=5", [])?;}
                    _ => {}
                }
                assert!(recover_task_tx(db, "t", "PAUSED", "owner".into(), 1, false,
                    barrier=="interrupted", Some("boot"), barrier=="archive")?.is_none());
                assert_eq!(domain::task_tx(db,"t")?.0, TaskState::Paused, "{barrier}");
                Ok(())
            }).unwrap();
            assert_eq!(count(&store, "RUNTIME_DELIVERY_INPUT_REQUESTED"), 0);
            assert_eq!(count(&store, "OWNER_TASK_RESUMED"), 0);
            drop(store);
            std::fs::remove_dir_all(root).unwrap();
        }
    }

    #[test]
    fn boot_replaces_the_old_runtime_recovery_card_with_a_coordinator_request() {
        for authored_by_coordinator in [false, true] {
            let (root, store) = empty_store();
            store
            .write(|db| {
                db.execute(
                    "UPDATE runtime_tasks SET state='WAITING_USER',revision=4,blocker='consultation_no_plan' WHERE task_id='t'",
                    [],
                )?;
                let continuation = lifecycle::event_tx(
                    db,
                    "t",
                    "AUTOMATIC_CONTINUATION",
                    json!({
                        "reason":"consultation_no_plan",
                        "strategy":"repair",
                        "owner_question":"coordinator-card",
                        "loop_key":"consultation_no_plan::coordinator"
                    }),
                )?;
                db.execute(
                    "INSERT INTO pending_questions(id,task_id,dedup_key,text,options_json,status,created_at)
                     VALUES ('coordinator-card','t','runtime:loop:coordinator-card','How should the task continue?',
                       '[{\"action\":\"retry_now\",\"label\":\"Retry now\"},{\"action\":\"other_approach\",\"label\":\"Make a different plan\"},{\"action\":\"retry_later\",\"label\":\"Retry later\"}]','open','now')",
                    [],
                )?;
                db.execute(
                    "INSERT INTO runtime_events(task_id,type,actor,payload_json,created_at)
                     VALUES ('t','USER_QUESTION_REQUESTED','runtime',?,'now')",
                    [json!({
                        "question_id":"coordinator-card",
                        "question":"How should the task continue?",
                        "description":"The coordinator did not return a plan.",
                        "options":["Retry now","Make a different plan","Retry later"],
                        "option_ids":["retry_now","other_approach","retry_later"],
                        "asked_by":if authored_by_coordinator { "coordinator" } else { "runtime" },
                        "consultation_request":if authored_by_coordinator { Some("stop:1:2") } else { None },
                        "resume_state":"RECOVERING",
                        "revision":4,
                        "blocker":"consultation_no_plan",
                        "runtime_loop":{
                            "key":"consultation_no_plan::coordinator",
                            "stop":"consultation_no_plan",
                            "coordinator_recovery":true,
                            "continuation_event":continuation
                        }
                    }).to_string()],
                )?;
                for boot in ["coordinator-card-boot", "coordinator-card-boot-again"] {
                    recover_task_tx(
                        db,
                        "t",
                        domain::task_tx(db, "t")?.0.as_str(),
                        "owner".into(),
                        1,
                        false,
                        false,
                        Some(boot),
                        false,
                    )?;
                    assert_eq!(domain::task_tx(db, "t")?.0, TaskState::Recovering);
                }
                assert_eq!(db.query_row(
                    "SELECT count(*) FROM runtime_events WHERE task_id='t' AND type='USER_QUESTION_REQUESTED'",
                    [], |r| r.get::<_, i64>(0),
                )?, 1);
                assert_eq!(db.query_row(
                    "SELECT count(*) FROM runtime_events WHERE task_id='t' AND type='RUNTIME_QUESTION_SUPERSEDED_FOR_MEDIATION'",
                    [], |r| r.get::<_, i64>(0),
                )?, 1);
                let old_status: String = db.query_row(
                    "SELECT status FROM pending_questions WHERE id='coordinator-card'",
                    [], |r| r.get(0),
                )?;
                assert_eq!(old_status, "superseded");
                let pending = lifecycle::automatic::owed(db, "t")?.unwrap();
                assert!(lifecycle::automatic::consultation_is_coordinator_recovery(&pending.evidence));
                assert_eq!(pending.evidence["legacy_question"], "coordinator-card");
                assert_eq!(pending.evidence["technical_stop"]["reason"], "consultation_no_plan");
                assert_eq!(pending.evidence["technical_stop"]["text"], "The coordinator did not return a plan.");
                Ok(())
            })
            .unwrap();
            drop(store);
            std::fs::remove_dir_all(root).unwrap();
        }
    }

    #[test]
    fn interrupted_question_authoring_recovers_the_driver_without_requesting_owner_input() {
        use cortex_core::lifecycle::question_routing::{self, Request};
        let (root, store) = empty_store();
        store
            .write(|db| {
                db.execute(
                    "UPDATE runtime_tasks SET state='EXECUTING' WHERE task_id='t'",
                    [],
                )?;
                question_routing::stage(
                    db,
                    "t",
                    Request {
                        kind: "integration",
                        facts: json!({"revision":0}),
                        ordered_actions: &[("retry", "Retry after inspecting the saved result")],
                        required_literals: vec![],
                        opening: json!({}),
                        retry: true,
                    },
                )?;
                let restored = recover_task_tx(
                    db,
                    "t",
                    "WAITING_USER",
                    "owner".into(),
                    1,
                    false,
                    true,
                    Some("next-boot"),
                    false,
                )?;
                assert!(restored.is_some());
                assert!(question_routing::pending(db, "t")?);
                assert!(question_routing::begin(db, "t", &restored.unwrap().1)?.is_some());
                Ok(())
            })
            .unwrap();
        assert_eq!(count(&store, "USER_QUESTION_REQUESTED"), 0);
        assert_eq!(count(&store, "NATIVE_RECOVERY_REQUIRED"), 0);
        drop(store);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_restart_restores_an_owner_wait_without_recording_a_resume() {
        let (root, store) = empty_store();
        store
            .write(|db| {
                db.execute(
                    "UPDATE runtime_tasks SET state='WAITING_USER' WHERE task_id='t'",
                    [],
                )?;
                for boot in ["boot-one", "boot-two"] {
                    let restored = recover_task_tx(
                        db,
                        "t",
                        "WAITING_USER",
                        "owner".into(),
                        1,
                        false,
                        false,
                        Some(boot),
                        false,
                    )?;
                    assert_eq!(
                        restored.map(|(_, _, state)| state),
                        Some(TaskState::WaitingUser)
                    );
                }
                assert_eq!(domain::task_tx(db, "t")?.0, TaskState::WaitingUser);
                Ok(())
            })
            .unwrap();
        assert_eq!(count(&store, "NATIVE_RECOVERY_RESUMED"), 0);
        drop(store);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_restart_only_holds_review_for_its_current_unconfirmed_delivery() {
        for (case, revision, stage, attempt, node_status, wait_status, blocks) in [
            (
                "old revision",
                2,
                "review",
                "a1",
                "running",
                "orphaned",
                false,
            ),
            (
                "old stage",
                4,
                "execution",
                "a1",
                "running",
                "resuming",
                false,
            ),
            (
                "old attempt",
                4,
                "review",
                "a0",
                "running",
                "orphaned",
                false,
            ),
            (
                "finished node",
                4,
                "review",
                "a1",
                "completed",
                "orphaned",
                false,
            ),
            (
                "current claim",
                4,
                "review",
                "a1",
                "running",
                "resuming",
                true,
            ),
            (
                "current loss",
                4,
                "review",
                "a1",
                "running",
                "orphaned",
                true,
            ),
        ] {
            let (root, store) = empty_store();
            store
                .write(|db| {
                    db.execute("UPDATE runtime_tasks SET state='REVIEWING',revision=4", [])?;
                    db.execute(
                        "INSERT INTO runtime_nodes(task_id,revision,node_id,role,objective,dependencies_json,scope_json,stage,status,assignment_ref)
                         VALUES ('t',?,'review','worker-code-reviewer','review','[]','[]',?,?,'r1')",
                        (revision, stage, node_status),
                    )?;
                    db.execute(
                        "INSERT INTO delegation_provisioning(idempotency_key,task_id,attempt_id,role_id,step,status,owner_epoch,created_at,updated_at)
                         VALUES ('r1','t','a1','worker-code-reviewer','ready','terminated',1,'now','now')",
                        [],
                    )?;
                    if revision != 4 || stage != "review" {
                        db.execute(
                            "INSERT INTO runtime_nodes(task_id,revision,node_id,role,objective,dependencies_json,scope_json,stage,status,assignment_ref)
                             VALUES ('t',4,'current-review','worker-code-reviewer','review','[]','[]','review','running','r2')",
                            [],
                        )?;
                        db.execute(
                            "INSERT INTO delegation_provisioning(idempotency_key,task_id,attempt_id,role_id,step,status,owner_epoch,created_at,updated_at)
                             VALUES ('r2','t','a2','worker-code-reviewer','ready','terminated',1,'now','now')",
                            [],
                        )?;
                    }
                    let mut wait = json!({
                        "task_id":"t","wait_id":"w1","assignment_ref":"r1","attempt_id":attempt,
                        "revision":revision,"status":wait_status,"delivery_id":"d1","owner_epoch":1,
                    });
                    if wait_status == "orphaned" {
                        wait["reason"] = json!("answer_continuation_unconfirmed");
                    }
                    waits::change_tx(db, &mut wait)?;
                    let resumed = recover_task_tx(
                        db, "t", "REVIEWING", "owner".into(), 1, false, true, Some("boot"), false,
                    )?;
                    if blocks {
                        assert!(resumed.is_none(), "{case}");
                        let reason: String = db.query_row(
                            "SELECT json_extract(payload_json,'$.reason') FROM runtime_events
                             WHERE task_id='t' AND type='NATIVE_RECOVERY_REQUIRED'",
                            [],
                            |r| r.get(0),
                        )?;
                        assert_eq!(reason, "native_answer_delivery_outcome_unknown", "{case}");
                    } else {
                        assert!(matches!(resumed, Some((_, _, TaskState::Reviewing))), "{case}");
                        assert_eq!(domain::task_tx(db, "t")?, (TaskState::Reviewing, 4), "{case}");
                    }
                    let waits = waits::projection_tx(db, "t")?;
                    assert_eq!(waits.len(), 1, "{case}");
                    assert_eq!(waits[0]["status"], "orphaned", "{case}");
                    assert_eq!(waits[0]["reason"], "answer_continuation_unconfirmed", "{case}");
                    assert_eq!(waits[0]["delivery_id"], "d1", "{case}");
                    Ok(())
                })
                .unwrap();
            assert_eq!(count(&store, "WORKER_CONTINUATION_STARTED"), 0, "{case}");
            drop(store);
            std::fs::remove_dir_all(root).unwrap();
        }
    }

    #[test]
    fn restart_preserves_coordinator_phase_and_an_explicit_owner_pause() {
        for phase in [TaskState::Planning, TaskState::Reconciling] {
            let (root, store) = empty_store();
            store
                .write(|db| {
                    db.execute(
                        "UPDATE runtime_tasks SET state=?,revision=2",
                        [phase.as_str()],
                    )?;
                    let owner = OwnerEpoch {
                        owner: "owner".into(),
                        epoch: 1,
                    };
                    domain::owner_pause_tx(db, "t", &owner, "pause", false, 0)?;
                    assert!(recover_task_tx(
                        db,
                        "t",
                        "PAUSED",
                        "owner".into(),
                        1,
                        false,
                        true,
                        Some("boot"),
                        false
                    )?
                    .is_none());
                    assert_eq!(domain::task_tx(db, "t")?, (TaskState::Paused, 2));
                    let version = domain::pause_version_tx(db, "t")?;
                    domain::owner_pause_tx(db, "t", &owner, "resume", true, version)?;
                    assert_eq!(domain::task_tx(db, "t")?, (phase, 2));
                    let driven = recover_task_tx(
                        db,
                        "t",
                        phase.as_str(),
                        "owner".into(),
                        1,
                        false,
                        true,
                        Some("boot"),
                        false,
                    )?;
                    assert_eq!(driven, Some(("t".into(), owner, phase)));
                    assert_eq!(domain::task_tx(db, "t")?, (phase, 2));
                    Ok(())
                })
                .unwrap();
            assert_eq!(count(&store, "PLAN_ACCEPTED"), 0);
            drop(store);
            std::fs::remove_dir_all(root).unwrap();
        }
    }

    #[test]
    fn restart_delivers_an_unconsumed_coordinator_return() {
        let (root, store) = empty_store();
        store
            .write(|db| {
                db.execute("UPDATE runtime_tasks SET state='REVIEWING',revision=2", [])?;
                assert!(domain::return_to_coordinator_tx(
                    db,
                    "t",
                    "runtime_restart"
                )?);
                let driven = recover_task_tx(
                    db,
                    "t",
                    "RECOVERING",
                    "owner".into(),
                    1,
                    false,
                    true,
                    Some("boot"),
                    false,
                )?;
                assert!(matches!(driven, Some((_, _, TaskState::Recovering))));
                assert_eq!(domain::task_tx(db, "t")?, (TaskState::Recovering, 2));
                Ok(())
            })
            .unwrap();
        assert_eq!(count(&store, "RETURNED_TO_COORDINATOR"), 1);
        assert_eq!(count(&store, "ASSIGNMENT_RETRIED"), 0);
        drop(store);
        std::fs::remove_dir_all(root).unwrap();
    }

    /// Owner stores 2026-11-21 13:54 (cortex 323970-323984, Youtube 49909): a restart
    /// turned every interrupted task into a ladder rung (`repair`) and a new plan. It
    /// resumes on the same rung now, in the same revision, with the gone session's
    /// open effects settled once for re-verification and its attempt ended as
    /// `runtime_restart`; a restart that finds the same point three times pauses the
    /// task for the runtime's own recheck instead (`boot_recovery`).
    #[test]
    fn a_restart_resumes_on_the_same_rung_and_a_crash_loop_pauses() {
        let (root, store) = store();
        let recover = |store: &Store| {
            store.write(|db| {
                recover_task_tx(
                    db,
                    "t",
                    "EXECUTING",
                    "owner".into(),
                    1,
                    false,
                    true,
                    Some("boot"),
                    false,
                )
            })
        };
        let resumed = recover(&store).unwrap();
        assert!(matches!(resumed, Some((_, _, TaskState::Executing))));
        let (state, revision, settled, class): (String, i64, String, String) = store
            .read(|db| {
                Ok(db.query_row(
                    "SELECT t.state,t.revision,(SELECT json_extract(result_json,'$.settled_by') FROM runtime_requests WHERE request_key='w1'),
                        (SELECT json_extract(payload_json,'$.failure_class') FROM task_events WHERE event_type='assignment_failed')
                     FROM runtime_tasks t WHERE task_id='t'",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                )?)
            })
            .unwrap();
        assert_eq!(
            (state.as_str(), revision, settled.as_str(), class.as_str()),
            ("EXECUTING", 4, "runtime_reverify", "runtime_restart")
        );
        assert_eq!(count(&store, "AUTOMATIC_CONTINUATION"), 0);
        assert_eq!(count(&store, "NATIVE_RECOVERY_RESUMED"), 1);
        // Two more restarts at the same point resume again; the fourth pauses.
        for _ in 0..2 {
            assert!(recover(&store).unwrap().is_some());
        }
        assert_eq!(count(&store, "LOOP_OBSERVED"), 2);
        assert!(recover(&store).unwrap().is_none());
        let (state, pause): (String, String) = store
            .read(|db| {
                Ok(db.query_row(
                    "SELECT (SELECT state FROM runtime_tasks WHERE task_id='t'),
                        json_extract(payload_json,'$.pause_kind') FROM runtime_events WHERE type='AUTOMATIC_PAUSED'",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )?)
            })
            .unwrap();
        assert_eq!(
            (state.as_str(), pause.as_str()),
            ("RECOVERING", "infrastructure")
        );
        assert_eq!(count(&store, "LOOP_BROKEN"), 1);
        assert_eq!(count(&store, "AUTOMATIC_CONTINUATION"), 0);
        drop(store);
        std::fs::remove_dir_all(root).unwrap();
    }
    /// Owner store 2026-12-11 00:56 (cortex 594906-594913): a second restart stopped
    /// two replacement workers while they started. The stopping service recorded no
    /// ending, so the next service retried them as `worker_lost`, counted them against
    /// their routes and moved both nodes to other engines. The previous instance's end
    /// is the only fact about them: they are recorded as ended by the restart. An
    /// ending that instance did record is kept.
    #[test]
    fn a_worker_the_previous_service_left_without_an_ending_ended_with_the_restart() {
        let (root, store) = store();
        store
            .write(|db| {
                // Nothing else is unknown: the ordinary resume path, not the restart one.
                db.execute("DELETE FROM runtime_requests WHERE request_key='w1'", [])?;
                db.execute("UPDATE trusted_channels SET revoked_at='now'", [])?;
                db.execute("INSERT INTO runtime_nodes(task_id,revision,node_id,role,objective,dependencies_json,scope_json,stage,status,assignment_ref)
                    VALUES ('t',4,'crashed','worker-backend-dev','work','[]','[\"docs\"]','execution','running','a2')",[])?;
                db.execute("INSERT INTO delegation_provisioning(idempotency_key,task_id,attempt_id,role_id,step,status,channel_id,owner_epoch,created_at,updated_at)
                    VALUES ('a2','t','x2','worker-backend-dev','ready','terminated','c2','1','now','now')",[])?;
                cortex_core::scheduler::retry::record_attempt_ending_tx(
                    db, "t", "a2", "x2", "process_exited", "worker_lost",
                    &json!({"cause":"process_exited","exit":"signal:11"}),
                )?;
                Ok(())
            })
            .unwrap();
        let resumed = store
            .write(|db| {
                recover_task_tx(
                    db,
                    "t",
                    "EXECUTING",
                    "owner".into(),
                    1,
                    false,
                    false,
                    Some("boot"),
                    false,
                )
            })
            .unwrap();
        assert!(matches!(resumed, Some((_, _, TaskState::Executing))));
        let classes: Vec<(String, String)> = store
            .read(|db| {
                Ok(db
                    .prepare(
                        "SELECT assignment_ref,json_extract(payload_json,'$.failure_class') FROM task_events
                         WHERE event_type='assignment_failed' ORDER BY assignment_ref",
                    )?
                    .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
                    .collect::<Result<_, _>>()?)
            })
            .unwrap();
        assert_eq!(
            classes,
            [
                ("a1".to_owned(), "runtime_restart".to_owned()),
                ("a2".to_owned(), "worker_lost".to_owned())
            ]
        );
        let lost: i64 = store
            .read(|db| {
                Ok(db.query_row(
                    "SELECT json_extract(payload_json,'$.lost_attempts') FROM runtime_events
                     WHERE type='NATIVE_RECOVERY_RESUMED'",
                    [],
                    |r| r.get(0),
                )?)
            })
            .unwrap();
        assert_eq!(lost, 1);
        // A later restart records nothing again.
        store
            .write(|db| {
                recover_task_tx(
                    db,
                    "t",
                    "EXECUTING",
                    "owner".into(),
                    1,
                    false,
                    false,
                    Some("boot"),
                    false,
                )
            })
            .unwrap();
        assert_eq!(count(&store, "ATTEMPT_ENDED"), 2);
        drop(store);
        std::fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn the_sixth_coordinator_interruption_repairs_after_restart_and_resumes_once() {
        use cortex_core::lifecycle::automatic;

        let (root, mut store) = empty_store();
        store
            .write(|db| {
                db.execute("UPDATE runtime_tasks SET state='PLANNING',revision=4", [])?;
                Ok(())
            })
            .unwrap();
        let reopen = || {
            Store::open(
                ProjectKey::new(&root, StoreChannel::Dev).unwrap(),
                OpenMode::Initialize,
            )
            .unwrap()
        };
        let reason = "native_turn_outcome_unknown";
        // Two immediate continuations, followed by five cooldowns. Fast-forward
        // only the stored deadline, keeping the actual persisted policy history.
        for (index, delay) in [0, 0, 300, 900, 1800, 3600, 3600].into_iter().enumerate() {
            store
                .write(|db| {
                    assert_eq!(domain::stop_tx(db, "t", reason)?, TaskState::Recovering);
                    let owed = automatic::owed(db, "t")?.unwrap();
                    assert_eq!(owed.evidence["loop"]["count"], index + 1);
                    if delay > 0 {
                        assert_eq!(owed.evidence["backoff_seconds"], delay);
                        assert!(automatic::resume_tx(db, "t", owed.event)?.is_none());
                        db.execute(
                            "UPDATE runtime_events SET payload_json=json_set(payload_json,'$.not_before',0) WHERE id=?",
                            [owed.event],
                        )?;
                    } else {
                        assert!(owed.waiting.is_empty());
                    }
                    assert!(automatic::resume_tx(db, "t", owed.event)?.is_some());
                    Ok(())
                })
                .unwrap();
        }
        assert_eq!(count(&store, "AUTOMATIC_PAUSED"), 5);
        assert_eq!(count(&store, "USER_QUESTION_REQUESTED"), 0);
        drop(store);
        store = reopen();
        store
            .write(|db| {
                // A newly interrupted turn's effect has no final receipt.
                db.execute(
                    "INSERT INTO runtime_requests VALUES ('t','last-write','c1','project_write','digest','{\"path\":\"src/lib.rs\"}')",
                    [],
                )?;
                lifecycle::event_tx(db, "t", "NATIVE_DRIVER_STOPPED", json!({"reason":reason}))?;
                // The sixth series needs a diagnosis, not another owner answer.
                assert_eq!(domain::stop_tx(db, "t", reason)?, TaskState::Recovering);
                assert_eq!(domain::stop_tx(db, "t", reason)?, TaskState::Recovering);
                let owed = automatic::owed(db, "t")?.unwrap();
                assert_eq!(owed.evidence["strategy"], automatic::TECHNICAL_CONSULTATION);
                let automatic::ConsultationAdmission::Run(admission) =
                    automatic::admit_consultation_tx(db, "t", owed.event)?
                else {
                    panic!("the sixth series was not eligible for consultation");
                };
                let owner = db.query_row(
                    "SELECT owner_ref,epoch FROM task_owners WHERE task_id='t'",
                    [],
                    |r| Ok(OwnerEpoch { owner: r.get(0)?, epoch: r.get(1)? }),
                )?;
                let request = format!("stop:{}:{admission}", owed.event);
                let credential = cortex_core::channels::issue_tx(
                    db,
                    "t",
                    &owner,
                    cortex_core::channels::Principal::TechnicalRecovery { request: &request, action: "retry" },
                )?;
                cortex_core::channels::bind_session_tx(db, &credential, "fixture-coordinator")?;
                let identity = cortex_core::channels::authenticate(
                    db, &credential.channel_id, credential.secret(), true,
                )?;
                cortex_core::channels::record_technical_recovery_tx(
                    db,
                    &identity,
                    &credential.channel_id,
                    &json!({"decision":"retry","reason":"Reconcile the interrupted write from files before planning the remaining outcomes in smaller nodes."}),
                )?;
                cortex_core::channels::revoke_tx(db, &credential.channel_id)?;
                db.execute(
                    "UPDATE delegation_provisioning SET status='terminated' WHERE channel_id=?",
                    [&credential.channel_id],
                )?;
                automatic::finish_consultation_tx(db, "t", owed.event, automatic::ConsultationDecision::Retry)?;
                // The unknown effect is recorded for re-verification before a retry
                // can be admitted. No permission or successful write is inferred.
                assert_eq!(domain::task_tx(db, "t")?.0, TaskState::Recovering);
                assert!(automatic::owed(db, "t")?.is_some());
                let blocked: String = db.query_row(
                    "SELECT json_extract(payload_json,'$.reason') FROM runtime_events WHERE task_id='t' AND type='AUTOMATIC_TECHNICAL_CONSULTATION_SETTLED' ORDER BY id DESC LIMIT 1",
                    [], |r| r.get(0),
                )?;
                assert_eq!(blocked, "consultation_effects_uncertain");
                Ok(())
            })
            .unwrap();
        drop(store);
        store = reopen();
        store
            .write(|db| {
                // Restart keeps the owed diagnosis and the unknown write receipt.
                recover_task_tx(
                    db,
                    "t",
                    "RECOVERING",
                    "owner".into(),
                    1,
                    false,
                    true,
                    Some("boot-after-interruption"),
                    false,
                )?;
                assert_eq!(domain::task_tx(db, "t")?, (TaskState::Recovering, 4));
                let owed = automatic::owed(db, "t")?.unwrap();
                db.execute("UPDATE runtime_events SET payload_json=json_set(payload_json,'$.not_before',0) WHERE task_id='t' AND type='AUTOMATIC_TECHNICAL_CONSULTATION_SETTLED'", [])?;
                let automatic::ConsultationAdmission::Run(admission) = automatic::admit_consultation_tx(db, "t", owed.event)? else { panic!("restarted consultation was not eligible"); };
                let owner = db.query_row("SELECT owner_ref,epoch FROM task_owners WHERE task_id='t'", [], |r| Ok(OwnerEpoch {owner:r.get(0)?,epoch:r.get(1)?}))?;
                let request = format!("stop:{}:{admission}", owed.event);
                let credential = cortex_core::channels::issue_tx(db, "t", &owner, cortex_core::channels::Principal::TechnicalRecovery {request:&request,action:"retry"})?;
                cortex_core::channels::bind_session_tx(db, &credential, "fixture-coordinator-after-restart")?;
                let identity = cortex_core::channels::authenticate(db, &credential.channel_id, credential.secret(), true)?;
                cortex_core::channels::record_technical_recovery_tx(db, &identity, &credential.channel_id, &json!({"decision":"retry","reason":"Read back the retained unknown write and accepted reports; replan only unverified remaining outcomes with smaller independent nodes."}))?;
                cortex_core::channels::revoke_tx(db, &credential.channel_id)?;
                db.execute("UPDATE delegation_provisioning SET status='terminated' WHERE channel_id=?", [&credential.channel_id])?;
                automatic::finish_consultation_tx(db, "t", owed.event, automatic::ConsultationDecision::Retry)?;
                // The fresh repair continuation retains the uncertainty explicitly.
                let event = automatic::owed(db, "t")?.unwrap().event;
                let resumed = automatic::resume_tx(db, "t", event)?.unwrap();
                assert_eq!(resumed["strategy"], "repair");
                assert_eq!(resumed["uncertainty"][0]["operation"], "project_write");
                assert!(automatic::resume_tx(db, "t", event)?.is_none());
                assert_eq!(domain::task_tx(db, "t")?, (TaskState::Planning, 4));
                let (outcome, settlement): (String, String) = db.query_row(
                    "SELECT json_extract(result_json,'$.outcome'),json_extract(result_json,'$.settled_by')
                     FROM runtime_requests WHERE request_key='last-write'",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )?;
                assert_eq!((outcome.as_str(), settlement.as_str()), ("unknown", "runtime_reverify"));

                // A diagnosis is planning input, not progress: another identical
                // interruption retains its history and needs another diagnosis.
                assert_eq!(domain::stop_tx(db, "t", reason)?, TaskState::Recovering);
                let owed = automatic::owed(db, "t")?.unwrap();
                assert_eq!(owed.evidence["loop"]["count"], 9);
                assert_eq!(owed.evidence["strategy"], automatic::TECHNICAL_CONSULTATION);
                assert!(owed.waiting.is_empty());
                Ok(())
            })
            .unwrap();
        assert_eq!(count(&store, "AUTOMATIC_PAUSED"), 5);
        assert_eq!(count(&store, "AUTOMATIC_RESUMED"), 8);
        assert_eq!(count(&store, "USER_QUESTION_REQUESTED"), 0);
        drop(store);
        std::fs::remove_dir_all(root).unwrap();
    }

    /// A restart in the middle of the final verification left its run without a
    /// finish record; it used to become a ladder continuation (a replan). The task
    /// stays VERIFYING on the same rung, and the driver settles that run as unknown
    /// and reruns verification itself.
    #[test]
    fn an_interrupted_verification_stays_verifying_without_a_continuation() {
        let (root, store) = store();
        store
            .write(|db| {
                db.execute("UPDATE runtime_tasks SET state='VERIFYING'", [])?;
                db.execute("UPDATE runtime_nodes SET status='completed',result_json='{}'", [])?;
                db.execute("DELETE FROM runtime_requests", [])?;
                db.execute(
                    "INSERT INTO runtime_requests VALUES ('t','verify-1','native-verifier','native_verification_intent','digest','{\"revision\":4}')",
                    [],
                )?;
                Ok(())
            })
            .unwrap();
        let resumed = store
            .write(|db| {
                recover_task_tx(
                    db,
                    "t",
                    "VERIFYING",
                    "owner".into(),
                    1,
                    false,
                    false,
                    Some("boot"),
                    false,
                )
            })
            .unwrap();
        assert!(matches!(resumed, Some((_, _, TaskState::Verifying))));
        let state: String = store
            .read(|db| Ok(db.query_row("SELECT state FROM runtime_tasks", [], |r| r.get(0))?))
            .unwrap();
        assert_eq!(state, "VERIFYING");
        assert_eq!(count(&store, "AUTOMATIC_CONTINUATION"), 0);
        assert_eq!(count(&store, "NATIVE_RECOVERY_REQUIRED"), 0);
        assert_eq!(count(&store, "NATIVE_RECOVERY_RESUMED"), 1);
        drop(store);
        std::fs::remove_dir_all(root).unwrap();
    }
    /// Owner stores: ~20 restarts re-flagged the same parked tasks (236
    /// `NATIVE_RECOVERY_REQUIRED`, up to 16 per task). One per restart burst now.
    #[test]
    fn recovery_required_is_recorded_once_per_burst() {
        let (root, store) = store();
        store
            .write(|db| {
                for _ in 0..3 {
                    recovery_required_once_tx(
                        db,
                        "t",
                        json!({"reason":"native_session_outcome_unknown","previous":"WAITING_USER","replayed":false}),
                    )?;
                }
                Ok(())
            })
            .unwrap();
        assert_eq!(count(&store, "NATIVE_RECOVERY_REQUIRED"), 1);
        drop(store);
        std::fs::remove_dir_all(root).unwrap();
    }
}

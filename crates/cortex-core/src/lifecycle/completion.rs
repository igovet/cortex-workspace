//! Runtime-only certification. Python oracle: orchestration/state.py:246-298,
//! 1861-1946,1993-2018,2104-2150,2244-2297. No model-provided pass flag
//! can complete a task. Observations must come from the daemon's effect ports.
mod phase;
pub use phase::{
    advance_phase_tx, pending_phase, start_phase_tx, unchanged_plan_advance,
    unchanged_submission_advance,
};
pub(super) use phase::{coordinator_channel, resume_phase_tx, verification_ready_tx};

use super::{
    domain, event_tx, plan, request_tx, waits, MAX_REVIEW_CYCLES, MAX_VERIFICATION_REPAIRS,
};
use crate::{
    error::refuse,
    ownership::{self, OwnerEpoch},
    ports::{CommandObservation, ProcessObservation},
    CoreError, CoreResult, TaskState,
};
use rusqlite::{Connection, OptionalExtension, Transaction};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};

/// Non-deserializable effect snapshot, collected outside the SQLite transaction.
/// The host must use safe artifact reads and fresh project/process observations.
#[derive(Default)]
pub struct EvidenceSnapshot {
    pub checkout_evidence: Option<Value>,
    /// Physical checkout used by an isolated reviewer. The task checkout
    /// remains the destination whose contents must match before verification.
    pub review_checkout_evidence: Option<Value>,
    pub project_digest: Option<String>,
    /// Metadata digest (type, mode, size, mtime, link target) of Git-ignored files.
    /// Absent when they could not be observed; a review waiver then cannot be granted.
    pub ignored_digest: Option<String>,
    pub head: Option<String>,
    /// A deliverable entry (a file past a safety bound, a special file) was recorded by
    /// size/mtime/mode only; restoring the mtime would defeat it, so no review waiver.
    /// Ignored files are not deliverable: only `ignored_digest` equality governs them.
    pub metadata_only: bool,
    /// A per-file or total content limit was reached during the observation.
    pub cap_reached: bool,
    /// The observation could not cover everything (e.g. a nested checkout); no waiver.
    pub incomplete: bool,
    pub artifacts: BTreeMap<String, String>,
    pub workers: BTreeMap<String, ProcessObservation>,
    /// The current state of each file a review binds instead of the whole checkout
    /// (`bound_files_tx`): its content hash and mode, link target, `absent`, or its
    /// metadata past the host's byte bound. A bound file missing here makes that
    /// binding unavailable, never satisfied.
    pub task_files: BTreeMap<String, String>,
    /// File and ancestor identities observed for literal verification inputs.
    pub verification_files: BTreeMap<String, String>,
}
pub(super) fn tag_checkout(mut payload: Value, snapshot: &EvidenceSnapshot) -> Value {
    if let Some(binding) = &snapshot.checkout_evidence {
        payload["checkout"] = binding["checkout"].clone();
        payload["cwd"] = binding["cwd"].clone();
    }
    if let Some(binding) = &snapshot.review_checkout_evidence {
        payload["review_checkout"] = binding.clone();
    }
    payload
}
fn require_checkout(
    db: &rusqlite::Connection,
    task: &str,
    snapshot: &EvidenceSnapshot,
) -> CoreResult<()> {
    crate::workspace::worktrees::assignments::require_integrated(db, task)?;
    require_bound_checkout(db, task, snapshot)
}

fn require_bound_checkout(
    db: &rusqlite::Connection,
    task: &str,
    snapshot: &EvidenceSnapshot,
) -> CoreResult<()> {
    if !crate::workspace::worktrees::receipt_matches(
        db,
        task,
        snapshot.checkout_evidence.as_ref().unwrap_or(&Value::Null),
        true,
    )? {
        return refuse("worktree_binding_invalid");
    }
    Ok(())
}
fn digest(snapshot: &EvidenceSnapshot) -> CoreResult<&str> {
    snapshot
        .project_digest
        .as_deref()
        .filter(|s| s.len() == 64 && s.bytes().all(|c| c.is_ascii_hexdigit()))
        .ok_or(CoreError::Refused("project_revision_unavailable"))
}
/// Include literal inputs observed by a completed execution assignment in its
/// own scope or a retained check work set. A broad scope, a directory listing
/// or incidental exploration alone cannot establish a file dependency. These
/// paths participate in drift detection without granting write attribution.
pub(super) fn review_dependencies(db: &Connection, task: &str) -> CoreResult<BTreeSet<String>> {
    let mut nodes = db.prepare(
        "SELECT n.assignment_ref,n.scope_json,n.result_json FROM runtime_nodes n
         JOIN runtime_tasks t USING(task_id)
         WHERE n.task_id=? AND n.revision=t.revision AND n.stage='execution'
           AND n.status='completed' AND n.assignment_ref IS NOT NULL AND n.result_json IS NOT NULL",
    )?;
    let mut read = db.prepare(
        "SELECT EXISTS(SELECT 1 FROM trusted_channels c JOIN runtime_requests r
            ON r.task_id=c.task_id AND r.actor=c.channel_id
         WHERE c.task_id=? AND c.assignment_id=? AND c.role='worker'
           AND r.request_key=? AND r.operation='native_file_read'
           AND json_extract(r.result_json,'$.observed')=1
           AND json_extract(r.result_json,'$.complete')=1
           AND length(r.digest)=64 AND r.digest=json_extract(r.result_json,'$.sha256'))",
    )?;
    let mut dependencies = BTreeSet::new();
    let mut rows = nodes.query([task])?;
    while let Some(row) = rows.next()? {
        let assignment: String = row.get(0)?;
        let scope: Vec<String> = serde_json::from_str(&row.get::<_, String>(1)?)?;
        let result: Value = serde_json::from_str(&row.get::<_, String>(2)?)?;
        // A command need not use the project_read tool. Its cited, stable
        // runtime work set is independent evidence of the inputs it binds.
        for check in result["checks"].as_array().into_iter().flatten() {
            let (reference, binding) = match check["outcome"].as_str() {
                Some("passed") if check["evidence_strength"] == "verified" => (
                    &check["tool_call_ref"],
                    if check["verified_work_set"]["kind"] == "work_set" {
                        &check["verified_work_set"]
                    } else {
                        &check["revision_binding"]
                    },
                ),
                Some("failed") if check["closed_as"] == "runtime_observed_inline_rerun" => {
                    (&check["closed_by"], &check["rerun_binding"])
                }
                _ => continue,
            };
            let Some(reference) = reference.as_str().filter(|_| binding["kind"] == "work_set")
            else {
                continue;
            };
            let Some(record) = super::worker_checks::work_set_record(db, task, reference)? else {
                continue;
            };
            if record["assignment_ref"] == assignment
                && super::worker_checks::work_set_binding(&record) == *binding
            {
                dependencies.extend(
                    record["work_set"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(Value::as_str)
                        .filter(|entry| !entry.contains(['*', '?', '[']) && *entry != ".")
                        .map(crate::scheduler::policy::canonical),
                );
            }
        }
        let candidates = scope
            .iter()
            .filter(|entry| !entry.contains(['*', '?', '[']))
            .map(|entry| crate::scheduler::policy::canonical(entry))
            .collect::<BTreeSet<_>>();
        for path in candidates {
            if path == "." || dependencies.contains(&path) {
                continue;
            }
            let key = format!("file-read:{}", crate::digest(path.as_bytes()));
            if read.query_row((task, &assignment, key), |r| r.get::<_, bool>(0))? {
                dependencies.insert(path);
            }
        }
    }
    Ok(dependencies)
}

#[test]
fn scoped_review_rebinds_only_writes_and_confirmed_inputs() -> CoreResult<()> {
    use super::{reconciliation, review};

    let mut store = Connection::open_in_memory()?;
    store.execute_batch(crate::store::schema::SQL)?;
    let db = store.transaction()?;
    db.execute_batch(
        r#"INSERT INTO tasks VALUES ('t','/project','0');
           INSERT INTO runtime_tasks(task_id,state,revision,goal,created_at,updated_at)
             VALUES ('t','REVIEWING',1,'goal','0','0');
           INSERT INTO runtime_nodes VALUES
             ('t',1,'edit','worker-developer','edit','[]','["output","./input","unread","docs/**"]',
               'execution','completed','writer','{"checks":[]}'),
             ('t',1,'_review_1','worker-code-reviewer','review','["edit"]','["**"]',
               'review','running','reviewer',NULL);
           INSERT INTO trusted_channels(channel_id,secret_hash,task_id,principal_thread_id,role,assignment_id,attempt_id,owner_epoch,issued_at)
             VALUES ('ch','hash','t','principal','worker','writer','attempt',1,'0');"#,
    )?;
    let hash = crate::digest(b"original");
    for path in ["input", "docs/incidental", "other"] {
        let key = format!("file-read:{}", crate::digest(path.as_bytes()));
        db.execute(
            "INSERT INTO runtime_requests VALUES ('t',?,'ch','native_file_read',?,?)",
            (
                key,
                &hash,
                json!({"observed":true,"complete":true,"sha256":hash}).to_string(),
            ),
        )?;
    }
    event_tx(
        &db,
        "t",
        "NATIVE_PROJECT_WRITTEN",
        json!({"path":"output","channel_id":"ch","sha256":hash}),
    )?;
    event_tx(
        &db,
        "t",
        "NATIVE_COMMAND_STARTED",
        json!({"ref":"check","channel_id":"ch"}),
    )?;
    event_tx(
        &db,
        "t",
        "NATIVE_COMMAND_FINISHED",
        json!({"receipt":{"tool_call_ref":"check","observation":{
            "changed_paths":[],"changed_paths_complete":true}}}),
    )?;
    let set = vec!["command-input".to_owned(), "docs/**".to_owned()];
    super::worker_checks::record_work_set_tx(&db, "t", "check", "writer", &set, &hash, &hash)?;
    let result = json!({"checks":[{"outcome":"passed","evidence_strength":"verified",
        "tool_call_ref":"check","verified_work_set":{"kind":"work_set","work_set":set,"digest":hash}}]});
    db.execute(
        "UPDATE runtime_nodes SET result_json=? WHERE assignment_ref='writer'",
        [result.to_string()],
    )?;
    let expected = BTreeSet::from([
        "input".to_owned(),
        "output".to_owned(),
        "command-input".to_owned(),
    ]);
    assert_eq!(
        reconciliation::review_lease_files(&db, "t")?,
        Some(expected.clone())
    );
    let packet =
        reconciliation::review_packet_tx(&db, "t", "_review_1", None, None, &BTreeMap::new())?;
    assert_eq!(packet["review_binding"]["paths"], json!(expected));
    assert_eq!(packet["changed_files"]["required"], 1);
    event_tx(
        &db,
        "t",
        "REVIEW_PACKET",
        json!({"assignment_ref":"reviewer","binding":packet["review_binding"],"packet":packet}),
    )?;
    let mut snapshot = EvidenceSnapshot {
        project_digest: Some(hash.clone()),
        task_files: expected
            .into_iter()
            .map(|p| (p, format!("file:644:{hash}")))
            .collect(),
        ..Default::default()
    };
    start_review_tx(&db, "t", "reviewer", &snapshot)?;
    snapshot.project_digest = Some(crate::digest(b"changed elsewhere"));
    let submit = |key: &str, evidence: &EvidenceSnapshot| {
        review::preflight_result_tx(&db, "t", "reviewer", key, evidence)
    };
    assert!(submit("unrelated", &snapshot)?.is_none());
    for path in ["input", "output", "command-input"] {
        snapshot.task_files.insert(path.to_owned(), "absent".into());
        assert_eq!(
            submit(path, &snapshot)?.unwrap()["error"],
            "review_project_revision_changed"
        );
    }
    Ok(())
}

/// The task files one review binds, from the binding the host recorded with its
/// packet (`reconciliation::review_packet_tx`), or `None` when it binds the whole
/// checkout: attribution was incomplete, the set was too large, or the packet
/// predates task-file bindings.
pub fn review_bound_files(
    db: &rusqlite::Connection,
    task: &str,
    assignment: &str,
) -> CoreResult<Option<Vec<String>>> {
    let Some(binding) = packet_binding(db, task, assignment)? else {
        return Ok(None);
    };
    if binding["kind"] != "task_files" {
        return Ok(None);
    }
    Ok(Some(
        serde_json::from_value(binding["paths"].clone())
            .map_err(|_| CoreError::Refused("review_revision_unavailable"))?,
    ))
}
fn packet_binding(
    db: &rusqlite::Connection,
    task: &str,
    assignment: &str,
) -> CoreResult<Option<Value>> {
    let raw: Option<String> = db
        .query_row(
            "SELECT json_extract(payload_json,'$.binding') FROM runtime_events WHERE task_id=? AND type='REVIEW_PACKET'
             AND json_extract(payload_json,'$.assignment_ref')=? ORDER BY id DESC LIMIT 1",
            (task, assignment),
            |r| r.get(0),
        )
        .optional()?
        .flatten();
    Ok(raw.map(|raw| serde_json::from_str(&raw)).transpose()?)
}
/// What one review's revision digest covers: `task_files` (the task's own
/// attributed files), `declared_scopes` (the attributed files and every file under
/// the task's declared execution scopes, used when attribution is incomplete) or
/// `checkout` (the whole checkout).
pub fn review_binding_scope(
    db: &rusqlite::Connection,
    task: &str,
    assignment: &str,
) -> CoreResult<&'static str> {
    Ok(match packet_binding(db, task, assignment)? {
        Some(binding) if binding["kind"] == "task_files" => {
            if binding["scope"] == super::reconciliation::DECLARED_SCOPES {
                super::reconciliation::DECLARED_SCOPES
            } else {
                "task_files"
            }
        }
        _ => "checkout",
    })
}
/// The digest of the bound task files' current states. Domain-separated from the
/// checkout digest, so the two never compare equal.
pub fn task_files_digest(paths: &[String], snapshot: &EvidenceSnapshot) -> CoreResult<String> {
    let mut input = b"cortex-review-task-files-v1\n".to_vec();
    for path in paths {
        let state = snapshot
            .task_files
            .get(path)
            .filter(|state| state.as_str() != "unobservable")
            .ok_or(CoreError::Refused("review_revision_unavailable"))?;
        input.extend_from_slice(path.as_bytes());
        input.push(0);
        input.extend_from_slice(state.as_bytes());
        input.push(b'\n');
    }
    Ok(crate::digest(&input))
}
/// What one review binds now: its task files' digest, or the whole checkout's.
pub(super) fn review_digest_tx(
    db: &rusqlite::Connection,
    task: &str,
    assignment: &str,
    snapshot: &EvidenceSnapshot,
) -> CoreResult<(String, &'static str)> {
    if super::outcome_review::scoped_assignment(db, task, assignment)? {
        let evidence = snapshot.checkout_evidence.as_ref().unwrap_or(&Value::Null);
        if !crate::workspace::worktrees::receipt_matches(db, task, evidence, true)? {
            return refuse("worktree_binding_invalid");
        }
        let paths = review_bound_files(db, task, assignment)?
            .filter(|paths| !paths.is_empty())
            .ok_or(CoreError::Refused("review_revision_unavailable"))?;
        return Ok((
            super::outcome_review::digest(&paths, snapshot)?,
            "task_files",
        ));
    }
    require_checkout(db, task, snapshot)?;
    match review_bound_files(db, task, assignment)? {
        Some(paths) => Ok((task_files_digest(&paths, snapshot)?, "task_files")),
        None => Ok((
            snapshot
                .project_digest
                .clone()
                .filter(|s| s.len() == 64)
                .ok_or(CoreError::Refused("project_revision_unavailable"))?,
            "checkout",
        )),
    }
}
pub(super) struct CompletionReview {
    node: String,
    status: String,
    pub(super) result: Option<String>,
    assignment: Option<String>,
}

/// The current review of the task's work. A later review of the sprint graph
/// settles graph changes without replacing this binding.
pub(super) fn completion_review(
    db: &Connection,
    task: &str,
) -> CoreResult<Option<CompletionReview>> {
    Ok(db
        .query_row(
            "SELECT n.node_id,n.status,n.result_json,n.assignment_ref
         FROM runtime_nodes n JOIN runtime_tasks t USING(task_id)
         WHERE n.task_id=? AND n.revision=t.revision AND n.stage='review'
           AND substr(n.node_id,1,length(?2))!=?2 ORDER BY n.rowid DESC LIMIT 1",
            (task, super::sprint_impact::REVIEW_PREFIX),
            |row| {
                Ok(CompletionReview {
                    node: row.get(0)?,
                    status: row.get(1)?,
                    result: row.get(2)?,
                    assignment: row.get(3)?,
                })
            },
        )
        .optional()?)
}

/// Paths bound by the current completion review. The host observes exactly
/// these paths when it compares the reviewed bytes with the checkout.
pub fn bound_files_tx(db: &Connection, task: &str) -> CoreResult<BTreeSet<String>> {
    let Some(assignment) = completion_review(db, task)?.and_then(|r| r.assignment) else {
        return Ok(BTreeSet::new());
    };
    Ok(review_bound_files(db, task, &assignment)?
        .into_iter()
        .flatten()
        .collect())
}

/// Sharing a checkout during verification requires an independent file-bound
/// review. A waiver or an owner's close decision keeps whole-checkout admission.
pub fn scoped_verification_review_paths(
    db: &Connection,
    task: &str,
) -> CoreResult<Option<Vec<String>>> {
    if owner_close_binding_tx(db, task)?.is_some() {
        return Ok(None);
    }
    let Some(review) = completion_review(db, task)? else {
        return Ok(None);
    };
    let Some(assignment) = review.assignment.filter(|_| review.status == "completed") else {
        return Ok(None);
    };
    if review_binding_scope(db, task, &assignment)? != "task_files" {
        return Ok(None);
    }
    Ok(review_bound_files(db, task, &assignment)?.filter(|paths| !paths.is_empty()))
}

/// Only direct comparisons of two regular files have a known narrow input
/// scope. Shells, project programs and checks with other arguments stay opaque.
fn comparison_inputs(argv: &[String]) -> Option<[&str; 2]> {
    let [program, separator, left, right] = argv else {
        return None;
    };
    if !matches!(program.as_str(), "/usr/bin/cmp" | "/usr/bin/diff") || separator != "--" {
        return None;
    }
    let literal = |path: &str| {
        path != "-"
            && path.split('/').all(|part| {
                !matches!(part, "" | "." | ".." | ".git") && !part.contains(['\\', '\n', '\r'])
            })
    };
    (literal(left) && literal(right)).then_some([left, right])
}

pub fn verification_input_paths(db: &Connection, task: &str) -> CoreResult<BTreeSet<String>> {
    let Some(plan) = plan::plan_in_force(db, task)? else {
        return Ok(BTreeSet::new());
    };
    Ok(plan::verification(&plan["verification"])
        .unwrap_or_default()
        .iter()
        .flat_map(|argv| {
            comparison_inputs(argv)
                .into_iter()
                .flatten()
                .chain(crate::scheduler::policy::scoped_verification_file(argv))
        })
        .map(str::to_owned)
        .collect())
}

fn isolated_file_states(
    argv: &[String],
    snapshot: &EvidenceSnapshot,
) -> Option<BTreeMap<String, String>> {
    if snapshot.incomplete || snapshot.metadata_only || snapshot.cap_reached {
        return None;
    }
    let path = crate::scheduler::policy::scoped_verification_file(argv)?;
    let state = snapshot.task_files.get(path)?;
    if !snapshot.verification_files.contains_key(path) || !state.starts_with("file:") {
        return None;
    }
    Some(BTreeMap::from([(path.to_owned(), state.to_owned())]))
}

/// Match a cleaned isolated command copy to a witnessed file in the checkout.
pub fn isolated_file_matches(argv: &[String], snapshot: &EvidenceSnapshot, source: &Value) -> bool {
    source["kind"] == "isolated_file_copy"
        && source["cleanup_confirmed"] == true
        && isolated_file_states(argv, snapshot)
            .is_some_and(|states| source["inputs"] == json!(states))
}

fn retained_check_states(
    check: &Value,
    snapshot: &EvidenceSnapshot,
) -> Option<BTreeMap<String, String>> {
    let argv = serde_json::from_value::<Vec<String>>(check["argv"].clone()).ok()?;
    let source = &check["source_evidence"];
    if source["kind"] == "isolated_file_copy" {
        isolated_file_states(&argv, snapshot).filter(|_| {
            source["cleanup_confirmed"] == true && source["inputs"] == check["comparison_inputs"]
        })
    } else {
        comparison_states(&argv, snapshot)
    }
}

fn comparison_states(
    argv: &[String],
    snapshot: &EvidenceSnapshot,
) -> Option<BTreeMap<String, String>> {
    if snapshot.incomplete || snapshot.metadata_only || snapshot.cap_reached {
        return None;
    }
    comparison_inputs(argv)?
        .into_iter()
        .map(|path| {
            snapshot
                .task_files
                .get(path)
                .filter(|state| {
                    snapshot.verification_files.contains_key(path) && state.starts_with("file:")
                })
                .map(|state| (path.to_owned(), state.to_owned()))
        })
        .collect()
}

/// The byte identities retained with an independent verification result. A
/// missing entry is uncertainty, since the older checkout digest has no inverse.
fn verified_task_files(
    db: &Connection,
    task: &str,
    snapshot: &EvidenceSnapshot,
) -> CoreResult<Value> {
    let paths = bound_files_tx(db, task)?;
    let states = paths
        .iter()
        .map(|path| {
            snapshot
                .task_files
                .get(path)
                .filter(|state| !state.starts_with("meta:") && *state != "unobservable")
                .map(|state| (path, state))
        })
        .collect::<Option<BTreeMap<_, _>>>();
    Ok(json!(states.filter(|paths| !paths.is_empty())))
}
/// The current digest the task's review binding is compared with: that of the
/// latest review of the revision (its task files or the whole checkout), or the
/// whole checkout for a review waiver.
fn bound_digest_tx(
    db: &rusqlite::Connection,
    task: &str,
    snapshot: &EvidenceSnapshot,
) -> CoreResult<String> {
    Ok(observed_binding_tx(db, task, snapshot)?.0)
}

fn observed_binding_tx(
    db: &Connection,
    task: &str,
    snapshot: &EvidenceSnapshot,
) -> CoreResult<(String, &'static str)> {
    require_checkout(db, task, snapshot)?;
    if let Some((_, close)) = owner_close_binding_tx(db, task)? {
        if snapshot.metadata_only || snapshot.incomplete || snapshot.cap_reached {
            return refuse("project_revision_unavailable");
        }
        if close["checkout_digest"].is_string() {
            return Ok((digest(snapshot)?.to_owned(), "checkout"));
        }
    }
    match completion_review(db, task)?.and_then(|r| r.assignment) {
        Some(assignment) => review_digest_tx(db, task, &assignment, snapshot),
        None => Ok((digest(snapshot)?.to_owned(), "checkout")),
    }
}

/// A comparison of exact states can locate paths; an aggregate checkout digest
/// alone cannot. Keep the references bounded and do not retain file states here.
fn drift_paths(prior: &Value, current: Option<&BTreeMap<String, String>>) -> Value {
    let (Some(prior), Some(current)) = (prior.as_object(), current) else {
        return Value::Null;
    };
    let mut paths = Vec::new();
    let mut count = 0;
    for (path, expected) in prior {
        if current.get(path).map(String::as_str) == expected.as_str() {
            continue;
        }
        count += 1;
        if paths.len() < 8 && path.len() <= 160 && !path.chars().any(char::is_control) {
            paths.push(path);
        }
    }
    json!({"changed_paths":paths,"changed_path_count":count})
}

/// The refusal transaction is rolled back; the trusted driver records its
/// comparison in the subsequent stop transaction, before classifying it.
pub fn record_driver_stop_tx(
    db: &Transaction<'_>,
    task: &str,
    error: &CoreError,
) -> CoreResult<()> {
    let mut payload = json!({"reason":error.code()});
    if let CoreError::CompletionRevisionDrift(drift) = error {
        payload["revision"] = json!(domain::task_tx(db, task)?.1);
        payload["completion_drift"] = drift.clone();
    }
    if let CoreError::CompletionGap { detail, .. } = error {
        payload["revision"] = json!(domain::task_tx(db, task)?.1);
        payload["completion_gap"] = detail.clone();
    }
    event_tx(db, task, "NATIVE_DRIVER_STOPPED", payload)?;
    Ok(())
}

pub(crate) fn latest_completion_gap(db: &Connection, task: &str) -> CoreResult<Option<Value>> {
    let raw: Option<String> = db.query_row(
        "SELECT json_object('event',e.id,'code',json_extract(e.payload_json,'$.reason'),
                            'detail',json_extract(e.payload_json,'$.completion_gap'))
         FROM runtime_events e JOIN runtime_tasks t USING(task_id)
         WHERE e.task_id=?1 AND e.actor='runtime'
           AND e.type IN ('NATIVE_DRIVER_STOPPED','ANSWER_NOT_CERTIFIED')
           AND json_extract(e.payload_json,'$.revision')=t.revision
           AND json_type(e.payload_json,'$.completion_gap')='object'
           AND e.id>coalesce((SELECT max(id) FROM runtime_events WHERE task_id=?1
             AND (type IN ('TASK_REOPENED','PLAN_ACCEPTED','PLAN_AMENDED','WORKER_COMPLETED',
               'REVIEW_NOT_REQUIRED','VERIFICATION_PASSED','VERIFICATION_REVISED','VERIFICATION_FAILED',
               'VERIFICATION_REVISION_CHANGED','OUTCOME_ACTION_OBSERVED')
               OR type='TASK_STATE_CHANGED' AND json_extract(payload_json,'$.state')='COMPLETED')),0)
         ORDER BY e.id DESC LIMIT 1",
        [task],
        |row| row.get(0),
    ).optional()?;
    Ok(raw.map(|raw| serde_json::from_str(&raw)).transpose()?)
}

pub(crate) fn latest_completion_drift(db: &Connection, task: &str) -> CoreResult<Option<Value>> {
    let raw: Option<String> = db
        .query_row(
            "SELECT json_extract(e.payload_json,'$.completion_drift')
         FROM runtime_events e JOIN runtime_tasks t USING(task_id)
         WHERE e.task_id=?1 AND e.actor='runtime'
           AND e.type IN ('NATIVE_DRIVER_STOPPED','ANSWER_NOT_CERTIFIED')
           AND json_extract(e.payload_json,'$.revision')=t.revision
           AND json_type(e.payload_json,'$.completion_drift')='object'
           AND e.id>coalesce((SELECT max(id) FROM runtime_events WHERE task_id=?1
             AND type IN ('TASK_REOPENED','PLAN_ACCEPTED','PLAN_AMENDED','VERIFICATION_PASSED',
               'VERIFICATION_REVISED','VERIFICATION_FAILED','VERIFICATION_REVISION_CHANGED')),0)
         ORDER BY e.id DESC LIMIT 1",
            [task],
            |row| row.get(0),
        )
        .optional()?;
    Ok(raw.map(|raw| serde_json::from_str(&raw)).transpose()?)
}

fn immutable_source_matches(snapshot: &EvidenceSnapshot, retained: &Value) -> bool {
    !snapshot.incomplete
        && !snapshot.metadata_only
        && !snapshot.cap_reached
        && snapshot.project_digest.as_deref().is_some_and(|digest| {
            retained["kind"] == "immutable_snapshot" && retained["source_digest"] == digest
        })
}

/// A live writer may complete after a sealed run. Record which inputs changed
/// and request a new verification decision for coordinator-managed plans.
/// Preflight keeps or renews review based on the files the verdict actually bound.
pub fn refresh_sealed_verification_tx(
    db: &Transaction<'_>,
    task: &str,
    snapshot: &EvidenceSnapshot,
) -> CoreResult<bool> {
    let (state, revision) = domain::task_tx(db, task)?;
    if state != TaskState::Reconciling
        || snapshot.incomplete
        || snapshot.metadata_only
        || snapshot.cap_reached
    {
        return Ok(false);
    }
    let Some((event, mut verification)) = latest(db, task, "VERIFICATION_PASSED")? else {
        return Ok(false);
    };
    if verification["revision"] != revision {
        return Ok(false);
    }
    let origins = verification.get("retained_comparisons").cloned();
    expand_comparisons(db, task, event, &mut verification)?;
    // A comparison can depend on a reference outside the reviewed files.
    // Keep the approval when those files still match. Only independently
    // witnessed comparisons can survive this change of verification input.
    if verification["reviewed_task_files"].is_object()
        && verification["checks"].as_array().is_some_and(|checks| {
            checks.iter().any(|check| {
                check["comparison_inputs"].is_object() && !reused_comparison(check, snapshot, &[])
            })
        })
        && current_reviewed_pass(db, task)?.is_some_and(|(id, _)| id == event)
    {
        let peer = super::peer_verification::outstanding(db, task)?;
        let mut reused = Vec::new();
        let mut links = Vec::new();
        let mut invalidated = Vec::new();
        let same_review = verification["revision_digest"] == bound_digest_tx(db, task, snapshot)?;
        for (index, check) in verification["checks"]
            .as_array()
            .unwrap()
            .iter()
            .enumerate()
        {
            if same_review && reused_comparison(check, snapshot, &peer) {
                reused.push(index);
                let source = origins
                    .as_ref()
                    .and_then(Value::as_array)
                    .and_then(|links| links.iter().find(|link| link["index"] == index))
                    .and_then(|link| link["source_event"].as_i64())
                    .unwrap_or(event);
                links.push(
                    json!({"index":index,"receipt_ref":check["receipt_ref"],"source_event":source}),
                );
            } else {
                invalidated.push(check["receipt_ref"].clone());
            }
        }
        event_tx(
            db,
            task,
            "VERIFICATION_REVISION_CHANGED",
            json!({
                "revision":revision,"reason":"comparison_input_changed",
                "previous_verification_event":event,"review_event":verification["review_event"],
                "invalidated_receipts":invalidated,"reused_check_indices":reused,"retained_comparisons":links,
            }),
        )?;
        verification_ready_tx(db, task, revision)?;
        return Ok(true);
    }
    let source = &verification["source_evidence"];
    if source["kind"] != "immutable_snapshot" || immutable_source_matches(snapshot, source) {
        return Ok(false);
    }
    require_checkout(db, task, snapshot)?;
    let observed = digest(snapshot)?;
    event_tx(
        db,
        task,
        "VERIFICATION_REVISION_CHANGED",
        json!({
            "verification_event":event,"revision":revision,"reason":"sealed_snapshot_input_changed",
            "expected_digest":source["source_digest"],"observed_digest":observed,
        }),
    )?;
    verification_ready_tx(db, task, revision)?;
    Ok(true)
}

fn require_observed_binding_tx(
    db: &Connection,
    task: &str,
    snapshot: &EvidenceSnapshot,
    expected: &str,
    basis: i64,
    verification_event: i64,
    verification: &Value,
) -> CoreResult<()> {
    let (observed, scope) = observed_binding_tx(db, task, snapshot)?;
    if observed == expected {
        return Ok(());
    }
    let inputs = if scope == "task_files" {
        drift_paths(
            &verification["reviewed_task_files"],
            Some(&snapshot.task_files),
        )
    } else {
        Value::Null
    };
    Err(CoreError::CompletionRevisionDrift(json!({
        "comparison":"binding_vs_completion_snapshot","scope":scope,
        "expected_digest":expected,"observed_digest":observed,
        "binding_event":basis,"verification_event":verification_event,"inputs":inputs
    })))
}
/// The task's current review-binding digest for the host (verification drift
/// checks); see `bound_digest_tx`.
pub fn current_binding_digest(
    db: &rusqlite::Connection,
    task: &str,
    snapshot: &EvidenceSnapshot,
) -> CoreResult<String> {
    bound_digest_tx(db, task, snapshot)
}
fn base(s: &str) -> &str {
    s.rsplit('/').next().unwrap_or(s)
}
fn assignment(s: &str) -> bool {
    s.split_once('=').is_some_and(|(k, _)| name(k))
}
fn name(k: &str) -> bool {
    !k.is_empty()
        && k.bytes()
            .enumerate()
            .all(|(i, b)| b == b'_' || b.is_ascii_alphabetic() || i > 0 && b.is_ascii_digit())
}
/// The command left after leading `NAME=value` assignments and the launchers
/// `env`, `timeout`, `nice`, `nohup`, `command`, `exec` and `time`.
fn command_words(argv: &[String]) -> &[String] {
    let mut w = argv;
    loop {
        let Some(head) = w.first() else { return w };
        if assignment(head) {
            w = &w[1..];
            continue;
        }
        match base(head) {
            "env" => {
                w = &w[1..];
                while let Some(s) = w.first() {
                    if s.starts_with('-') || assignment(s) {
                        let n = if ["-u", "--unset", "-C", "--chdir"].contains(&s.as_str()) {
                            2
                        } else {
                            1
                        };
                        w = w.get(n..).unwrap_or(&[]);
                    } else {
                        break;
                    }
                }
            }
            "timeout" | "nice" => {
                let timeout = base(head) == "timeout";
                w = &w[1..];
                while let Some(s) = w.first().filter(|s| s.starts_with('-')) {
                    let n = if ["-s", "--signal", "-k", "--kill-after", "-n", "--adjustment"]
                        .contains(&s.as_str())
                    {
                        2
                    } else {
                        1
                    };
                    w = w.get(n..).unwrap_or(&[]);
                }
                if timeout {
                    w = w.get(1..).unwrap_or(&[]);
                }
            }
            "nohup" | "command" | "exec" | "time" => {
                w = &w[1..];
                while w.first().is_some_and(|s| s.starts_with('-')) {
                    w = &w[1..];
                }
            }
            _ => break,
        }
    }
    w
}
/// The program a launcher-prefixed command finally runs (`timeout 900 cargo ...`
/// runs `cargo`) when that is not `argv[0]` itself, so the verifier's availability
/// probe can resolve it on the same search path as the launcher (a bare `cargo`
/// behind `timeout` had exited 127 in verification). `None` without a launcher, or
/// when the prefix sets `PATH` itself.
pub fn launched_program(argv: &[String]) -> Option<&str> {
    let words = command_words(argv);
    let program = words.first()?;
    let prefix = &argv[..argv.len() - words.len()];
    (!prefix.is_empty() && !prefix.iter().any(|w| w.starts_with("PATH=")))
        .then_some(program.as_str())
}
/// One word of an inline shell script, within the small literal grammar
/// `shell_script` accepts: `raw` as written, `text` with its quotes removed
/// (expansions stay literal text).
struct Word {
    raw: String,
    text: String,
}
/// Split an inline script into simple commands joined by `;`, newline or `&&`, or `None`
/// for anything outside a deliberately small grammar: words of unquoted letters,
/// digits and `_./:,+@%=-~*?^`, single-quoted text, double-quoted text, and
/// plain `$NAME`/`${NAME}` expansions. Every other operator (pipes, `||`, a single
/// `&`, redirections, grouping, subshells, here-documents, comments, newlines),
/// command or process substitution, backslash, backtick, `$'...'` and any other
/// `$` form is refused, so the exit status of the script is the status of its
/// last command or of a failing `&&` prefix.
fn shell_script(script: &str) -> Option<Vec<Vec<Word>>> {
    let chars: Vec<char> = script.chars().collect();
    let mut commands = vec![Vec::new()];
    let mut i = 0;
    let expansion = |i: usize| -> Option<usize> {
        // `chars[i]` is `$`: accept `$NAME` or `${NAME}`, returning the next index.
        let rest = &chars[i + 1..];
        if rest.first() == Some(&'{') {
            let end = rest.iter().position(|c| *c == '}')?;
            let n: String = rest[1..end].iter().collect();
            return name(&n).then_some(i + 1 + end + 1);
        }
        let len = rest
            .iter()
            .take_while(|c| c.is_ascii_alphanumeric() || **c == '_')
            .count();
        let n: String = rest[..len].iter().collect();
        name(&n).then_some(i + 1 + len)
    };
    while i < chars.len() {
        let c = chars[i];
        if c == ' ' || c == '\t' {
            i += 1;
            continue;
        }
        if c == ';' || c == '\n' || (c == '&' && chars.get(i + 1) == Some(&'&')) {
            if commands.last().is_none_or(Vec::is_empty) {
                return None;
            }
            commands.push(Vec::new());
            i += if c == '&' { 2 } else { 1 };
            continue;
        }
        let (mut raw, mut text) = (String::new(), String::new());
        while i < chars.len() {
            let c = chars[i];
            match c {
                ' ' | '\t' | ';' | '\n' => break,
                '&' if chars.get(i + 1) == Some(&'&') => break,
                '\'' => {
                    let end = chars[i + 1..].iter().position(|c| *c == '\'')?;
                    let body: String = chars[i + 1..i + 1 + end].iter().collect();
                    raw.push('\'');
                    raw.push_str(&body);
                    raw.push('\'');
                    text.push_str(&body);
                    i += end + 2;
                }
                '"' => {
                    let mut j = i + 1;
                    let mut body = String::new();
                    loop {
                        match chars.get(j)? {
                            '"' => break,
                            '`' | '\\' => return None,
                            '$' => {
                                let next = expansion(j)?;
                                body.extend(&chars[j..next]);
                                j = next;
                            }
                            c => {
                                body.push(*c);
                                j += 1;
                            }
                        }
                    }
                    raw.push('"');
                    raw.push_str(&body);
                    raw.push('"');
                    text.push_str(&body);
                    i = j + 1;
                }
                '$' => {
                    let next = expansion(i)?;
                    let part: String = chars[i..next].iter().collect();
                    raw.push_str(&part);
                    text.push_str(&part);
                    i = next;
                }
                c if c.is_ascii_alphanumeric() || "_./:,+@%=-~*?^".contains(c) => {
                    raw.push(c);
                    text.push(c);
                    i += 1;
                }
                _ => return None,
            }
        }
        commands.last_mut()?.push(Word { raw, text });
    }
    if commands.last().is_none_or(Vec::is_empty) {
        return None;
    }
    Some(commands)
}
/// An inline `sh`/`bash`/`dash` `-c` script that sets up the environment and then
/// runs one check is judged by that check: any number of `umask NNN`,
/// `export NAME=value...`, `cd DIR` and `set -e/-u/-x/-o pipefail` commands joined
/// by `;`, newline or `&&`, followed by exactly one simple command, classified like
/// direct argv. Its program word may start with `$HOME/` (when the script does not
/// assign HOME) but carry no other expansion. Anything else is trivial: its exit
/// status is not proven to come from a nontrivial command.
fn trivial_script(script: &str) -> bool {
    let Some(commands) = shell_script(script) else {
        return true;
    };
    let (last, setup) = commands.split_last().expect("at least one command");
    let mut assigns_home = false;
    for command in setup {
        let words: Vec<&str> = command.iter().map(|w| w.raw.as_str()).collect();
        let valid = match words.as_slice() {
            ["umask", mode] => {
                (3..=4).contains(&mode.len()) && mode.bytes().all(|b| (b'0'..=b'7').contains(&b))
            }
            ["cd", _] => true,
            ["export", assignments @ ..] if !assignments.is_empty() => {
                assignments.iter().all(|a| {
                    assigns_home |= a.starts_with("HOME=");
                    a.split_once('=').is_some_and(|(k, _)| name(k))
                })
            }
            ["set", options @ ..] if !options.is_empty() => {
                let mut options = options.iter();
                let mut ok = true;
                while let Some(o) = options.next() {
                    ok &= if *o == "-o" {
                        options.next() == Some(&"pipefail")
                    } else {
                        o.len() > 1
                            && o.starts_with('-')
                            && o[1..].bytes().all(|b| b"eux".contains(&b))
                    };
                }
                ok
            }
            _ => false,
        };
        if !valid {
            return true;
        }
    }
    let argv: Vec<String> = last.iter().map(|w| w.text.clone()).collect();
    assigns_home |= last.iter().any(|w| w.raw.starts_with("HOME="));
    let Some(head) = command_words(&argv).first() else {
        return true;
    };
    // The program must be literal: an expansion could name any program.
    let literal = head
        .strip_prefix("$HOME/")
        .or_else(|| head.strip_prefix("${HOME}/"))
        .filter(|_| !assigns_home)
        .unwrap_or(head);
    // Shell keywords and builtins that run other code, background it, invert its
    // status or only change shell state never prove a check's status.
    const SHELL_WORDS: [&str; 26] = [
        "if", "then", "else", "elif", "fi", "case", "esac", "for", "select", "while", "until",
        "do", "done", "function", "coproc", "eval", "source", ".", "builtin", "trap", "alias",
        "umask", "wait", "let", "read", "unset",
    ];
    if literal.contains(['$', '*', '?', '~']) || SHELL_WORDS.contains(&literal) {
        return true;
    }
    trivial_command(&argv)
}
/// Why an inline `sh`/`bash` script that ends in one check was still judged trivial
/// because of its program word: a tilde or an expansion in the program is not
/// literal, so the runtime cannot tell which program produced the exit status.
/// `None` when the script is not of that form or the program word is acceptable.
/// Diagnostic only; it never changes `trivial_command`.
pub fn unsupported_program_word(argv: &[String]) -> Option<String> {
    let script = inline_shell_script(command_words(argv))?;
    let commands = shell_script(script)?;
    let (last, setup) = commands.split_last()?;
    // The setup must be accepted for the program word to be the only reason.
    let setup_ok = setup.iter().all(|command| {
        matches!(
            command.first().map(|w| w.raw.as_str()),
            Some("umask" | "cd" | "export" | "set")
        )
    });
    if !setup_ok {
        return None;
    }
    let words: Vec<String> = last.iter().map(|w| w.text.clone()).collect();
    let head = command_words(&words).first()?;
    let literal = head
        .strip_prefix("$HOME/")
        .or_else(|| head.strip_prefix("${HOME}/"))
        .unwrap_or(head);
    let shown: String = head.chars().take(80).collect();
    if literal.starts_with('~') || literal.contains("/~") {
        Some(format!(
            "the program word `{shown}` starts with a tilde, which this check form does not accept as literal; use the absolute path in the same form (`umask NNN && timeout ... /home/<user>/... args`) and keep the original receipt"
        ))
    } else if literal.contains(['$', '*', '?', '~']) {
        Some(format!(
            "the program word `{shown}` contains an expansion (`$`, `*`, `?` or `~`); only a literal program, or a leading `$HOME/` when the script does not set HOME, is accepted; use the absolute path"
        ))
    } else {
        None
    }
}
/// A `grep`/`rg` run in quiet mode (`-q`, `--quiet`, `--silent`, or a short-option
/// cluster with `q`) with a pattern: it prints nothing and exits nonzero when the
/// pattern is absent, so its status is an assertion. Help, version and file-listing
/// requests never are.
fn quiet_search(args: &[String]) -> bool {
    let mut quiet = false;
    let mut operand = false;
    for a in args {
        match a.as_str() {
            "--help" | "--version" | "-V" | "--files" | "--type-list" => return false,
            "--quiet" | "--silent" => quiet = true,
            "-e" | "--regexp" | "-f" | "--file" => operand = true,
            s if s.starts_with("--") => {}
            s if s.starts_with('-') && s.len() > 1 => {
                // Only the flag letters before an attached value (`-qe alpha`, `-m1`).
                let flags: String = s[1..]
                    .chars()
                    .take_while(|c| c.is_ascii_alphabetic())
                    .collect();
                quiet |= flags.contains('q');
                operand |= flags.ends_with('e') || flags.ends_with('f');
            }
            _ => operand = true,
        }
    }
    quiet && operand
}
fn git_subcommand(words: &[String]) -> &[String] {
    let mut rest = &words[1..];
    while let Some(option) = rest.first().filter(|s| s.starts_with('-')) {
        let operands =
            usize::from(["-C", "-c", "--git-dir", "--work-tree"].contains(&option.as_str()));
        rest = rest.get(1 + operands..).unwrap_or(&[]);
    }
    rest
}
fn diff_asserts(args: &[String]) -> bool {
    args.iter().any(|s| s == "--exit-code" || s == "--quiet")
}
/// A text search (`grep` family, `rg`, `git grep`) whose exit status is "match"
/// (0) or "no match" (1). A printing search proves nothing by exit 0, but a check
/// that states `expected_exit_code` 1 asserts that nothing matched.
pub(super) fn search_command(argv: &[String]) -> bool {
    let words = command_words(argv);
    match words.first().map(|head| base(head)) {
        Some("grep" | "egrep" | "fgrep" | "rg") => true,
        Some("git") => git_subcommand(words).first().map(String::as_str) == Some("grep"),
        _ => false,
    }
}
/// Exit 1 is an ordinary result from these observation commands. Preserve
/// higher exit codes and explicit assertion forms as potentially failed checks.
pub(super) fn diagnostic_exit(argv: &[String], code: i64) -> bool {
    if code != 1 {
        return false;
    }
    let words = command_words(argv);
    match words.first().map(|head| base(head)) {
        Some("diff") => true,
        Some("grep" | "egrep" | "fgrep" | "rg") => !quiet_search(&words[1..]),
        Some("git") => {
            let rest = git_subcommand(words);
            match rest.first().map(String::as_str) {
                Some("grep") => !quiet_search(&rest[1..]),
                Some("diff") => !diff_asserts(rest),
                _ => false,
            }
        }
        _ => false,
    }
}
fn inline_shell_script(words: &[String]) -> Option<&str> {
    let (head, args) = words.split_first()?;
    if !matches!(base(head), "sh" | "bash" | "dash" | "zsh" | "ksh") {
        return None;
    }
    let mut args = args.iter();
    let mut inline = false;
    while let Some(word) = args.next() {
        if word == "-o" || word == "+o" {
            args.next();
        } else if word.starts_with('-') && !word.starts_with("--") {
            inline |= word[1..].contains('c');
        } else if !word.starts_with("--") && !word.starts_with('+') {
            return inline.then_some(word);
        }
    }
    // Preserve the trivial classification for a missing inline script.
    inline.then_some("")
}

/// Even an opaque inline shell may need a revision observation for failure
/// closure. This does not make it admissible as a verification pass.
pub fn observes_check_revision(argv: &[String]) -> bool {
    !trivial_command(argv)
        || inline_shell_script(command_words(argv)).is_some_and(|s| !s.is_empty())
}

/// The segments of an inline shell script split at its command separators (`;`,
/// newline, `&&`, `||`, `|`, a lone `&`), outside quotes. A `&` that belongs to a
/// redirection (`2>&1`, `&>`) is not a separator. Diagnostic only.
fn script_segments(script: &str) -> Vec<String> {
    let chars: Vec<char> = script.chars().collect();
    let (mut parts, mut current) = (Vec::new(), String::new());
    let mut quote: Option<char> = None;
    let mut i = 0;
    let mut flush = |current: &mut String| {
        let part = current.trim();
        if !part.is_empty() {
            parts.push(part.to_owned());
        }
        current.clear();
    };
    while i < chars.len() {
        let c = chars[i];
        match quote {
            Some(q) => {
                current.push(c);
                if c == q {
                    quote = None;
                } else if c == '\\' && q == '"' {
                    if let Some(next) = chars.get(i + 1) {
                        current.push(*next);
                        i += 1;
                    }
                }
            }
            None => match c {
                '\'' | '"' => {
                    quote = Some(c);
                    current.push(c);
                }
                '\\' => {
                    current.push(c);
                    if let Some(next) = chars.get(i + 1) {
                        current.push(*next);
                        i += 1;
                    }
                }
                '&' if matches!(current.chars().last(), Some('>' | '<'))
                    || chars.get(i + 1) == Some(&'>') =>
                {
                    current.push(c);
                }
                ';' | '\n' | '|' | '&' => {
                    flush(&mut current);
                    if matches!(c, '|' | '&') && chars.get(i + 1) == Some(&c) {
                        i += 1;
                    }
                }
                _ => current.push(c),
            },
        }
        i += 1;
    }
    flush(&mut current);
    parts
}
/// The individual checks an inline `sh`/`bash` script chains: two or more commands
/// besides its setup (`umask`, `cd`, `export`, `set`), joined by `&&`, `;`, a pipe,
/// `||` or similar. One receipt can verify one check, so such a script verifies none
/// of them. Each entry names a check by its program and first operand only (never
/// its other arguments). `None` when the argv is not such a script.
pub fn compound_checks(argv: &[String]) -> Option<Vec<String>> {
    let script = inline_shell_script(command_words(argv))?;
    let checks: Vec<String> = script_segments(script)
        .into_iter()
        .filter_map(|segment| {
            let words: Vec<String> = segment.split_whitespace().map(str::to_owned).collect();
            let words = command_words(&words);
            let head = words.first()?;
            if matches!(base(head), "umask" | "cd" | "export" | "set") {
                return None;
            }
            let name: Vec<String> = words
                .iter()
                .take(2)
                .map(|w| w.chars().take(40).collect::<String>())
                .collect();
            Some(name.join(" "))
        })
        .collect();
    (checks.len() >= 2).then_some(checks)
}
/// Guidance is deliberately separate from compound detection: the latter also
/// serves plan classification and must not be used as a shell parser. Only a
/// small, literal, setup-free sequence can supply examples; everything else is
/// opaque. A receipt for an inline script never certifies its constituent checks.
pub fn compound_checks_diagnostic(argv: &[String]) -> Option<String> {
    let script = inline_shell_script(command_words(argv))?;
    let advice = "inspect the original output and run the actual checks directly as separate command calls, citing each receipt; retain the original receipt";
    let examples = (|| {
        let commands = shell_script(script)?;
        if commands.len() < 2
            || script.len() > 180
            || argv.len() != 3
            || !matches!(base(&argv[0]), "sh" | "bash" | "dash")
            || !matches!(argv[1].as_str(), "-c" | "-lc")
        {
            return None;
        }
        let mut result = Vec::new();
        for command in commands {
            // Quotes, expansion, globbing, shell grammar, setup and wrappers are
            // not translated into argv. Do not invent a partial command either.
            if command.iter().any(|w| {
                w.raw != w.text
                    || w.raw.is_empty()
                    || !w
                        .raw
                        .bytes()
                        .all(|c| c.is_ascii_alphanumeric() || b"_./:,+@%=-".contains(&c))
            }) {
                return None;
            }
            let words: Vec<String> = command.into_iter().map(|w| w.text).collect();
            // Avoid copying arbitrary arguments, including secrets, into the
            // diagnostic. Only exact, known nontrivial check invocations are
            // rendered; all other commands retain generic recovery advice.
            let literal: Vec<&str> = words.iter().map(String::as_str).collect();
            if !matches!(
                literal.as_slice(),
                ["cargo", "check"]
                    | ["cargo", "test"]
                    | ["cargo", "test", "--lib"]
                    | ["cargo", "fmt", "--check"]
                    | ["cargo", "clippy"]
                    | ["npx", "tsc", "--noEmit"]
                    | ["npx", "vitest", "run"]
                    | ["npm", "test"]
                    | ["npm", "run", "lint"]
            ) {
                return None;
            }
            result.push(serde_json::to_string(&words).ok()?);
        }
        Some(result)
    })();
    Some(match examples {
        Some(examples) => format!("the inline shell receipt cannot verify individual checks; {advice}. For the literal sequence, run {}", examples.join(" and then ")),
        None => format!("the inline shell receipt cannot verify individual checks; {advice}. Shell control flow and expansions are opaque; do not run shell fragments as checks"),
    })
}
pub(super) fn unproved_inline_shell(argv: &[String]) -> bool {
    inline_shell_script(command_words(argv)).is_some_and(|s| !s.is_empty()) && trivial_command(argv)
}

/// Whether a command cannot verify a check: its exit status is not proven to come
/// from a nontrivial command (see `command_words`, `trivial_script`). A script file
/// is an ordinary project check, not an inline program.
pub fn trivial_command(argv: &[String]) -> bool {
    let w = command_words(argv);
    let Some(head) = w.first() else { return true };
    let program = base(head);
    // A file test or a quiet search asserts: its exit status is the check itself
    // (`test -f notes/a.txt`, `[ -s out ]`, `grep -q alpha notes/a.txt`). A bare
    // `test`, a printing search (`rg needle src`) or a help/version request does not.
    match program {
        "test" => return w.len() < 2,
        "[" => return w.len() < 3 || w.last().map(String::as_str) != Some("]"),
        "grep" | "egrep" | "fgrep" | "rg" => return !quiet_search(&w[1..]),
        _ => {}
    }
    if [
        ":", "ag", "basename", "cat", "cd", "date", "df", "diff", "dirname", "du", "echo", "env",
        "export", "fd", "file", "find", "head", "hostname", "id", "less", "ls", "more", "printenv",
        "printf", "pwd", "readlink", "realpath", "set", "sleep", "sort", "stat", "tail", "tee",
        "tr", "tree", "true", "type", "uname", "uniq", "wc", "which", "whoami", "yes", "exit",
        "return", "",
    ]
    .contains(&program)
    {
        return true;
    }
    if program == "git" {
        let rest = git_subcommand(w);
        return match rest.first().map(String::as_str) {
            None => true,
            Some("grep") => !quiet_search(&rest[1..]),
            Some("diff") => {
                !(diff_asserts(rest)
                    || rest.iter().any(|s| s == "--check")
                        && !rest.iter().any(|s| s == "--no-index"))
            }
            Some(s) => [
                "branch",
                "config",
                "describe",
                "log",
                "ls-files",
                "remote",
                "rev-parse",
                "show",
                "status",
            ]
            .contains(&s),
        };
    }
    inline_shell_script(w).is_some_and(|script| {
        // Script files are ordinary checks; zsh and ksh inline scripts are
        // outside the recognized grammar.
        !matches!(program, "sh" | "bash" | "dash") || trivial_script(script)
    })
}
#[cfg(test)]
mod compound_check_tests {
    use super::*;
    fn argv(words: &[&str]) -> Vec<String> {
        words.iter().map(|w| w.to_string()).collect()
    }
    /// One receipt verifies one check: a script chaining several names each of them
    /// (program and first operand only) and shows the split, one argv per check.
    #[test]
    fn a_compound_shell_check_names_its_individual_checks_and_the_split() {
        for (script, expected) in [
            (
                "npx tsc --noEmit && npx vitest run",
                vec!["npx tsc", "npx vitest"],
            ),
            (
                "umask 022; cargo check; cargo test --lib",
                vec!["cargo check", "cargo test"],
            ),
            (
                "cargo test | tee out.log",
                vec!["cargo test", "tee out.log"],
            ),
            (
                "cargo fmt --check || cargo test",
                vec!["cargo fmt", "cargo test"],
            ),
            (
                "cd web && npm run lint && npm test",
                vec!["npm run", "npm test"],
            ),
            (
                "cargo test 2>&1 && cargo clippy",
                vec!["cargo test", "cargo clippy"],
            ),
            (
                "grep -q 'a && b' f && cargo test",
                vec!["grep -q", "cargo test"],
            ),
        ] {
            let found = compound_checks(&argv(&["bash", "-c", script]));
            assert_eq!(
                found,
                Some(expected.iter().map(|s| s.to_string()).collect()),
                "{script}"
            );
        }
        let diagnostic =
            compound_checks_diagnostic(&argv(&["sh", "-c", "npx tsc --noEmit && npx vitest run"]))
                .unwrap();
        assert!(
            diagnostic
                .contains("[\"npx\",\"tsc\",\"--noEmit\"] and then [\"npx\",\"vitest\",\"run\"]"),
            "{diagnostic}"
        );
        let three = compound_checks_diagnostic(&argv(&[
            "sh",
            "-c",
            "cargo check && cargo test && cargo clippy",
        ]))
        .unwrap();
        assert!(three.contains("[\"cargo\",\"check\"] and then [\"cargo\",\"test\"] and then [\"cargo\",\"clippy\"]"), "{three}");
        for script in [
            "for x in a b; do cargo test; done",
            "f() { cargo test; }; f",
            "if cargo check; then cargo test; fi",
            "cargo test | cargo check",
            "cargo check || cargo test",
            "cargo test && echo ok",
            "cargo test && true",
            "cargo test && cargo test '$HOME'",
            "cargo test && cargo test $HOME",
            "cargo test && cargo test private-token",
            "cd web && npm test && npm run lint",
        ] {
            let diagnostic = compound_checks_diagnostic(&argv(&["sh", "-c", script])).unwrap();
            assert!(
                diagnostic.contains("inspect the original output") && diagnostic.contains("opaque"),
                "{script}: {diagnostic}"
            );
            assert!(!diagnostic.contains("[\""), "{script}: {diagnostic}");
        }
        for words in [
            argv(&["zsh", "-c", "cargo check && cargo test"]),
            argv(&["env", "A=1", "sh", "-c", "cargo check && cargo test"]),
            argv(&["bash", "-c", "cargo check && cargo test", "extra"]),
        ] {
            let diagnostic = compound_checks_diagnostic(&words).unwrap();
            assert!(
                diagnostic.contains("opaque") && !diagnostic.contains("[\""),
                "{diagnostic}"
            );
        }
    }
    /// A single check behind setup commands, a direct argv and a quoted separator are
    /// not compound.
    #[test]
    fn one_check_is_not_compound() {
        for words in [
            argv(&["bash", "-c", "umask 022 && cargo test"]),
            argv(&["sh", "-c", "export A=1; cd web; npm test"]),
            argv(&["bash", "-c", "grep -q 'a && b' notes.txt"]),
            argv(&["bash", "-c", "cargo test 2>&1"]),
            argv(&["cargo", "test"]),
            argv(&["bash", "scripts/check.sh"]),
        ] {
            assert_eq!(compound_checks(&words), None, "{words:?}");
        }
    }
}
#[cfg(test)]
mod evidence_policy_tests {
    use super::*;
    /// Test-first baselines: the assertion that the inner run failed as planned is a
    /// script file in scope, an ordinary check. An inverted inline shell (`! cmd`) or a
    /// bare nonzero run is not one.
    #[test]
    fn a_baseline_assertion_script_file_is_a_check_but_an_inverted_inline_shell_is_not() {
        let argv = |parts: &[&str]| parts.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert!(!trivial_command(&argv(&[
            "bash",
            "scripts/assert-baseline.sh"
        ])));
        assert!(!trivial_command(&argv(&[
            "timeout",
            "600",
            "sh",
            "tools/assert-failure.sh",
            "--",
            "cargo",
            "test",
        ])));
        assert!(trivial_command(&argv(&["sh", "-c", "! cargo test"])));
        assert!(trivial_command(&argv(&[
            "sh",
            "-c",
            "cargo test; test $? -ne 0"
        ])));
    }
    #[test]
    fn wrappers_searches_git_and_script_files_classify_by_real_command() {
        for argv in [
            vec!["/usr/bin/rg", "needle", "src"],
            vec![
                "env", "-u", "SECRET", "A=1", "timeout", "-k", "1", "30", "nice", "-n", "2", "ls",
            ],
            vec!["git", "-C", "project", "status"],
            vec!["git", "diff", "--stat"],
            vec!["sh", "-c", "pytest; echo masked"],
            vec!["sh", "-c", "exit 0"],
            vec!["printf", "passed"],
        ] {
            assert!(
                trivial_command(&argv.iter().map(|s| s.to_string()).collect::<Vec<_>>()),
                "{argv:?}"
            );
        }
        for argv in [
            vec!["timeout", "180", "python3", "-m", "pytest"],
            vec!["env", "A=1", "cargo", "test"],
            vec!["git", "-c", "core.fsmonitor=false", "diff", "--check"],
            vec!["/bin/sh", "scripts/check.sh"],
            vec!["npm", "run", "test"],
        ] {
            assert!(
                !trivial_command(&argv.iter().map(|s| s.to_string()).collect::<Vec<_>>()),
                "{argv:?}"
            );
        }
    }
    /// 2026-11-25 Dev qualification: a plan for "create notes/a.txt containing alpha"
    /// was refused because `test -f` and `grep -q` counted as checking nothing. A file
    /// test or a quiet search with a pattern asserts; printing searches do not.
    #[test]
    fn file_tests_and_quiet_searches_are_assertions() {
        let words = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        for argv in [
            &["test", "-f", "notes/a.txt"][..],
            &["/usr/bin/test", "-s", "out"],
            &["[", "-d", "dist", "]"],
            &["grep", "-q", "alpha", "notes/a.txt"],
            &["grep", "-qx", "alpha", "notes/a.txt"],
            &["grep", "--quiet", "-F", "alpha", "notes/a.txt"],
            &["grep", "-qe", "alpha", "notes/a.txt"],
            &["timeout", "10", "rg", "-q", "BETA", "notes/b.txt"],
        ] {
            assert!(!trivial_command(&words(argv)), "{argv:?}");
            // The inline-script grammar has no unquoted brackets.
            if argv[0] != "[" {
                let script = argv.join(" ");
                assert!(!trivial_command(&words(&["sh", "-c", &script])), "{script}");
            }
        }
        for argv in [
            &["test"][..],
            &["[", "-f", "x"],
            &["[", "]"],
            &["grep", "alpha", "notes/a.txt"],
            &["grep", "-q"],
            &["grep", "-q", "--version"],
            &["rg", "-q", "--files"],
            &["grep", "-c", "alpha", "notes/a.txt"],
        ] {
            assert!(trivial_command(&words(argv)), "{argv:?}");
        }
        assert!(trivial_command(&words(&[
            "sh",
            "-c",
            "grep -q a f || true"
        ])));
    }
    /// Owner stores 2026-11: AGENTS.md requires `umask 022`, which pushed workers
    /// into `bash -c "umask 022; ..."`, and every such check was kept unverified as
    /// `trivial_command`. Setup prefixes followed by one simple command are judged
    /// by that command; any other operator or expansion still proves nothing.
    #[test]
    fn shell_setup_prefixes_are_judged_by_their_one_check_command() {
        let argv = |shell: &str, script: &str| vec![shell.to_owned(), "-c".into(), script.into()];
        for (shell, script) in [
            ("bash", "umask 022; cargo test --locked"),
            ("/bin/sh", "umask 022 && cd packages/workspace-ui && timeout --kill-after=5 600 npx vitest run test/a.test.tsx"),
            ("bash", "export PATH=\"$HOME/.cargo/bin:$PATH\" CARGO_TERM_COLOR=never; cargo test -p core"),
            ("bash", "umask 022\nexport PATH=\"$HOME/bin:$PATH\"; exec npm test"),
            ("bash", "umask 022; exec timeout --kill-after=5 1500 \"$HOME/.cargo/bin/cargo\" test --locked -p x"),
            ("dash", "set -eu; set -o pipefail; cd 'crates/a b' && RUST_LOG=off cargo test -- 'name with spaces'"),
            ("bash", "umask 0022;cargo fmt --check"),
        ] {
            assert!(!trivial_command(&argv(shell, script)), "{shell} {script}");
            let mut flags = vec![shell.to_owned(), "-e".into(), "-o".into(), "pipefail".into()];
            flags.extend(argv("x", script).into_iter().skip(1));
            assert!(!trivial_command(&flags), "{flags:?}");
        }
        for (shell, script) in [
            ("bash", "umask 022"),
            ("bash", "umask 022; ls"),
            ("bash", "umask 022; cargo test | tail -5"),
            ("bash", "umask 022; cargo test || true"),
            ("bash", "cargo test > log 2>&1"),
            ("bash", "cargo test & wait"),
            ("bash", "cargo test\ntrue"),
            ("bash", "umask 022; cargo test $(echo -q)"),
            ("bash", "umask 022; cargo test `echo`"),
            ("bash", "$CHECK test"),
            ("bash", "export HOME=/tmp; \"$HOME/cargo\" test"),
            ("bash", "HOME=/tmp; cargo test"),
            ("bash", "touch x; cargo test"),
            ("bash", "coproc cargo test"),
            ("bash", "eval 'cargo test'"),
            ("bash", "! grep -n x file"),
            ("bash", "{ cargo test; }"),
            ("bash", "umask 022; cargo test 'unterminated"),
            ("bash", "umask 022;; cargo test"),
            ("bash", "umask 022; cargo test;"),
            ("bash", "cd x && pytest; echo done"),
            ("bash", "umask 022; bash -c 'cargo test; true'"),
            ("zsh", "umask 022; cargo test"),
            ("ksh", "umask 022; cargo test"),
        ] {
            assert!(trivial_command(&argv(shell, script)), "{shell} {script}");
        }
        // A nested inline script is judged the same way.
        assert!(!trivial_command(&argv(
            "bash",
            "umask 022; bash -c 'umask 022; cargo test'"
        )));
        // No script after -c proves nothing; a script file is a project check.
        assert!(trivial_command(&["bash".into(), "-c".into()]));
        assert!(!trivial_command(&[
            "bash".into(),
            "scripts/check.sh".into()
        ]));
    }
    /// A home-relative runner after `timeout` is not a literal program word, so the
    /// run stays unverified; the refusal names the tilde and the absolute form that
    /// does verify, instead of a generic "cannot verify".
    #[test]
    fn a_tilde_program_word_is_named_and_the_absolute_form_verifies() {
        let argv = |script: &str| vec!["bash".to_owned(), "-c".into(), script.into()];
        let tilde = argv(
            "umask 022 && /usr/bin/timeout --kill-after=5 900 ~/.cargo/bin/cargo test --locked",
        );
        assert!(trivial_command(&tilde));
        let reason = unsupported_program_word(&tilde).expect("names the program word");
        assert!(
            reason.contains("~/.cargo/bin/cargo") && reason.contains("tilde"),
            "{reason}"
        );
        assert!(reason.contains("absolute path"), "{reason}");
        let absolute = argv("umask 022 && /usr/bin/timeout --kill-after=5 900 /home/user/.cargo/bin/cargo test --locked");
        assert!(!trivial_command(&absolute));
        assert_eq!(unsupported_program_word(&absolute), None);
        let variable = argv("umask 022 && $CHECK test");
        assert!(trivial_command(&variable));
        assert!(unsupported_program_word(&variable).is_some_and(|r| r.contains("expansion")));
        // Other reasons for a trivial command are not misattributed to the program word.
        assert_eq!(unsupported_program_word(&argv("umask 022; ls")), None);
        assert_eq!(
            unsupported_program_word(&argv("cargo test | tail -5")),
            None
        );
        assert_eq!(
            unsupported_program_word(&["cargo".into(), "test".into()]),
            None
        );
    }
}
fn latest(db: &rusqlite::Connection, task: &str, kind: &str) -> CoreResult<Option<(i64, Value)>> {
    let row:Option<(i64,String)>=db.query_row("SELECT id,payload_json FROM runtime_events WHERE task_id=? AND type=? ORDER BY id DESC LIMIT 1",
        (task,kind),|r|Ok((r.get(0)?,r.get(1)?))).optional()?;
    row.map(|(id, s)| Ok((id, serde_json::from_str(&s)?)))
        .transpose()
}
/// A read-only execution can collect reports before the checkout is observable.
/// This receipt has no project digest and cannot certify a review waiver.
pub fn defer_read_only_baseline_tx(
    db: &Transaction<'_>,
    task: &str,
    snapshot: &EvidenceSnapshot,
) -> CoreResult<()> {
    let (state, revision) = domain::task_tx(db, task)?;
    if state != TaskState::PlanReady || !super::reconciliation::investigation_only(db, task)? {
        return refuse("execution_not_expected");
    }
    require_checkout(db, task, snapshot)?;
    event_tx(
        db,
        task,
        "EXECUTION_BASELINE",
        tag_checkout(
            json!({"revision":revision,"kind":"deferred_read_only","incomplete":true}),
            snapshot,
        ),
    )?;
    domain::state_tx(db, task, TaskState::Executing, None)
}

/// A writer added to a read-only revision needs a fresh pre-write observation.
/// The initial incomplete baseline remains part of the task history.
pub fn has_deferred_baseline(db: &Connection, task: &str, revision: i64) -> CoreResult<bool> {
    Ok(db.query_row(
        "SELECT coalesce((SELECT json_extract(payload_json,'$.kind')='deferred_read_only'
         FROM runtime_events WHERE task_id=? AND type='EXECUTION_BASELINE'
         AND json_extract(payload_json,'$.revision')=? ORDER BY id DESC LIMIT 1),0)",
        (task, revision),
        |r| r.get(0),
    )?)
}
pub fn needs_write_baseline(db: &Connection, task: &str, revision: i64) -> CoreResult<bool> {
    Ok(has_deferred_baseline(db, task, revision)?
        && !super::reconciliation::investigation_only(db, task)?)
}

pub fn record_write_baseline_tx(
    db: &Transaction<'_>,
    task: &str,
    snapshot: &EvidenceSnapshot,
) -> CoreResult<()> {
    let (_, revision) = domain::task_tx(db, task)?;
    if !has_deferred_baseline(db, task, revision)? {
        return refuse("execution_not_expected");
    }
    require_checkout(db, task, snapshot)?;
    record_execution_baseline_tx(db, task, revision, snapshot)
}

pub fn execution_baseline_tx(
    db: &Transaction<'_>,
    task: &str,
    snapshot: &EvidenceSnapshot,
) -> CoreResult<()> {
    let (state, revision) = domain::task_tx(db, task)?;
    if state != TaskState::PlanReady {
        return refuse("execution_not_expected");
    }
    require_checkout(db, task, snapshot)?;
    record_execution_baseline_tx(db, task, revision, snapshot)?;
    domain::state_tx(db, task, TaskState::Executing, None)
}

/// Record the canonical pre-effect baseline before the workspace reconciles old
/// assignment custody. The caller must run worktree settlement before claiming.
pub fn begin_checkout_recovery_tx(
    db: &Transaction<'_>,
    task: &str,
    snapshot: &EvidenceSnapshot,
) -> CoreResult<bool> {
    let (state, revision) = domain::task_tx(db, task)?;
    if state != TaskState::PlanReady
        || !crate::workspace::worktrees::assignments::recovery::needs_execution_recovery(
            db, task, revision,
        )?
    {
        return Ok(false);
    }
    require_bound_checkout(db, task, snapshot)?;
    record_execution_baseline_tx(db, task, revision, snapshot)?;
    domain::state_tx(db, task, TaskState::Executing, None)?;
    Ok(true)
}
fn record_execution_baseline_tx(
    db: &Transaction<'_>,
    task: &str,
    revision: i64,
    snapshot: &EvidenceSnapshot,
) -> CoreResult<()> {
    let d = digest(snapshot)?;
    event_tx(
        db,
        task,
        "EXECUTION_BASELINE",
        tag_checkout(
            json!({"revision":revision,"kind":"observed","revision_digest":d,"head":snapshot.head,
            "ignored_digest":snapshot.ignored_digest,
            "metadata_only":snapshot.metadata_only,"cap_reached":snapshot.cap_reached,"incomplete":snapshot.incomplete}),
            snapshot,
        ),
    )?;
    Ok(())
}
/// First baseline since reopen, not latest baseline, prevents a replan hiding
/// earlier unreviewed work. A fix cycle that already has a reviewer is re-reviewed.
pub fn add_review_tx(
    db: &Transaction<'_>,
    task: &str,
    snapshot: &EvidenceSnapshot,
) -> CoreResult<()> {
    schedule_review_tx(db, task, snapshot, false)
}

/// Invalidate a verification binding after observed drift. Only regular reviewed
/// work schedules a fresh review; the owner finish choice returns to planning.
pub fn review_changed_checkout_tx(
    db: &Transaction<'_>,
    task: &str,
    snapshot: &EvidenceSnapshot,
) -> CoreResult<()> {
    if domain::task_tx(db, task)?.0 != TaskState::Verifying {
        return refuse("verification_not_expected");
    }
    let binding = verification_binding_tx(db, task)?;
    let current = bound_digest_tx(db, task, snapshot)?;
    let reviewed = binding.digest;
    if let Some(answer) = binding.owner_close {
        let reused_input_changed = match require_reused_comparisons(db, task, snapshot) {
            Ok(()) => false,
            Err(error) if error.code() == "completion_project_revision_changed" => true,
            Err(error) => return Err(error),
        };
        if reviewed == current && !reused_input_changed {
            return refuse("verification_revision_unchanged");
        }
        event_tx(
            db,
            task,
            "VERIFICATION_REVISION_CHANGED",
            json!({"owner_close_event":answer,"verification_digest":reviewed,"observed_digest":current,
                "reused_input_changed":reused_input_changed}),
        )?;
        db.execute(
            "UPDATE runtime_tasks SET synthesis=NULL WHERE task_id=?",
            [task],
        )?;
        return domain::state_tx(db, task, TaskState::Planning, None);
    }
    let review_event = binding.review;
    if reviewed == current {
        match require_reused_comparisons(db, task, snapshot) {
            Err(CoreError::CompletionRevisionDrift(_)) => {
                // A second edit invalidated the subset during the rerun.
                event_tx(
                    db,
                    task,
                    "VERIFICATION_REVISION_CHANGED",
                    json!({"review_event":review_event,"reason":"retained_comparison_changed"}),
                )?;
                return Ok(());
            }
            Err(error) => return Err(error),
            Ok(()) => return refuse("verification_revision_unchanged"),
        }
    }
    // Name what the review bound, so an owner can tell a change to the task's own
    // files from a whole-checkout binding that another actor's change invalidated.
    let packet: Option<String> = db
        .query_row(
            "SELECT json_extract(payload_json,'$.binding') FROM runtime_events
             WHERE task_id=? AND type='REVIEW_PACKET' AND id<=? ORDER BY id DESC LIMIT 1",
            (task, review_event),
            |r| r.get(0),
        )
        .optional()?
        .flatten();
    let bound: Value = packet
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or(Value::Null);
    let mut changed = json!({"review_event":review_event,"reviewed_digest":reviewed,"observed_digest":current,
    "binding":{"kind":bound["kind"],"reason":bound["reason"]},
    "why":if bound["scope"] == super::reconciliation::DECLARED_SCOPES {
        "A file under this task's declared scopes, which its review bound, changed after the review."
    } else if bound["kind"] == "task_files" {
        "A file this task's review bound changed after the review."
    } else if let Some(reason) = bound["reason"].as_str() {
        checkout_binding_why(reason)
    } else {
        "The review bound the whole checkout, so any change in it, including another task's, invalidated it."
    }});
    if bound["kind"] != "task_files" && bound["reason"].is_null() {
        changed["binding"]["reason"] = json!("not_recorded");
    }
    if bound["scope"].is_string() {
        changed["binding"]["scope"] = bound["scope"].clone();
    }
    event_tx(db, task, "VERIFICATION_REVISION_CHANGED", changed)?;
    schedule_review_tx(db, task, snapshot, true)
}

/// Owner-facing cause of a whole-checkout review binding, from the packet's reason code.
fn checkout_binding_why(reason: &str) -> &'static str {
    match reason {
        "turn_outcome_unknown" => "A writing turn ended without a reply and its engine may still have been writing, so its changes are unknown and the review bound the whole checkout.",
        "outcome_unknown" | "settled_without_listing" => "A command's outcome was recovered without a record of the files it changed, so the review bound the whole checkout.",
        "too_many_changed_paths" | "too_many_paths" | "too_many_task_files" => "The task changed more files than a review can bind individually, so it bound the whole checkout.",
        "command_without_change_record" | "turn_without_change_record" => "A command or turn of an earlier build kept no record of the files it changed, so the review bound the whole checkout.",
        "effects_unconfirmed" => "An effect of this task was not confirmed, so the review bound the whole checkout.",
        "nested_checkout" | "listing_failed" => "The checkout's changes could not be listed, so the review bound the whole checkout.",
        _ => "The review bound the whole checkout because the task's changes could not be fully attributed.",
    }
}

/// Before the next REVIEW_STARTED, Recovery considers all effects already
/// recorded. Only historical commands can be covered by a new checkout
/// review and verification. Completion rechecks the exact start cutoff.
pub(super) fn historical_commands_need_review(db: &Connection, task: &str) -> CoreResult<bool> {
    use super::effects::{self, Purpose, Verdict};
    // Avoid a full receipt scan for ordinary tasks. A recorded uncertainty
    // is necessary but never sufficient to classify a historical command.
    let recorded: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM runtime_events WHERE task_id=?
         AND type='RUNTIME_UNCERTAINTY_RECORDED' AND actor='runtime')",
        [task],
        |row| row.get(0),
    )?;
    Ok(recorded
        && matches!(
            effects::assess(db, task, Purpose::Recovery)?,
            Verdict::Historical { .. }
        ))
}

fn schedule_review_tx(
    db: &Transaction<'_>,
    task: &str,
    snapshot: &EvidenceSnapshot,
    after_drift: bool,
) -> CoreResult<()> {
    crate::workspace::worktrees::assignments::require_integrated(db, task)?;
    let (state, revision) = domain::task_tx(db, task)?;
    if state
        != (if after_drift {
            TaskState::Verifying
        } else {
            TaskState::Executing
        })
    {
        return refuse("review_not_expected");
    }
    if !after_drift
        && crate::workspace::worktrees::assignments::sprint::review_peer(db, task)?.is_some()
    {
        return refuse("assignment_worktree_target_busy");
    }
    let nodes=db.prepare("SELECT node_id,stage,status FROM runtime_nodes WHERE task_id=? AND revision=? AND stage!='outcome_review' ORDER BY rowid")?
        .query_map((task,revision),|r|Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?,r.get::<_,String>(2)?)))?
        .collect::<Result<Vec<_>,_>>()?;
    if nodes.is_empty() || nodes.iter().any(|n| n.2 != "completed") {
        return refuse("execution_incomplete");
    }
    // An answer plan changed nothing, so there is nothing to review or verify: the
    // finished workers' reports go back to the coordinator, who answers the owner.
    if !after_drift && plan::answer_plan(db, task)? {
        event_tx(
            db,
            task,
            plan::ANSWER_PLAN_FINISHED,
            json!({"revision":revision,"nodes":nodes.iter().map(|n| &n.0).collect::<Vec<_>>(),
                "review":"not_required","verification":"not_required"}),
        )?;
        if !domain::return_to_coordinator_tx(db, task, plan::ANSWER_PLAN_RESULTS_READY)? {
            domain::stop_tx(db, task, plan::ANSWER_PLAN_RESULTS_READY)?;
        }
        return Ok(());
    }
    if !after_drift {
        if let Some(decision) = super::review::outside_plan_decision(db, task)? {
            // Hosts with a live decision channel settle it before replanning.
            // A host without that channel can still hand the review to its coordinator.
            if decision == super::review::OutsidePlanDecision::Waiting {
                return refuse("review_outcome_decision_pending");
            }
            if !domain::return_to_coordinator_tx(db, task, "review_outcomes_outside_plan")? {
                domain::stop_tx(db, task, "review_outcomes_outside_plan")?;
            }
            return Ok(());
        }
    }
    let observed = digest(snapshot).ok();
    let mut waiver = None;
    let typed_outputs = crate::deliverables::runtime_contract(db, task)?.is_some_and(|contract| {
        contract["produces"]
            .as_array()
            .is_some_and(|outputs| !outputs.is_empty())
    });
    let accepted = plan::plan_in_force(db, task)?.unwrap_or(Value::Null);
    let publication_pending = !plan::after_verification(&accepted).is_empty()
        || plan::verified_outcomes_pending(db, task)?;
    let replacement_pending: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM runtime_nodes n, json_each(n.result_json,'$.checks') c
           WHERE n.task_id=? AND n.revision=? AND n.stage='execution' AND n.status='completed'
             AND json_extract(c.value,'$.replacement_review.status')='pending')",
        (task, revision),
        |r| r.get(0),
    )?;
    let resolved_conflict: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM runtime_events WHERE task_id=? AND type='ASSIGNMENT_WORKTREE_INTEGRATED'
         AND json_extract(payload_json,'$.revision')=? AND json_type(payload_json,'$.conflict_id')='text')",
        (task, revision),
        |row| row.get(0),
    )?;
    // A resolver's merge decision needs independent review even if the resolved
    // bytes match an earlier baseline. Incomplete observations never waive review.
    let waivable = !after_drift
        && !resolved_conflict
        && accepted[plan::recovery_execution::KEY].is_null()
        && !snapshot.metadata_only
        && !snapshot.incomplete
        && !typed_outputs
        && !publication_pending
        && !replacement_pending
        && !super::automatic::enabled(db, task)?;
    if waivable && !nodes.iter().any(|n| n.1 == "review") {
        if let Some(d) = observed {
            let baseline:Option<String>=db.query_row("SELECT payload_json FROM runtime_events WHERE task_id=? AND type='EXECUTION_BASELINE'
                AND id>coalesce((SELECT max(id) FROM runtime_events WHERE task_id=? AND type='TASK_REOPENED'),0) ORDER BY id LIMIT 1",
                (task,task),|r|r.get(0)).optional()?;
            if let Some(s) = baseline {
                let b: Value = serde_json::from_str(&s)?;
                if b["kind"] == "observed"
                    && b["metadata_only"] != true
                    && b["incomplete"] != true
                    && b["revision_digest"] == d
                    && b["head"] == json!(snapshot.head)
                    && snapshot.ignored_digest.is_some()
                    && b["ignored_digest"] == json!(snapshot.ignored_digest)
                {
                    waiver = Some(
                        json!({"reason":"no_project_changes","reference":"execution_baseline","reference_revision":b["revision"]}),
                    );
                }
            }
            if waiver.is_none() {
                let approved:Option<i64>=db.query_row("SELECT revision FROM runtime_nodes WHERE task_id=? AND stage='review'
                    AND status='completed' AND role='worker-code-reviewer' AND json_extract(result_json,'$.verdict')='APPROVE'
                    AND json_extract(result_json,'$.project_digest')=? AND json_extract(result_json,'$.ignored_digest')=?
                    ORDER BY rowid DESC LIMIT 1",(task,d,snapshot.ignored_digest.as_deref().unwrap_or("")),|r|r.get(0)).optional()?;
                if let Some(r) = approved {
                    waiver = Some(
                        json!({"reason":"no_changes_since_approved_review","reference":"approved_review","reference_revision":r}),
                    );
                }
            }
        }
    }
    // Neither unchanged bytes nor an earlier approval can supply the
    // current reviewer's WORKER_COMPLETED required by verified_after_uncertainty.
    if waiver.is_some() && historical_commands_need_review(db, task)? {
        waiver = None;
    }
    if let Some(mut w) = waiver {
        w["revision"] = json!(revision);
        w["revision_digest"] = json!(observed);
        w["head"] = json!(snapshot.head);
        event_tx(db, task, "REVIEW_NOT_REQUIRED", w)?;
        return verification_ready_tx(db, task, revision);
    }
    let cycle: i64 = db.query_row(
        "SELECT review_cycle+1 FROM runtime_tasks WHERE task_id=?",
        [task],
        |r| r.get(0),
    )?;
    // The limit counts reviews since the cycle counter last restarted: a review that
    // raised a different problem than every earlier one restarts it
    // (`REVIEW_CYCLE_RESET`), so only the same problem coming back reaches the limit.
    // A coordinator-authorized repair owes one delta review. Keep both
    // counters intact. The preceding cycle can authorize only this successor.
    if cycle - super::review::review_cycle_base(db, task, revision)? > MAX_REVIEW_CYCLES as i64
        && (after_drift || !db.query_row(
            "SELECT EXISTS(SELECT 1 FROM runtime_events e
             WHERE e.task_id=?1 AND e.type='TARGETED_REVIEW_REPAIR_ASSIGNED'
               AND json_extract(e.payload_json,'$.revision')=?2
               AND json_extract(e.payload_json,'$.cycle')=?3
               AND json_extract(e.payload_json,'$.review')=?4
               AND json_array_length(e.payload_json,'$.fixes')>0
               AND NOT EXISTS(SELECT 1 FROM json_each(e.payload_json,'$.fixes') f
                 WHERE NOT EXISTS(SELECT 1 FROM runtime_nodes n WHERE n.task_id=e.task_id
                   AND n.revision=?2 AND n.node_id=f.value AND n.status='completed' AND n.stage='execution')))",
            (task,revision,cycle-1,format!("_review_{}",cycle-1)), |row| row.get::<_,bool>(0))?)
    {
        domain::stop_tx(db, task, "review_cycle_limit")?;
        return Ok(());
    }
    if phase::await_review_tx(db, task, revision, cycle - 1, observed)? {
        return Ok(());
    }
    db.execute("INSERT INTO runtime_nodes(task_id,revision,node_id,role,objective,dependencies_json,scope_json,stage,status)
        VALUES (?,?,?,'worker-code-reviewer','Independently review the objective, implementation and retained reports against the original goal: the review packet goal lists it verbatim with the owner messages and the plan outcomes, and an approved stage that leaves an outcome undelivered is not the goal. On a re-review the packet rereview section scopes the work: confirm each prior finding and review the repair delta and what it affects, not files an earlier review covered at the same bytes. Use the review packet change_boundary to assess task-written paths across plans and relevant baseline changes. Follow live read_capsule coverage for outstanding reads. Skip reviewed_before at the same bytes and current_read=true. Check claims that tests are excluded against the applicable build target, configuration or test listing. Disclose unverified coverage. The packet lists outstanding_verification_commands when earlier checks remain owed to runtime verification.',?,'[\"**\"]','review','pending')",
        (task,revision,format!("_review_{cycle}"),json!(nodes.iter().map(|n|&n.0).collect::<Vec<_>>()).to_string()))?;
    // The reviewer routes as review work at the highest complexity of the work it
    // reviews; it names no provider or model (independence is chosen by routing).
    let accepted: Option<String> = db.query_row(
        "SELECT plan_json FROM runtime_tasks WHERE task_id=?",
        [task],
        |r| r.get(0),
    )?;
    let accepted: Value = serde_json::from_str(accepted.as_deref().unwrap_or("{}"))?;
    let rank = |c: &str| ["low", "normal", "high"].iter().position(|v| *v == c);
    let complexity = nodes
        .iter()
        .filter(|n| n.1 == "execution")
        .filter_map(|n| {
            let routing = plan::node_routing(&accepted, &n.0);
            routing["complexity"].as_str().and_then(rank)
        })
        .max()
        .map_or("normal", |i| ["low", "normal", "high"][i]);
    plan::record_node_routing_tx(
        db,
        task,
        &format!("_review_{cycle}"),
        &json!({"work_kind":"review","complexity":complexity}),
    )?;
    db.execute(
        "UPDATE runtime_tasks SET review_cycle=? WHERE task_id=?",
        (cycle, task),
    )?;
    domain::state_tx(db, task, TaskState::Reviewing, None)
}
pub fn start_review_tx(
    db: &Transaction<'_>,
    task: &str,
    assignment: &str,
    snapshot: &EvidenceSnapshot,
) -> CoreResult<()> {
    let state = domain::task_tx(db, task)?.0;
    let scoped = super::outcome_review::scoped_assignment(db, task, assignment)?;
    if !matches!(
        (state, scoped),
        (TaskState::Reviewing, false) | (TaskState::Executing, true)
    ) {
        return refuse("review_not_expected");
    }
    let current: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM runtime_nodes n JOIN runtime_tasks t USING(task_id)
        WHERE n.task_id=? AND n.assignment_ref=? AND n.revision=t.revision AND n.stage IN ('review','outcome_review')
        AND n.role='worker-code-reviewer' AND n.status='running')",
        (task, assignment),
        |r| r.get(0),
    )?;
    if !current {
        return refuse("stale_assignment_result");
    }
    let bound: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM runtime_events WHERE task_id=? AND type='REVIEW_STARTED'
        AND json_extract(payload_json,'$.assignment_ref')=?)",
        (task, assignment),
        |r| r.get(0),
    )?;
    if bound {
        return refuse("review_already_bound");
    }
    // The host records the packet first, so its binding is known here.
    let (revision_digest, binding) = review_digest_tx(db, task, assignment, snapshot)?;
    let risk: Option<String> = db.query_row(
        "SELECT json_extract(payload_json,'$.packet.review_strategy.risk') FROM runtime_events
         WHERE task_id=? AND type='REVIEW_PACKET' AND json_extract(payload_json,'$.assignment_ref')=?
         ORDER BY id DESC LIMIT 1",
        (task, assignment), |r| r.get(0),
    ).optional()?.flatten();
    let mut payload =
        json!({"assignment_ref":assignment,"revision_digest":revision_digest,"binding":binding});
    if !snapshot.metadata_only && !snapshot.cap_reached && !snapshot.incomplete {
        payload["checkout_digest"] = json!(snapshot.project_digest);
        payload["ignored_digest"] = json!(snapshot.ignored_digest);
    }
    if !super::outcome_review::scoped_assignment(db, task, assignment)? {
        payload["binding_scope"] = json!(review_binding_scope(db, task, assignment)?);
    }
    // A re-review records what it covers: the earlier reviews, the prior finding ids
    // and the digest of the repair delta it was given.
    if let Some(covered) = review_packet_of(db, task, assignment)?
        .as_ref()
        .and_then(super::review::rereview::summary)
    {
        payload["rereview"] = covered;
    }
    if let Some(risk) = risk {
        payload["risk"] = json!(risk);
        let (revision, node): (i64, String) = db.query_row(
            "SELECT revision,node_id FROM runtime_nodes WHERE task_id=? AND assignment_ref=?",
            (task, assignment),
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        payload["revision"] = json!(revision);
        payload["node"] = json!(node);
    }
    event_tx(db, task, "REVIEW_STARTED", tag_checkout(payload, snapshot))?;
    Ok(())
}
/// Result publication/ownership is checked in the transaction. A report is not
/// acceptance, and finishing a node never releases an engine reservation.
enum Independence {
    Independent(Value),
    Unverified(Value),
    Warning(Value),
    Refused,
}

/// The host records the exact packet delivered to a reviewer and the native
/// project channel records every file read.  A reviewer result is not allowed
/// to claim a complete verdict until those two authoritative records agree.
/// This is deliberately scoped to the packet (not the checkout): unrelated
/// files must never become a surprise review obligation.
/// The changed files a review has not read completely on its own channel, from its
/// latest review packet. Each entry is `{"path"|"kind","reason"}`. An INCOMPLETE
/// review is not asked for parts it declared blocked by a dead end, nor for paths
/// outside its read scope that it cannot resolve itself; any other verdict must have
/// read every listed changed file the packet marks `required`: the task's own
/// changes (write receipts and paths its commands changed). A file another actor
/// changed in the shared checkout is listed as context (`required: false`) and is
/// never a missing item. A packet without the mark (an earlier build), or one
/// whose attribution was incomplete, requires every listed file.
///
/// A change set the host could not enumerate completely (no usable baseline
/// manifest, or more changed files than the packet lists) is a host limit no
/// reviewer can resolve, so it is not a missing item: the verdict covers the listed
/// files, and `review_change_set_limits_tx` records what was not listed with the
/// result, never as verified. A listed file whose current bytes have no reviewable
/// text (binary, an image the review was not shown, opaque encoded or minified
/// content) is likewise not a missing item but such a recorded limit.
///
/// A required file whose exact bytes the task's review lineage already settled as
/// unread (`settled_unread_tx`) is not a missing item either: it is disclosed with
/// the approval as a file the reviewer did not read, never required again.
pub fn review_coverage_missing_tx(
    db: &rusqlite::Connection,
    task: &str,
    assignment: &str,
    result: &Value,
) -> CoreResult<Vec<Value>> {
    Ok(pending_coverage_gaps(db, task, assignment, result)?
        .into_iter()
        .map(|(missing, _)| missing)
        .collect())
}

type CoverageGap = (Value, Option<(String, String)>);

fn pending_coverage_gaps(
    db: &rusqlite::Connection,
    task: &str,
    assignment: &str,
    result: &Value,
) -> CoreResult<Vec<CoverageGap>> {
    // A follow-up review slice exists to cover what the review before it left unread,
    // so the files settled as unread by that lineage are required of it again.
    let settled = settled_unread_for_review(db, task, assignment)?;
    Ok(coverage_gaps(db, task, assignment, result)?
        .into_iter()
        .filter(|(_, sha)| !sha.as_ref().is_some_and(|key| settled.contains(key)))
        .collect())
}

/// The progress of a review's required changed-file reading, for the reply of every
/// read tool: `{required_files, read, unread, next, more_unread}`. `unread` is what an
/// approval submitted now would be refused for (`review_file_coverage_required`), so
/// the reviewer sees what remains before it submits. `None` when the review has no
/// packet or lists no required file.
pub fn review_coverage_progress_tx(
    db: &rusqlite::Connection,
    task: &str,
    assignment: &str,
) -> CoreResult<Option<Value>> {
    let Some(packet) = review_packet_of(db, task, assignment)? else {
        return Ok(None);
    };
    let listed = packet["changed_files"]["files"]
        .as_array()
        .map(|files| {
            files
                .iter()
                .take(super::reconciliation::REVIEW_PACKET_FILES)
                .filter(|file| file["required"] != false)
                .count()
        })
        .unwrap_or(0);
    let missing = review_coverage_missing_tx(db, task, assignment, &json!({"verdict":"APPROVE"}))?;
    let unread = missing.len();
    let required = listed.max(unread);
    if required == 0 {
        return Ok(None);
    }
    const NEXT: usize = 5;
    let next: Vec<String> = missing
        .iter()
        .take(NEXT)
        .map(|m| match m["path"].as_str() {
            Some(path) => format!("{path} ({})", m["reason"].as_str().unwrap_or("")),
            None => format!(
                "{} ({})",
                m["kind"].as_str().unwrap_or("change"),
                m["reason"].as_str().unwrap_or("")
            ),
        })
        .collect();
    Ok(Some(
        json!({"required_files":required,"read":required - unread,"unread":unread,
        "next":next,"more_unread":unread.saturating_sub(NEXT)}),
    ))
}

fn settled_unread_for_review(
    db: &rusqlite::Connection,
    task: &str,
    assignment: &str,
) -> CoreResult<BTreeSet<(String, String)>> {
    if followup_slice(db, task, assignment)? {
        Ok(BTreeSet::new())
    } else {
        settled_unread_tx(db, task)
    }
}

const REVIEW_READ_GUIDANCE: &str = concat!(
    "Use read_capsule with review_coverage=true. Pass next_cursor as coverage_cursor until null, ",
    "even on empty pages. Restart without a cursor after checkout or packet changes. ",
    "Skip current_read=true and reviewed_before at the same bytes. Follow next_step for changed ",
    "or unbound versions and disclose unresolved limits. For read_required use bounded project_read ",
    "pages on the exact path. Resume at resume_project_read when supplied. Cover all inclusive ",
    "review_lines (read_windows can combine nearby ranges), otherwise cover the whole text. ",
    "Use only property checks for sensitive_properties. If advertised, prefer read_batch for up to ",
    "8 independent project_read calls. Only inline batch items add coverage. Retry deferred items ",
    "with smaller pages or direct project_read. The runtime checks coverage and binding on submission."
);

/// Advisory coverage of the latest packet. The host supplies a bounded walk of
/// the exact checkout. This performs no review transition or receipt mutation.
pub fn review_coverage_status_tx(
    db: &rusqlite::Connection,
    task: &str,
    assignment: &str,
    cursor: Option<&str>,
    allowed: impl Fn(&str) -> bool,
    mut observe: impl FnMut(&str) -> Option<String>,
) -> CoreResult<Value> {
    let revision: Option<i64> = db.query_row(
        "SELECT n.revision FROM runtime_nodes n JOIN runtime_tasks t USING(task_id)
         WHERE n.task_id=? AND n.assignment_ref=? AND n.revision=t.revision AND n.status='running'
         AND ((n.stage='review' AND t.state='REVIEWING') OR (n.stage='outcome_review' AND t.state='EXECUTING'))",
        (task, assignment),
        |row| row.get(0),
    ).optional()?;
    let Some(revision) = revision else {
        return refuse("review_assignment_not_active");
    };
    let Some(packet) = review_packet_of(db, task, assignment)? else {
        if cursor.is_some() {
            return refuse("invalid_review_coverage_cursor");
        }
        return Ok(
            json!({"status":"packet_unavailable","revision":revision,"all_current_versions_read":false}),
        );
    };
    let changed = &packet["changed_files"];
    let Some(files) = changed["files"].as_array() else {
        return Ok(
            json!({"status":"packet_unavailable","revision":revision,"all_current_versions_read":false}),
        );
    };
    let attributed = changed["attribution_complete"] == true;
    let beyond = if attributed || changed["attribution"]["reason"].is_string() {
        &changed["more"]["required"]
    } else {
        &changed["more"]["count"]
    };
    // A complete manifest can still contain changes whose task attribution is
    // unknown. An empty list of required paths is insufficient in that case.
    let attribution_complete = attributed && changed["attribution"]["reason"].is_null();
    let mut paths = BTreeSet::new();
    let complete = changed["complete"] == true
        && attribution_complete
        && beyond.as_u64().unwrap_or(0) == 0
        && files.len() <= super::reconciliation::REVIEW_PACKET_FILES
        && files
            .iter()
            .filter(|file| file["required"] != false)
            .all(|file| file["path"].as_str().is_some_and(|path| paths.insert(path)));
    let outside: BTreeSet<&str> = packet["outside_read_scope"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    let before = review_channel(db, task, assignment)?;
    let settled = settled_unread_for_review(db, task, assignment)?;
    let mut required: Vec<_> = files
        .iter()
        .take(super::reconciliation::REVIEW_PACKET_FILES)
        .filter(|file| file["required"] != false)
        .collect();
    // Put actionable, hash-bound reads before previously covered files and
    // historical entries without a current version in the packet.
    required.sort_by_key(|&file| {
        (
            !file["current_sha256"].is_string(),
            file["reviewed_before"] == true,
            file["path"].as_str().unwrap_or_default(),
        )
    });
    let binding = crate::digest(&serde_json::to_vec(&(
        task, revision, assignment, &before, &packet,
    ))?);
    let start = match cursor {
        None => 0,
        Some(cursor) => {
            let Some((owner, next)) = cursor.split_once('.') else {
                return refuse("invalid_review_coverage_cursor");
            };
            let Some(next) = next
                .parse::<usize>()
                .ok()
                .filter(|next| owner == binding && *next > 0 && *next < required.len())
            else {
                return refuse("invalid_review_coverage_cursor");
            };
            next
        }
    };
    const PAGE_FILES: usize = 16;
    // Leave room for the tool envelope and cursor. A page may end before
    // PAGE_FILES because paths and review ranges have variable sizes.
    let mut budget = 12usize * 1024;
    let mut next = start;
    let mut remaining = Vec::new();
    let mut redacted = 0;
    let mut covered = 0;
    let mut deleted = 0;
    let mut page_read = true;
    let mut page_current = true;
    for file in required.iter().skip(start).take(PAGE_FILES) {
        let Some(path) = file["path"].as_str() else {
            page_read = false;
            page_current = false;
            next += 1;
            continue;
        };
        if !allowed(path) {
            redacted += 1;
            page_read = false;
            page_current = false;
            next += 1;
            continue;
        }
        let expected = file["current_sha256"].as_str();
        let observed = if outside.contains(path) {
            None
        } else {
            observe(path)
        };
        let status = if outside.contains(path) {
            "outside_read_scope"
        } else if observed.is_none() {
            "unobservable"
        } else if file["change"] == "deleted" && observed.as_deref() == Some("absent") {
            "deleted"
        } else if expected.is_none() && observed.as_deref() == Some("directory") {
            "directory"
        } else if expected.is_none() && observed.as_deref() == Some("absent") {
            "absent_without_packet_version"
        } else if expected.is_none() {
            "unbound_current_version"
        } else if observed.as_deref() != expected {
            "changed_since_packet"
        } else {
            match file_coverage(db, task, assignment, before.as_deref(), file)? {
                FileCoverage::Covered => "covered",
                FileCoverage::NoText => "no_reviewable_text",
                FileCoverage::Missing(_)
                    if expected.is_some_and(|sha| {
                        settled.contains(&(path.to_owned(), sha.to_owned()))
                    }) =>
                {
                    "settled_unread"
                }
                FileCoverage::Missing(_) => "read_required",
            }
        };
        let current_read = if matches!(status, "changed_since_packet" | "unbound_current_version")
            && observed.as_deref().is_some_and(|value| value.len() == 64)
        {
            // The old packet's line ranges cannot prove coverage for different bytes.
            let current = json!({"path":path,"current_sha256":observed,
            "review_content":if file["review_content"] == SENSITIVE_PROPERTIES {
                SENSITIVE_PROPERTIES
            } else {
                ""
            }});
            matches!(
                file_coverage(db, task, assignment, before.as_deref(), &current)?,
                FileCoverage::Covered
            )
        } else {
            status == "covered"
        };
        let row_is_absent = observed.as_deref() == Some("absent");
        let mut row = json!({
            "path":path,"status":status,
            "review_lines":if status == "read_required" { &file["review_lines"] } else { &Value::Null },"current_sha256":observed,"packet_sha256":expected,
            "current_read":current_read,
            "next_step":match status {
                "changed_since_packet" | "unbound_current_version" if current_read || row_is_absent => "submit_for_rebind",
                "changed_since_packet" | "unbound_current_version" | "read_required"
                    if file["review_content"] == SENSITIVE_PROPERTIES => "check_properties_only",
                "changed_since_packet" | "unbound_current_version" => "read_current_version",
                "read_required" if file["review_lines"].is_array() => "read_packet_line_ranges",
                "read_required" => "read_current_version",
                "outside_read_scope" | "unobservable" | "no_reviewable_text" | "settled_unread" |
                    "absent_without_packet_version" => "disclose_limit_if_unresolved",
                _ => "none",
            }
        });
        if (status == "read_required" || row["next_step"] == "read_current_version")
            && file["review_content"] != SENSITIVE_PROPERTIES
        {
            let key = format!("file-read:{}", crate::digest(path.as_bytes()));
            let receipt: Option<String> = db
                .query_row(
                    "SELECT result_json FROM runtime_requests
                 WHERE task_id=? AND actor=? AND request_key=? AND operation='native_file_read'
                 AND json_extract(result_json,'$.sha256')=?",
                    (task, before.as_deref(), key, observed.as_deref()),
                    |r| r.get(0),
                )
                .optional()?;
            if let Some(receipt) = receipt {
                let receipt = serde_json::from_str(&receipt)?;
                if let Some(next) = review_file_resume(path, &row["review_lines"], &receipt) {
                    row["resume_project_read"] = next;
                }
            }
        }
        match status {
            "covered" => covered += 1,
            "deleted" => deleted += 1,
            _ => {
                let mut size = row.to_string().len() + 1;
                if row["next_step"] == "read_packet_line_ranges" && file["read_windows"].is_array()
                {
                    // Optional hints must never displace the required ranges.
                    let extra =
                        r#","read_windows":"#.len() + file["read_windows"].to_string().len();
                    if size + extra <= budget {
                        row["read_windows"] = file["read_windows"].clone();
                        size += extra;
                    }
                }
                let Some(left) = budget.checked_sub(size) else {
                    if next == start {
                        return refuse("review_coverage_entry_too_large");
                    }
                    break;
                };
                budget = left;
                remaining.push(row);
            }
        }
        page_read &= current_read || status == "deleted";
        page_current &= !matches!(
            status,
            "changed_since_packet"
                | "unbound_current_version"
                | "absent_without_packet_version"
                | "directory"
                | "unobservable"
                | "outside_read_scope"
        );
        next += 1;
    }
    let whole_packet = start == 0 && next == required.len();
    let next_cursor = (next < required.len()).then(|| format!("{binding}.{next}"));
    Ok(
        json!({"status":"observed","revision":revision,"packet_complete":complete,
            "listed_packet_versions_current":complete && whole_packet && page_current,
            "attribution_complete":attribution_complete,
            "unlisted_required":beyond,"redacted_required":redacted,
            "all_current_versions_read":complete && whole_packet && page_read
                && packet["read_scope_covers_change"] == true && before.is_some(),
            "files":remaining,"covered_count":covered,"deleted_count":deleted,
            "next_cursor":next_cursor,"all_page_versions_read":page_read && before.is_some(),
            "message":REVIEW_READ_GUIDANCE
        }),
    )
}

// A positioned read may leave a gap before its returned continuation. Find
// the first uncovered required line from all receipts for these exact bytes.
fn review_file_resume(path: &str, ranges: &Value, read: &Value) -> Option<Value> {
    if read["content"] == "binary" {
        return None;
    }
    let seen: BTreeSet<_> = read["lines"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_u64)
        .collect();
    let offset = if let Some(ranges) = ranges.as_array() {
        ranges.iter().find_map(|range| {
            let (start, end) = range[0].as_u64().zip(range[1].as_u64())?;
            (start..=end).find(|line| !seen.contains(line))
        })?
    } else {
        (1..=seen.len() as u64 + 1).find(|line| !seen.contains(line))?
    };
    let mut next = json!({"path":path,"offset":offset});
    if let Some(column) = read["partial_lines"][offset.to_string()]
        .as_u64()
        .filter(|&prefix| prefix > 0)
        .and_then(|prefix| prefix.checked_add(1))
    {
        next["column"] = json!(column);
    }
    Some(next)
}

#[cfg(test)]
mod review_coverage_status_tests {
    use super::*;

    fn coverage_db() -> rusqlite::Connection {
        let db = rusqlite::Connection::open_in_memory().unwrap();
        db.execute_batch("
            CREATE TABLE runtime_tasks(task_id TEXT, revision INTEGER, state TEXT);
            CREATE TABLE runtime_nodes(task_id TEXT, revision INTEGER, node_id TEXT, assignment_ref TEXT, stage TEXT, status TEXT, result_json TEXT);
            CREATE TABLE trusted_channels(task_id TEXT, assignment_id TEXT, channel_id TEXT, revoked_at TEXT);
            CREATE TABLE runtime_events(id INTEGER PRIMARY KEY, task_id TEXT, type TEXT, payload_json TEXT);
            CREATE TABLE runtime_requests(task_id TEXT, operation TEXT, actor TEXT, request_key TEXT, result_json TEXT);
            INSERT INTO runtime_tasks VALUES('t',1,'REVIEWING');
            INSERT INTO runtime_nodes VALUES('t',1,'_review_1','a','review','running',NULL);
            INSERT INTO trusted_channels VALUES('t','a','channel',NULL);
        ").unwrap();
        db
    }

    #[test]
    fn review_coverage_reuses_exact_reads_and_keeps_property_checks_local() {
        let db = coverage_db();
        let sha = "a".repeat(64);
        db.execute_batch(
            "INSERT INTO runtime_nodes VALUES('t',1,'_review_0','prior','review','completed','{}');
             INSERT INTO trusted_channels VALUES('t','prior','old','revoked');",
        )
        .unwrap();
        for path in ["stable.rs", "settings"] {
            db.execute(
                "INSERT INTO runtime_requests VALUES('t','native_file_read','old',?,?)",
                (
                    format!("file-read:{}", crate::digest(path.as_bytes())),
                    json!({"sha256":sha,"complete":true}).to_string(),
                ),
            )
            .unwrap();
        }
        let mut packet = json!({"read_scope_covers_change":true,"changed_files":{
        "complete":true,"attribution_complete":true,"files":[
            {"path":"stable.rs","current_sha256":sha,"required":true},
            {"path":"settings","current_sha256":sha,"required":true,
                "review_content":"sensitive_properties"},
            {"path":"change.rs","current_sha256":sha,"required":true,
                "review_lines":[[2,4],[7,9]],"read_windows":[[2,9]]}
        ]}});
        mark_reviewed_before(&db, "t", "a", &mut packet).unwrap();
        let changed = &packet["changed_files"];
        assert_eq!(changed["files"][0]["reviewed_before"], true);
        assert!(changed["files"][1]["reviewed_before"].is_null());
        assert_eq!(changed["coverage_at_brief"]["listed_reads_remaining"], 2);
        assert_eq!(packet["rereview"]["delta"]["reviewed_unchanged_files"], 1);
        db.execute(
            "INSERT INTO runtime_events(task_id,type,payload_json) VALUES('t','REVIEW_PACKET',?)",
            [json!({"assignment_ref":"a","packet":packet}).to_string()],
        )
        .unwrap();
        let status =
            review_coverage_status_tx(&db, "t", "a", None, |_| true, |_| Some(sha.clone()))
                .unwrap();
        assert_eq!(status["message"], changed["coverage_at_brief"]["guidance"]);
        assert_eq!(status["covered_count"], 1);
        assert_eq!(status["files"].as_array().unwrap().len(), 2);
        assert_eq!(status["files"][0]["path"], "change.rs");
        assert_eq!(status["files"][0]["review_lines"], json!([[2, 4], [7, 9]]));
        assert_eq!(status["files"][0]["read_windows"], json!([[2, 9]]));
        assert_eq!(status["files"][1]["path"], "settings");
        assert_eq!(status["files"][1]["status"], "read_required");
        assert_eq!(status["files"][1]["next_step"], "check_properties_only");
    }

    #[test]
    fn review_coverage_status_distinguishes_stale_and_bounded_requirements() {
        let db = coverage_db();
        let original = "a".repeat(64);
        let newer = "b".repeat(64);
        let mut packet = json!({"read_scope_covers_change":true,"changed_files":{
            "complete":true,"attribution_complete":true,"files":[{"path":"source.rs","current_sha256":original,"required":true,
                "review_lines":[[15,16],[19,20]],"read_windows":[[15,20]]},
                {"path":"stable.rs","current_sha256":original,"required":true},
                {"path":"gone.rs","change":"deleted","required":true}]}});
        let save = |packet: &Value| {
            db.execute("INSERT INTO runtime_events(task_id,type,payload_json) VALUES('t','REVIEW_PACKET',?)",
                [json!({"assignment_ref":"a","packet":packet}).to_string()]).unwrap();
        };
        let receipt = |sha: &str| {
            let key = format!("file-read:{}", crate::digest(b"source.rs"));
            db.execute("DELETE FROM runtime_requests WHERE request_key=?", [&key])
                .unwrap();
            db.execute(
                "INSERT INTO runtime_requests VALUES('t','native_file_read','channel',?,?)",
                (key, json!({"sha256":sha,"complete":true}).to_string()),
            )
            .unwrap();
        };
        let status = |source: &str| {
            review_coverage_status_tx(
                &db,
                "t",
                "a",
                None,
                |_| true,
                |path| match path {
                    "source.rs" => Some(source.into()),
                    "stable.rs" => Some(original.clone()),
                    "gone.rs" => Some("absent".into()),
                    _ => panic!("out-of-scope read"),
                },
            )
            .unwrap()
        };
        save(&packet);
        db.execute(
            "INSERT INTO runtime_requests VALUES('t','native_file_read','channel',?,?)",
            (
                format!("file-read:{}", crate::digest(b"stable.rs")),
                json!({"sha256":original,"complete":true}).to_string(),
            ),
        )
        .unwrap();
        let result = status(&original);
        assert_eq!(result["deleted_count"], 1);
        assert_eq!(result["files"][0]["status"], "read_required");
        assert_eq!(result["all_current_versions_read"], false);
        receipt(&original);
        assert_eq!(status(&original)["all_current_versions_read"], true);
        db.execute("UPDATE trusted_channels SET revoked_at='revoked'", [])
            .unwrap();
        db.execute(
            "INSERT INTO trusted_channels VALUES('t','a','replacement',NULL)",
            [],
        )
        .unwrap();
        assert_eq!(status(&original)["files"][0]["status"], "read_required");
        db.execute(
            "DELETE FROM trusted_channels WHERE channel_id='replacement'",
            [],
        )
        .unwrap();
        db.execute("UPDATE trusted_channels SET revoked_at=NULL", [])
            .unwrap();
        assert_eq!(status(&original)["all_current_versions_read"], true);
        let changed = status(&newer);
        assert_eq!(changed["files"].as_array().unwrap().len(), 1);
        assert_eq!(changed["files"][0]["status"], "changed_since_packet");
        assert!(changed["files"][0].get("read_windows").is_none());
        assert_eq!(changed["covered_count"], 1);
        db.execute(
            "UPDATE runtime_requests SET result_json=? WHERE request_key=?",
            (
                json!({"sha256":newer,"complete":false,"lines":[15,16],
                    "next_read":{"path":"source.rs","offset":17}})
                .to_string(),
                format!("file-read:{}", crate::digest(b"source.rs")),
            ),
        )
        .unwrap();
        let partial = status(&newer);
        assert_eq!(partial["files"][0]["current_read"], false);
        assert_eq!(partial["files"][0]["resume_project_read"]["offset"], 1);
        db.execute(
            "UPDATE runtime_requests SET result_json=? WHERE request_key=?",
            (
                json!({"sha256":newer,"complete":false,"lines":(1..=16).collect::<Vec<_>>(),
                    "partial_lines":{"17":2000}})
                .to_string(),
                format!("file-read:{}", crate::digest(b"source.rs")),
            ),
        )
        .unwrap();
        let resumed = status(&newer);
        let resume = &resumed["files"][0]["resume_project_read"];
        assert_eq!(resume["offset"], 17);
        assert_eq!(resume["column"], 2001);
        receipt(&newer);
        assert_eq!(status(&newer)["files"][0]["current_read"], true);
        assert_eq!(status(&newer)["files"][0]["next_step"], "submit_for_rebind");
        assert_eq!(status(&newer)["all_current_versions_read"], true);
        assert_eq!(status(&newer)["listed_packet_versions_current"], false);
        packet["changed_files"]["files"][0]["current_sha256"] = json!(newer);
        packet["changed_files"]["more"] = json!({"count":1,"required":1});
        save(&packet);
        assert_eq!(status(&newer)["all_current_versions_read"], false);
        packet["changed_files"]
            .as_object_mut()
            .unwrap()
            .remove("more");
        packet["outside_read_scope"] = json!(["blocked.rs"]);
        packet["read_scope_covers_change"] = json!(false);
        packet["changed_files"]["files"]
            .as_array_mut()
            .unwrap()
            .push(json!({"path":"blocked.rs","current_sha256":original,"required":true}));
        save(&packet);
        assert_eq!(status(&newer)["files"][0]["status"], "outside_read_scope");
        assert_eq!(status(&newer)["all_current_versions_read"], false);
        packet["outside_read_scope"] = json!([]);
        packet["read_scope_covers_change"] = json!(true);
        packet["changed_files"]["files"]
            .as_array_mut()
            .unwrap()
            .pop();
        packet["changed_files"]["files"][0]["review_content"] = json!("binary");
        receipt(&original);
        save(&packet);
        assert_eq!(status(&newer)["files"][0]["status"], "no_reviewable_text");
        assert_eq!(status(&newer)["all_current_versions_read"], false);

        // Manifest comparison succeeded, but command attribution failed. The
        // producer marks unattributed changes as context, with zero required.
        packet["changed_files"] = json!({"source":"execution baseline manifest and recorded writes",
            "total":1,"required":0,"complete":true,"attribution_complete":false,
            "attribution":{"reason":"command_evidence_incomplete"},
            "files":[{"path":"context.rs","required":false,"current_sha256":original}]});
        save(&packet);
        let result = status(&newer);
        assert_eq!(result["attribution_complete"], false);
        assert_eq!(result["packet_complete"], false);
        assert_eq!(result["all_current_versions_read"], false);

        // Legacy records without attribution evidence are also unknown.
        let changed = packet["changed_files"].as_object_mut().unwrap();
        changed.remove("attribution_complete");
        changed.remove("attribution");
        save(&packet);
        assert_eq!(status(&newer)["all_current_versions_read"], false);
    }

    #[test]
    fn review_coverage_pages_keep_historical_limits_and_mandatory_reads_distinct() {
        let db = coverage_db();
        let sha = "a".repeat(64);
        let mut files: Vec<Value> = (0..60)
            .map(|i| {
                json!({"path":format!("history/source-{i:02}.md"),
                "current_sha256":sha,"required":true})
            })
            .collect();
        files.extend([
            json!({"path":"historical/directory","change":"project_mkdir","required":true}),
            json!({"path":"historical/absent.md","change":"project_write","required":true}),
            json!({"path":"historical/unbound.md","change":"project_edit","required":true}),
            json!({"path":"private/history.md","current_sha256":sha,"required":true}),
        ]);
        let mut packet = json!({"read_scope_covers_change":true,"changed_files":{
            "complete":true,"attribution_complete":true,"files":files}});
        let save = |packet: &Value| {
            db.execute("INSERT INTO runtime_events(task_id,type,payload_json) VALUES('t','REVIEW_PACKET',?)",
                [json!({"assignment_ref":"a","packet":packet}).to_string()]).unwrap();
        };
        save(&packet);
        let status = |cursor: Option<&str>| {
            review_coverage_status_tx(
                &db,
                "t",
                "a",
                cursor,
                |path| !path.starts_with("private/"),
                |path| match path {
                    "historical/directory" => Some("directory".into()),
                    "historical/absent.md" => Some("absent".into()),
                    "private/history.md" => panic!("read of a protected path"),
                    _ => Some(sha.clone()),
                },
            )
        };
        let first = status(None).unwrap();
        let first_cursor = first["next_cursor"].as_str().unwrap();
        db.execute("UPDATE runtime_tasks SET revision=2", [])
            .unwrap();
        db.execute("UPDATE runtime_nodes SET revision=2", [])
            .unwrap();
        assert_eq!(
            status(Some(first_cursor)).unwrap_err().code(),
            "invalid_review_coverage_cursor"
        );
        db.execute("UPDATE runtime_tasks SET revision=1", [])
            .unwrap();
        db.execute("UPDATE runtime_nodes SET revision=1", [])
            .unwrap();
        assert!(first["files"]
            .as_array()
            .unwrap()
            .iter()
            .all(|file| file["status"] == "read_required"));
        let mut cursor: Option<String> = None;
        let mut paths = BTreeMap::new();
        let mut redacted = 0;
        loop {
            let page = status(cursor.as_deref()).unwrap();
            assert_eq!(page["all_current_versions_read"], false);
            assert_eq!(page["omitted_files"], Value::Null);
            assert!(page.to_string().len() < 13 * 1024);
            let rows = page["files"].as_array().unwrap();
            assert!(rows.len() <= 16);
            for file in rows {
                assert!(paths
                    .insert(
                        file["path"].as_str().unwrap().to_owned(),
                        file["status"].clone()
                    )
                    .is_none());
            }
            redacted += page["redacted_required"].as_u64().unwrap();
            cursor = page["next_cursor"].as_str().map(str::to_owned);
            if cursor.is_none() {
                break;
            }
        }
        assert_eq!(paths.len(), 63);
        assert_eq!(redacted, 1);
        assert_eq!(paths["historical/directory"], "directory");
        assert_eq!(
            paths["historical/absent.md"],
            "absent_without_packet_version"
        );
        assert_eq!(paths["historical/unbound.md"], "unbound_current_version");
        assert_eq!(
            review_coverage_missing_tx(&db, "t", "a", &json!({"verdict":"APPROVE"}))
                .unwrap()
                .len(),
            61
        );
        packet["changed_files"]["files"][0]["current_sha256"] = json!("b".repeat(64));
        save(&packet);
        assert_eq!(
            status(Some(first_cursor)).unwrap_err().code(),
            "invalid_review_coverage_cursor"
        );
    }

    /// The read tools show a review how much of its required reading is done: the
    /// counters are the missing items an approval would be refused for.
    #[test]
    fn review_progress_counts_required_files_read_and_names_the_next_unread() {
        let db = coverage_db();
        let sha = "a".repeat(64);
        let files: Vec<Value> = (0..7)
            .map(|n| json!({"path":format!("f{n}.rs"),"current_sha256":sha,"required":true}))
            .chain([json!({"path":"context.rs","current_sha256":sha,"required":false})])
            .collect();
        let packet = json!({"read_scope_covers_change":true,"changed_files":{
            "complete":true,"attribution_complete":true,"files":files}});
        db.execute(
            "INSERT INTO runtime_events(task_id,type,payload_json) VALUES('t','REVIEW_PACKET',?)",
            [json!({"assignment_ref":"a","packet":packet}).to_string()],
        )
        .unwrap();
        let progress = || review_coverage_progress_tx(&db, "t", "a").unwrap().unwrap();
        let first = progress();
        assert_eq!(first["required_files"], 7);
        assert_eq!(first["read"], 0);
        assert_eq!(first["unread"], 7);
        assert_eq!(first["next"].as_array().unwrap().len(), 5);
        assert_eq!(first["more_unread"], 2);
        for n in 0..3 {
            db.execute(
                "INSERT INTO runtime_requests VALUES('t','native_file_read','channel',?,?)",
                (
                    format!("file-read:{}", crate::digest(format!("f{n}.rs").as_bytes())),
                    json!({"sha256":sha,"complete":true}).to_string(),
                ),
            )
            .unwrap();
        }
        let later = progress();
        assert_eq!(
            (later["read"].as_u64(), later["unread"].as_u64()),
            (Some(3), Some(4))
        );
        assert!(later["next"][0].as_str().unwrap().starts_with("f3.rs"));
        assert_eq!(later["more_unread"], 0);
        assert!(review_coverage_progress_tx(&db, "t", "no-such-assignment")
            .unwrap()
            .is_none());
    }

    #[test]
    fn env_example_needs_text_even_after_a_complete_property_check() {
        let db = coverage_db();
        let sha = "a".repeat(64);
        let path = "app/.env.example";
        let key = format!("file-read:{}", crate::digest(path.as_bytes()));
        db.execute_batch(
            "INSERT INTO runtime_nodes VALUES('t',1,'_review_0','prior','review','completed','{}');
             INSERT INTO trusted_channels VALUES('t','prior','old','revoked');",
        )
        .unwrap();
        for channel in ["old", "channel"] {
            db.execute(
                "INSERT INTO runtime_requests VALUES('t','native_file_read',?,?,?)",
                (
                    channel,
                    &key,
                    json!({"sha256":sha,"complete":true,"content":"sensitive_properties",
                        "sensitive_properties":true,"metadata_only":true,"values_exposed":false,
                        "properties":[]})
                    .to_string(),
                ),
            )
            .unwrap();
        }
        let event = json!({"assignment_ref":"a","packet":{
            "node_review":{"node":"app"},"read_scope":[path],"read_scope_covers_change":false,
            "outside_read_scope":[path],"changed_files":{"complete":true,"attribution_complete":true,
            "files":[{"path":path,"current_sha256":sha,"required":true,
                      "review_content":"sensitive_properties"},
                     {"path":"app/.env","current_sha256":sha,"required":false,
                      "review_content":"sensitive_properties"}]}}}).to_string();
        db.execute(
            "INSERT INTO runtime_events(task_id,type,payload_json) VALUES('t','REVIEW_PACKET',?)",
            [&event],
        )
        .unwrap();
        let packet = review_packet_of(&db, "t", "a").unwrap().unwrap();
        assert_eq!(packet["read_scope_covers_change"], true);
        assert_eq!(packet["outside_read_scope"], json!([]));
        let files = &packet["changed_files"]["files"];
        assert!(files[0]["review_content"].is_null());
        assert_eq!(files[1]["review_content"], SENSITIVE_PROPERTIES);
        let missing =
            || review_coverage_missing_tx(&db, "t", "a", &json!({"verdict":"APPROVE"})).unwrap();
        assert_eq!(
            missing()[0]["reason"],
            "current complete read is missing or stale"
        );
        db.execute(
            "UPDATE runtime_requests SET result_json=? WHERE actor='channel'",
            [json!({"sha256":sha,"complete":true,"lines":[1]}).to_string()],
        )
        .unwrap();
        assert!(missing().is_empty());
        let raw: String = db
            .query_row("SELECT payload_json FROM runtime_events", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(raw, event);
    }

    #[test]
    fn sensitive_env_requires_hash_bound_property_receipt_without_secret_bytes() {
        let db = coverage_db();
        let sha = "a".repeat(64);
        let packet = json!({"read_scope_covers_change":true,"changed_files":{
            "complete":true,"attribution_complete":true,"files":[{
                "path":".env","current_sha256":sha,"required":true,
                "review_content":"sensitive_properties"}]}});
        db.execute(
            "INSERT INTO runtime_events(task_id,type,payload_json) VALUES('t','REVIEW_PACKET',?)",
            [json!({"assignment_ref":"a","packet":packet}).to_string()],
        )
        .unwrap();
        let packet_before_receipts = packet.to_string();
        let missing =
            review_coverage_missing_tx(&db, "t", "a", &json!({"verdict":"APPROVE"})).unwrap();
        assert_eq!(
            missing[0]["reason"],
            "safe property-only check is missing or stale"
        );

        let safe = json!({"path":".env","sha256":sha,"complete":true,
            "content":"sensitive_properties","sensitive_properties":true,
            "values_exposed":false,"property_check_complete":true,
            "properties":[{"name":"API_KEY","present":true}]});
        db.execute(
            "INSERT INTO runtime_requests VALUES('t','native_file_read','channel',?,?)",
            (
                "file-read:".to_owned() + &crate::digest(b".env"),
                safe.to_string(),
            ),
        )
        .unwrap();
        assert!(
            review_coverage_missing_tx(&db, "t", "a", &json!({"verdict":"APPROVE"}))
                .unwrap()
                .is_empty()
        );
        let limits = review_change_set_limits_tx(&db, "t", "a").unwrap();
        assert_eq!(limits[0]["outcome"], "unverified");
        assert!(limits[0]["blocker"]
            .as_str()
            .unwrap()
            .contains("Secret values"));
        let mut missing_flag = safe.clone();
        missing_flag
            .as_object_mut()
            .unwrap()
            .remove("values_exposed");
        db.execute(
            "UPDATE runtime_requests SET result_json=? WHERE task_id='t'",
            [missing_flag.to_string()],
        )
        .unwrap();
        assert!(
            !review_coverage_missing_tx(&db, "t", "a", &json!({"verdict":"APPROVE"}))
                .unwrap()
                .is_empty()
        );
        // A no-name metadata receipt is a liveness path: it records only the
        // unchanged file's identity/type, so it must not make up a required key
        // or request that the owner move/clean the credential file.
        let no_name = json!({"path":".env","sha256":sha,"complete":true,
            "content":"sensitive_properties","sensitive_properties":true,
            "metadata_only":true,"file_kind":"text","values_exposed":false,
            "property_check_complete":false,"properties":[],
            "limitations":["multiline_values_not_verified"]});
        db.execute(
            "UPDATE runtime_requests SET result_json=? WHERE task_id='t'",
            [no_name.to_string()],
        )
        .unwrap();
        assert!(
            review_coverage_missing_tx(&db, "t", "a", &json!({"verdict":"APPROVE"}))
                .unwrap()
                .is_empty()
        );
        let limits = review_change_set_limits_tx(&db, "t", "a").unwrap();
        assert!(limits
            .iter()
            .any(|limit| limit["name"] == "Credential values were not reviewed"));
        let packet_after_receipts = review_packet_of(&db, "t", "a").unwrap().unwrap();
        assert_eq!(packet_after_receipts.to_string(), packet_before_receipts);
        // Reassignment to the next review stage keeps the same hash-bound
        // receipt semantics; it neither re-reads nor mutates the credential.
        db.execute(
            "INSERT INTO trusted_channels(task_id,assignment_id,channel_id,revoked_at) VALUES('t','a2','channel2',NULL)",
            [],
        )
        .unwrap();
        db.execute(
            "INSERT INTO runtime_events(task_id,type,payload_json) VALUES('t','REVIEW_PACKET',?)",
            [json!({"assignment_ref":"a2","packet":packet}).to_string()],
        )
        .unwrap();
        db.execute(
            "INSERT INTO runtime_requests VALUES('t','native_file_read','channel2',?,?)",
            (
                "file-read:".to_owned() + &crate::digest(b".env"),
                no_name.to_string(),
            ),
        )
        .unwrap();
        assert!(
            review_coverage_missing_tx(&db, "t", "a2", &json!({"verdict":"APPROVE"}))
                .unwrap()
                .is_empty()
        );
        let raw: String = db
            .query_row(
                "SELECT result_json FROM runtime_requests WHERE task_id='t'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(!raw.contains("super-secret"));
    }
}
/// Every missing item of `review_coverage_missing_tx`, each with the
/// `(path, current_sha256)` it names when it is a listed file.
fn coverage_gaps(
    db: &rusqlite::Connection,
    task: &str,
    assignment: &str,
    result: &Value,
) -> CoreResult<Vec<CoverageGap>> {
    let Some(packet) = review_packet_of(db, task, assignment)? else {
        return Ok(Vec::new());
    };
    let incomplete = result["verdict"]
        .as_str()
        .is_some_and(|v| v.eq_ignore_ascii_case("INCOMPLETE"));
    let blocked = super::review::blocked_items(result);
    let changed = &packet["changed_files"];
    let sha_of = |path: &str| {
        changed["files"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|f| f["path"] == path)
            .and_then(|f| f["current_sha256"].as_str())
            .map(|sha| (path.to_owned(), sha.to_owned()))
    };
    let mut missing = Vec::new();
    if !incomplete {
        if packet["read_scope_covers_change"] != true {
            for path in packet["outside_read_scope"]
                .as_array()
                .into_iter()
                .flatten()
            {
                missing.push((
                    json!({"path":path,"reason":"outside reviewer read scope"}),
                    path.as_str().and_then(sha_of),
                ));
            }
        }
    }
    let channel = review_channel(db, task, assignment)?;
    let outside: BTreeSet<&str> = packet["outside_read_scope"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    if let Some(files) = changed["files"].as_array() {
        for file in files {
            let Some(path) = file["path"].as_str() else {
                continue;
            };
            // Deletions are proven by the complete baseline/current manifest;
            // there are no current bytes for project_read to inspect.
            // Only current regular-file bytes the host hashed can be read and bound:
            // a directory or an unobservable entry has no `current_sha256`.
            if file["change"] == "deleted"
                || !file["current_sha256"].is_string()
                || file["required"] == false
                || blocked.contains(path)
            {
                continue;
            }
            if incomplete && outside.contains(path) {
                continue;
            }
            match file_coverage(db, task, assignment, channel.as_deref(), file)? {
                FileCoverage::Covered | FileCoverage::NoText => {}
                FileCoverage::Missing(reason) => missing.push((
                    json!({"path":path,"reason":reason}),
                    file["current_sha256"]
                        .as_str()
                        .map(|sha| (path.to_owned(), sha.to_owned())),
                )),
            }
        }
    }
    Ok(missing)
}
/// The review assignment's current channel, whose reads count as its coverage.
fn review_channel(
    db: &rusqlite::Connection,
    task: &str,
    assignment: &str,
) -> CoreResult<Option<String>> {
    Ok(db
        .query_row(
            "SELECT channel_id FROM trusted_channels WHERE task_id=? AND assignment_id=?
             AND revoked_at IS NULL ORDER BY rowid DESC LIMIT 1",
            (task, assignment),
            |r| r.get(0),
        )
        .optional()?)
}
/// Whether a review covered one listed changed file with current bytes.
enum FileCoverage {
    Covered,
    /// Text the review can still read; the reason names what is missing.
    Missing(&'static str),
    /// Current bytes with no reviewable text (binary, an image the review did not
    /// read directly, opaque encoded or minified content): never a missing item; an approval
    /// discloses it as an `unverified` limit (`review_change_set_limits_tx`).
    NoText,
}
/// Content kinds the host marks as having no reviewable text (`review_content`).
/// `bulk` is text too large to require a complete read: generated data or a file
/// whose required lines span more than about eight `project_read` pages.
const NO_TEXT: [&str; 4] = ["binary", "image", "opaque", "bulk"];
/// Credential/configuration files are reviewed through a property-only receipt.
/// Their bytes must never be treated as review coverage: the reviewer may learn
/// which named properties exist, but not their values.
const SENSITIVE_PROPERTIES: &str = "sensitive_properties";

/// A complete property check never proves that the reviewer read the text,
/// even if an older packet classified the same bytes as sensitive.
pub fn property_only_receipt(read: &Value) -> bool {
    read["metadata_only"] == true
        || read["sensitive_properties"] == true
        || read["content"] == SENSITIVE_PROPERTIES
}

fn file_coverage(
    db: &rusqlite::Connection,
    task: &str,
    assignment: &str,
    channel: Option<&str>,
    file: &Value,
) -> CoreResult<FileCoverage> {
    let no_text = file["review_content"]
        .as_str()
        .is_some_and(|k| NO_TEXT.contains(&k));
    let sensitive = file["review_content"] == SENSITIVE_PROPERTIES;
    // Bytes an earlier completed review of this task already read in full are
    // not read again: a later round reviews only what changed since.
    if let (Some(path), Some(sha)) = (file["path"].as_str(), file["current_sha256"].as_str()) {
        // A file the previous review flagged in a finding is read again (`previous_finding`).
        if !sensitive
            && file["previous_finding"] != true
            && file["dependency_changed"] != true
            && reviewed_before(db, task, assignment, path, sha, None)?
        {
            return Ok(FileCoverage::Covered);
        }
    }
    let Some(channel) = channel else {
        return Ok(if no_text {
            FileCoverage::NoText
        } else {
            FileCoverage::Missing("review channel unavailable")
        });
    };
    let path = file["path"].as_str().unwrap_or("");
    let key = format!("file-read:{}", crate::digest(path.as_bytes()));
    let read: Option<Value> = db
        .query_row(
            "SELECT result_json FROM runtime_requests WHERE task_id=? AND request_key=?
             AND actor=? AND operation='native_file_read'",
            (task, key, channel),
            |r| r.get::<_, String>(0),
        )
        .optional()?
        .and_then(|s| serde_json::from_str(&s).ok())
        .filter(|v: &Value| v["sha256"] == file["current_sha256"]);
    let Some(read) = read else {
        return Ok(if sensitive {
            FileCoverage::Missing("safe property-only check is missing or stale")
        } else if no_text {
            FileCoverage::NoText
        } else {
            FileCoverage::Missing("current complete read is missing or stale")
        });
    };
    if sensitive {
        // A normal project_read receipt is intentionally insufficient. Only a
        // runtime-produced, hash-bound property check can cover a credential
        // file, and it must explicitly say that no content was returned.
        return Ok(
            if read["sensitive_properties"] == true
                && read["complete"] == true
                && read["content"] == SENSITIVE_PROPERTIES
                && read["values_exposed"] == false
                && (read["property_check_complete"] == true || read["metadata_only"] == true)
                && read["properties"].is_array()
            {
                FileCoverage::Covered
            } else {
                FileCoverage::Missing("safe property-only check is missing or stale")
            },
        );
    }
    if property_only_receipt(&read) {
        return Ok(if no_text {
            FileCoverage::NoText
        } else {
            FileCoverage::Missing("current complete read is missing or stale")
        });
    }
    // A read of these exact bytes that found no text proves there is nothing to
    // read as text.
    if read["content"] == "binary" {
        return Ok(FileCoverage::NoText);
    }
    if read["complete"] == true || review_lines_read(&file["review_lines"], &read["lines"]) {
        return Ok(FileCoverage::Covered);
    }
    Ok(if no_text {
        FileCoverage::NoText
    } else {
        FileCoverage::Missing("current complete read is missing or stale")
    })
}
/// Whether an earlier completed review of `task` (not `assignment` itself) read
/// `path` at exactly `sha256` completely, or read every line of its own packet's
/// `review_lines` for that file. Its reviewer saw these exact bytes, so a later
/// review round need not read them again; any change produces new bytes and needs
/// a fresh read.
pub(super) fn reviewed_before(
    db: &rusqlite::Connection,
    task: &str,
    assignment: &str,
    path: &str,
    sha256: &str,
    only_assignment: Option<&str>,
) -> CoreResult<bool> {
    let key = format!("file-read:{}", crate::digest(path.as_bytes()));
    // Reads of a review assignment the runtime replaced after it was lost (a service
    // restart, a lost worker): its node row now belongs to the replacement, so only
    // the retry event names it. Only review-stage nodes count; the read is bound to
    // the exact bytes, like any other.
    let replaced = if only_assignment.is_none() {
        db.prepare(
            "SELECT json_extract(e.payload_json,'$.previous_assignment'), r.result_json
             FROM runtime_events e
             JOIN runtime_nodes n ON n.task_id=e.task_id AND n.stage='review'
               AND n.node_id=json_extract(e.payload_json,'$.node')
               AND n.revision=json_extract(e.payload_json,'$.revision')
             JOIN trusted_channels c ON c.task_id=e.task_id
               AND c.assignment_id=json_extract(e.payload_json,'$.previous_assignment')
             JOIN runtime_requests r ON r.task_id=e.task_id AND r.actor=c.channel_id
               AND r.request_key=? AND r.operation='native_file_read'
             WHERE e.task_id=? AND e.type='ASSIGNMENT_RETRIED'
               AND json_extract(e.payload_json,'$.previous_assignment')<>?",
        )?
        .query_map((&key, task, assignment), |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })?
        .collect::<Result<Vec<_>, _>>()?
    } else {
        Vec::new()
    };
    let reads = db
        .prepare(
            "SELECT n.assignment_ref, r.result_json FROM runtime_nodes n
             JOIN trusted_channels c ON c.task_id=n.task_id AND c.assignment_id=n.assignment_ref
             JOIN runtime_requests r ON r.task_id=n.task_id AND r.actor=c.channel_id
               AND r.request_key=? AND r.operation='native_file_read'
             WHERE n.task_id=? AND n.status='completed'
               AND (n.stage='review' OR (n.stage='outcome_review'
                    AND substr(n.node_id,1,13)='_node_review_'
                    AND json_extract(n.result_json,'$.verdict')='APPROVE'))
               AND n.assignment_ref IS NOT NULL AND n.assignment_ref<>?
               AND (?4 IS NULL OR n.assignment_ref=?4)",
        )?
        .query_map((&key, task, assignment, only_assignment), |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    for (earlier, raw) in reads.into_iter().chain(replaced) {
        let Ok(read) = serde_json::from_str::<Value>(&raw) else {
            continue;
        };
        if read["sha256"] != sha256 || read["content"] == "binary" || property_only_receipt(&read) {
            continue;
        }
        if read["complete"] == true {
            return Ok(true);
        }
        let ranges = review_packet_of(db, task, &earlier)?
            .and_then(|p| {
                p["changed_files"]["files"]
                    .as_array()?
                    .iter()
                    .find(|f| f["path"] == path && f["current_sha256"] == sha256)
                    .map(|f| f["review_lines"].clone())
            })
            .unwrap_or(Value::Null);
        if review_lines_read(&ranges, &read["lines"]) {
            return Ok(true);
        }
    }
    Ok(false)
}
/// Compare the producer's reviewed output, even when a different branch
/// performed the repair. A changed input reopens review of its consumers,
/// never execution of their commands or publication of their results.
fn changed_review_inputs(
    db: &Connection,
    task: &str,
    previous: &Value,
    packet: &Value,
) -> CoreResult<BTreeMap<String, BTreeSet<String>>> {
    let Some(revision) = packet["previous_review"]["revision"].as_i64() else {
        return Ok(BTreeMap::new());
    };
    let prior = previous["changed_files"]["files"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|file| Some((file["path"].as_str()?, file)))
        .collect::<BTreeMap<_, _>>();
    let mut pending = Vec::new();
    for file in packet["changed_files"]["files"]
        .as_array()
        .into_iter()
        .flatten()
    {
        let Some((path, old)) = file["path"]
            .as_str()
            .and_then(|p| Some((p, *prior.get(p)?)))
        else {
            continue;
        };
        if !old["current_sha256"].is_string()
            || old["current_sha256"] == file["current_sha256"]
            || (!file["current_sha256"].is_string() && file["change"] != "deleted")
        {
            continue;
        }
        for author in old["by"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
        {
            pending.push((author.to_owned(), path.to_owned()));
        }
    }
    let mut affected = BTreeMap::<String, BTreeSet<String>>::new();
    if pending.is_empty() {
        return Ok(affected);
    }
    let mut children = BTreeMap::<String, Vec<String>>::new();
    let mut stmt = db.prepare(
        "SELECT dep.value,n.node_id FROM runtime_nodes n JOIN runtime_tasks t USING(task_id)
         JOIN json_each(n.dependencies_json) dep
         WHERE n.task_id=? AND n.revision=t.revision AND n.revision=? AND n.stage='execution'
           AND substr(n.node_id,1,1)!='_' AND n.status='completed'",
    )?;
    let mut rows = stmt.query((task, revision))?;
    while let Some(row) = rows.next()? {
        children.entry(row.get(0)?).or_default().push(row.get(1)?);
    }
    while let Some((producer, path)) = pending.pop() {
        for child in children.get(&producer).into_iter().flatten() {
            if affected
                .entry(child.clone())
                .or_default()
                .insert(path.clone())
            {
                pending.push((child.clone(), path.clone()));
            }
        }
    }
    Ok(affected)
}

#[test]
fn repaired_inputs_reopen_only_dependent_reviews() -> CoreResult<()> {
    let db = Connection::open_in_memory()?;
    db.execute_batch(
        r#"CREATE TABLE runtime_tasks(task_id,revision);
           INSERT INTO runtime_tasks VALUES ('t',1);
           CREATE TABLE runtime_nodes(task_id,revision,node_id,dependencies_json,stage,status);
           INSERT INTO runtime_nodes VALUES
             ('t',1,'A','[]','execution','completed'),
             ('t',1,'B','["A"]','execution','completed'),
             ('t',1,'C','["A"]','execution','completed'),
             ('t',1,'D','["B"]','execution','completed');"#,
    )?;
    let previous = json!({"previous_review":{"revision":1},"changed_files":{"files":[
        {"path":"api","by":["A"],"current_sha256":"a".repeat(64)},
        {"path":"impl","by":["B"],"current_sha256":"b".repeat(64)}
    ]}});
    let mut packet = previous.clone();
    assert!(changed_review_inputs(&db, "t", &previous, &packet)?.is_empty());
    packet["changed_files"]["files"][1]["current_sha256"] = json!("c".repeat(64));
    assert_eq!(
        json!(changed_review_inputs(&db, "t", &previous, &packet)?),
        json!({"D":["impl"]})
    );
    packet["changed_files"]["files"][0]["current_sha256"] = json!("d".repeat(64));
    assert_eq!(
        json!(changed_review_inputs(&db, "t", &previous, &packet)?),
        json!({"B":["api"],"C":["api"],"D":["api","impl"]})
    );
    Ok(())
}

/// Marks each listed changed file an earlier completed review of this task
/// already read at its current bytes (`reviewed_before`), so the reviewer of
/// `assignment` reads only what changed since the last review round.
pub fn mark_reviewed_before(
    db: &rusqlite::Connection,
    task: &str,
    assignment: &str,
    packet: &mut Value,
) -> CoreResult<()> {
    let previous_assignment = packet["previous_review"]["assignment_ref"]
        .as_str()
        .map(str::to_owned);
    let previous_packet = previous_assignment
        .as_deref()
        .map(|prior| review_packet_of(db, task, prior))
        .transpose()?
        .flatten();
    let affected = changed_review_inputs(
        db,
        task,
        previous_packet.as_ref().unwrap_or(&Value::Null),
        packet,
    )?;
    let refresh_reports =
        !affected.is_empty() || packet["previous_review"]["changed_inputs"].is_object();
    if let Some(previous) = packet["previous_review"].as_object_mut() {
        previous.remove("changed_inputs");
        if !affected.is_empty() {
            previous.insert("changed_inputs".into(), json!(affected));
        }
    }
    if refresh_reports {
        let review: Option<String> = db.query_row(
            "SELECT n.node_id FROM runtime_nodes n JOIN runtime_tasks t USING(task_id)
             WHERE n.task_id=? AND n.revision=t.revision AND n.assignment_ref=? AND n.stage='review'",
            (task,assignment), |r| r.get(0),
        ).optional()?;
        if let Some(review) = review {
            let split = crate::assignment_brief::review_reports_for_inputs(
                db,
                task,
                &review,
                &packet["previous_review"]["changed_inputs"],
            )?;
            packet["predecessor_reports"] = split["required"].clone();
            packet["optional_reports"] = split["optional"].clone();
            if let Some(object) = packet.as_object_mut() {
                object.remove("optional_reports_more");
                object.remove("unavailable_reports");
            }
            if let Some(more) = split.get("optional_more") {
                packet["optional_reports_more"] = more.clone();
            }
            if split["unavailable"]
                .as_array()
                .is_some_and(|items| !items.is_empty())
            {
                packet["unavailable_reports"] = split["unavailable"].clone();
            }
        }
    }
    let previous_files: BTreeMap<_, _> = previous_packet
        .iter()
        .flat_map(|prior| {
            prior["changed_files"]["files"]
                .as_array()
                .into_iter()
                .flatten()
        })
        .filter_map(|file| Some((file["path"].as_str()?, file["current_sha256"].as_str()?)))
        .collect();
    let flagged: BTreeSet<String> = packet["previous_review"]["findings"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|finding| finding["files"].as_array().into_iter().flatten())
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect();
    let mut invalidated_reads = Vec::new();
    let mut marked = 0usize;
    let mut needs_read = 0usize;
    let mut unbound_required = 0usize;
    let outside: BTreeSet<String> = packet["outside_read_scope"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect();
    if let Some(files) = packet["changed_files"]["files"].as_array_mut() {
        for file in files {
            let dependency_changed = file["by"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .any(|node| affected.contains_key(node));
            if let Some(entry) = file.as_object_mut() {
                entry.remove("dependency_changed");
                if dependency_changed {
                    entry.insert("dependency_changed".into(), json!(true));
                }
            }
            let (Some(path), Some(sha)) = (file["path"].as_str(), file["current_sha256"].as_str())
            else {
                if file["required"] != false && file["change"] != "deleted" {
                    unbound_required += 1;
                }
                continue;
            };
            // The previous review's findings name problems: those files are read
            // again after the repair even at unchanged bytes.
            let flagged_by_previous = flagged.contains(path);
            // Property checks require this channel's receipt even at unchanged bytes.
            let seen = !flagged_by_previous
                && !dependency_changed
                && file["review_content"] != SENSITIVE_PROPERTIES
                && reviewed_before(db, task, assignment, path, sha, None)?;
            let prior_sha = previous_files
                .get(path)
                .copied()
                .filter(|prior| *prior != sha);
            if let Some(prior_sha) = prior_sha.filter(|_| file["required"] == true) {
                if reviewed_before(
                    db,
                    task,
                    assignment,
                    path,
                    prior_sha,
                    previous_assignment.as_deref(),
                )? {
                    invalidated_reads.push(json!({
                        "path":path,"previous_sha256":prior_sha,"current_sha256":sha,
                        "previous_read_key":format!("file-read:{}", crate::digest(path.as_bytes()))
                    }));
                }
            }
            if seen {
                marked += 1;
                file["reviewed_before"] = json!(true);
            } else if let Some(entry) = file.as_object_mut() {
                entry.remove("reviewed_before");
                if entry.get("required") != Some(&Value::Bool(false))
                    && !entry
                        .get("path")
                        .and_then(Value::as_str)
                        .is_some_and(|path| outside.contains(path))
                    && entry.get("change").and_then(Value::as_str) != Some("deleted")
                    && !entry
                        .get("review_content")
                        .and_then(Value::as_str)
                        .is_some_and(|kind| NO_TEXT.contains(&kind))
                {
                    needs_read += 1;
                }
            }
            if flagged_by_previous {
                file["previous_finding"] = json!(true);
            } else if let Some(entry) = file.as_object_mut() {
                entry.remove("previous_finding");
            }
        }
    }
    if !invalidated_reads.is_empty() {
        packet["previous_review"]["redo"] = json!({
            "reason":"reviewed_file_bytes_changed",
            "invalidated_reads":invalidated_reads
        });
    }
    if marked > 0 {
        packet["changed_files"]["reviewed_before_guidance"] = json!(
            "Skip reviewed_before files at the same bytes. Earlier review coverage still applies. Use live coverage for outstanding reads."
        );
    } else if let Some(changed) = packet["changed_files"].as_object_mut() {
        changed.remove("reviewed_before_guidance");
    }
    if packet["changed_files"]["files"].is_array() {
        packet["changed_files"]["coverage_at_brief"] = json!({
            "listed_reads_remaining":needs_read,
            "listed_required_without_current_version":unbound_required,
            "guidance":REVIEW_READ_GUIDANCE
        });
    }
    super::review::rereview::annotate(db, task, assignment, packet)
}
/// Whether a read of the current bytes covered every line of the packet's
/// `review_lines` ranges (the lines that differ from HEAD, with context). A file
/// without such ranges is never covered this way: it needs a complete read.
fn review_lines_read(ranges: &Value, lines: &Value) -> bool {
    let (Some(ranges), Some(lines)) = (ranges.as_array(), lines.as_array()) else {
        return false;
    };
    let read: BTreeSet<u64> = lines.iter().filter_map(Value::as_u64).collect();
    !ranges.is_empty()
        && ranges
            .iter()
            .all(|range| match (range[0].as_u64(), range[1].as_u64()) {
                (Some(start), Some(end)) if start >= 1 && start <= end => {
                    (start..=end).all(|n| read.contains(&n))
                }
                _ => false,
            })
}
/// Apply current read requirements to a copy of a retained packet. Preserve
/// the original journal event, its file hashes and its assignment scope.
pub fn apply_review_read_policy(packet: &mut Value) {
    let Some(files) = packet
        .get_mut("changed_files")
        .and_then(|changed| changed.get_mut("files"))
        .and_then(Value::as_array_mut)
    else {
        return;
    };
    let mut templates = BTreeSet::new();
    for file in files {
        if file["review_content"] == SENSITIVE_PROPERTIES {
            if let Some(path) = file["path"]
                .as_str()
                .filter(|p| crate::access::review_template(p))
            {
                templates.insert(path.to_owned());
                file.as_object_mut().unwrap().remove("review_content");
            }
        }
    }
    if templates.is_empty() {
        return;
    }
    let changed = &mut packet["changed_files"];
    let guidance = changed["review_content_guidance"]
        .as_str()
        .unwrap_or_default();
    changed["review_content_guidance"] = json!(format!(
        "Read .env.example as ordinary text. Property checks apply only to files marked sensitive_properties. {guidance}"
    ));
    // Older node and outcome packets excluded credential paths even when
    // the assignment explicitly listed them. Never extend the scope itself.
    if packet["node_review"].is_object() || packet["outcome_review"].is_object() {
        templates.retain(|path| {
            packet["read_scope"].as_array().is_some_and(|scope| {
                scope
                    .iter()
                    .any(|entry| entry.as_str() == Some(path.as_str()))
            })
        });
        if let Some(outside) = packet
            .get_mut("outside_read_scope")
            .and_then(Value::as_array_mut)
        {
            let before = outside.len();
            outside.retain(|path| !path.as_str().is_some_and(|p| templates.contains(p)));
            if before > 0 && outside.is_empty() {
                packet["read_scope_covers_change"] = json!(true);
            }
        }
    }
}

/// The latest review packet with the current project read policy applied.
pub fn review_packet_of(
    db: &rusqlite::Connection,
    task: &str,
    assignment: &str,
) -> CoreResult<Option<Value>> {
    let mut packet = review_packet_at(db, task, assignment, i64::MAX)?;
    if let Some(packet) = &mut packet {
        apply_review_read_policy(packet);
    }
    Ok(packet)
}

fn review_packet_at(
    db: &rusqlite::Connection,
    task: &str,
    assignment: &str,
    event: i64,
) -> CoreResult<Option<Value>> {
    let raw: Option<String> = db
        .query_row(
            "SELECT payload_json FROM runtime_events WHERE task_id=? AND type='REVIEW_PACKET'
             AND json_extract(payload_json,'$.assignment_ref')=? AND id<=? ORDER BY id DESC LIMIT 1",
            (task, assignment, event),
            |r| r.get(0),
        )
        .optional()?;
    let Some(raw) = raw else {
        return Ok(None);
    };
    let mut event: Value = serde_json::from_str(&raw)?;
    Ok(Some(event["packet"].take()))
}
/// What an approving review could not cover because the host could not list it,
/// from its review packet, and the listed changed files whose current bytes have no
/// reviewable text (`FileCoverage::NoText`): each is an `unverified` check (never a
/// pass) that the final result must disclose, so the owner is told to inspect them.
/// Empty when the packet listed every changed file and each one is text or was
/// read completely.
pub fn review_change_set_limits_tx(
    db: &rusqlite::Connection,
    task: &str,
    assignment: &str,
) -> CoreResult<Vec<Value>> {
    let Some(packet) = review_packet_of(db, task, assignment)? else {
        return Ok(Vec::new());
    };
    let changed = &packet["changed_files"];
    let mut limits = Vec::new();
    let sensitive: Vec<String> = changed["files"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|file| {
            file["required"] != false
                && file["change"] != "deleted"
                && file["review_content"] == SENSITIVE_PROPERTIES
        })
        .filter_map(|file| file["path"].as_str())
        .map(str::to_owned)
        .collect();
    if !sensitive.is_empty() {
        limits.push(json!({"name":"Credential values were not reviewed","outcome":"unverified",
            "blocker":"Review of these files is limited to file metadata and explicitly requested properties. Secret values remain unverified, including quoted or multiline contents and any property not explicitly requested.",
            "paths":sensitive,"source":"runtime"}));
    }
    // With complete attribution the task's own command changes are listed even
    // without a baseline comparison, and an unlisted file outside them is another
    // actor's change: neither is a limit of this review.
    let attributed = changed["attribution_complete"] == true;
    if let Some(count) = changed["unresolved_observations"]
        .as_u64()
        .filter(|n| *n > 0)
    {
        limits.push(json!({"name":"Unattributed shared checkout changes","outcome":"unverified",
            "blocker":format!("{count} shared checkout paths observed outside this task's assignment scopes could not be attributed and were excluded from review of its own writes."),
            "source":"runtime"}));
    }
    if changed["complete"] != true
        && !attributed
        && changed["attribution"]["reason"] != "outside_assignment_scope"
    {
        limits.push(json!({"name":"Changes outside the recorded writes","outcome":"unverified",
            "blocker":"Changes made by commands outside the recorded writes could not be listed; inspect the folder.",
            "source":"runtime"}));
    }
    // A packet with an incomplete record still requires only the task's own changes;
    // its unattributed files were listed as context (the packet's `attribution.note`
    // says so), and only required files beyond the list are a limit.
    let incomplete = changed["attribution"]["reason"].is_string();
    let beyond = if attributed || incomplete {
        &changed["more"]["required"]
    } else {
        &changed["more"]["count"]
    };
    if let Some(more) = beyond.as_i64().filter(|n| *n > 0) {
        let mut limit = json!({"name":BEYOND_LIST_LIMIT,"outcome":"unverified",
            "blocker":format!("{more} changed files beyond the review list were not read individually by the reviewer; inspect the folders named in the review packet."),
            "source":"runtime"});
        // Only files the task is known to own are a required-coverage gap; a count of
        // unattributed changes is context and stays a disclosed limit.
        if attributed || incomplete {
            limit[REQUIRED_GAP] = json!(more);
        }
        limits.push(limit);
    }
    {
        // Unread after this assignment's own refusals, or settled for these exact
        // bytes by the review lineage (earlier assignments and revisions included).
        let settled = settled_unread_tx(db, task)?;
        let gaps = coverage_gaps(db, task, assignment, &json!({}))?;
        let own = coverage_settled(db, task, assignment, &gaps)?;
        let unread: Vec<String> = gaps
            .into_iter()
            .filter(|(_, sha)| own || sha.as_ref().is_some_and(|key| settled.contains(key)))
            .filter_map(|(m, _)| m["path"].as_str().map(str::to_owned))
            .collect();
        if !unread.is_empty() {
            let shown = unread
                .iter()
                .take(10)
                .cloned()
                .collect::<Vec<_>>()
                .join(", ");
            let more = unread.len().saturating_sub(10);
            limits.push(json!({"name":UNREAD_LIMIT,"outcome":"unverified",
                "blocker":format!("{} changed files were still unread after repeated coverage refusals (in this review or an earlier review of the same bytes) and are not reviewed: {shown}{}; inspect them directly.",
                    unread.len(), if more > 0 { format!(" and {more} more") } else { String::new() }),
                REQUIRED_GAP:unread.len(),
                "paths":unread.iter().take(50).collect::<Vec<_>>(),"source":"runtime"}));
        }
    }
    let channel = review_channel(db, task, assignment)?;
    let mut unreviewable = Vec::new();
    let mut bulk = Vec::new();
    for file in changed["files"].as_array().into_iter().flatten() {
        if file["change"] == "deleted"
            || !file["current_sha256"].is_string()
            || file["required"] == false
        {
            continue;
        }
        if let FileCoverage::NoText = file_coverage(db, task, assignment, channel.as_deref(), file)?
        {
            let path = file["path"].as_str().map(str::to_owned);
            if file["review_content"] == "bulk" {
                bulk.extend(path);
            } else {
                unreviewable.extend(path);
            }
        }
    }
    if !bulk.is_empty() {
        let shown = bulk.iter().take(10).cloned().collect::<Vec<_>>().join(", ");
        let more = bulk.len().saturating_sub(10);
        limits.push(json!({"name":"Changed files too large to require a complete read","outcome":"unverified",
            "blocker":format!("{} changed files are generated data or longer than about eight project_read pages, so the review did not have to read them completely, and they were not reviewed in full: {shown}{}; inspect them directly.",
                bulk.len(), if more > 0 { format!(" and {more} more") } else { String::new() }),
            "paths":bulk.iter().take(50).collect::<Vec<_>>(),"source":"runtime"}));
    }
    if !unreviewable.is_empty() {
        let shown = unreviewable
            .iter()
            .take(10)
            .cloned()
            .collect::<Vec<_>>()
            .join(", ");
        let more = unreviewable.len().saturating_sub(10);
        limits.push(json!({"name":"Changed files without reviewable text","outcome":"unverified",
            "blocker":format!("{} changed files have no reviewable text (binary, an image the reviewer did not read directly, or encoded/minified content) and were not reviewed as text: {shown}{}; inspect them directly.",
                unreviewable.len(), if more > 0 { format!(" and {more} more") } else { String::new() }),
            "paths":unreviewable.iter().take(50).collect::<Vec<_>>(),"source":"runtime"}));
    }
    Ok(limits)
}
/// Names of the runtime limits an approval carries for changed files it did not
/// cover, and the field marking a limit that is a gap in *required* coverage (the
/// number of required files it names). An approval with such a limit is never
/// recorded as approved (`partial_coverage_tx`).
const UNREAD_LIMIT: &str = "Changed files the reviewer did not read";
const BEYOND_LIST_LIMIT: &str = "Changed files beyond the review list";
const REQUIRED_GAP: &str = "required_files";
/// How many times a review result may be refused for unread required files before
/// the runtime stops refusing it (owner store 2026-11-21: one review was refused
/// five times for 32 small generated SVG files and the task waited on the owner). A
/// refusal is a chance to read, never a loop. An approval that still leaves required
/// files unread is then recorded as INCOMPLETE. The next coverage page must
/// reduce the remaining gap or the coordinator chooses the next approach.
const COVERAGE_REFUSALS: i64 = 2;
/// Turns an approval whose review left required changed files uncovered into an
/// INCOMPLETE review that names them. Only runtime-measured coverage gaps
/// qualify for pagination. The reviewer's own verdict stays on the result as
/// `reviewer_verdict`. Returns whether the result was converted.
fn partial_coverage_tx(result: &mut Value, limits: &[Value]) -> bool {
    let gaps: Vec<&Value> = limits
        .iter()
        .filter(|l| l[REQUIRED_GAP].as_u64().is_some_and(|n| n > 0))
        .collect();
    if gaps.is_empty() {
        return false;
    }
    let not_covered: Vec<Value> = gaps
        .iter()
        .map(|gap| {
            let (item, reason) = if gap["name"] == UNREAD_LIMIT {
                let paths: Vec<&str> = gap["paths"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
                let shown = paths.iter().take(10).copied().collect::<Vec<_>>().join(", ");
                let count = gap[REQUIRED_GAP].as_u64().unwrap_or(0);
                let more = (count as usize).saturating_sub(paths.iter().take(10).count());
                (
                    "Required changed files the review did not read".to_owned(),
                    format!("{count} required changed files were still unread after repeated coverage refusals: {shown}{}",
                        if more > 0 { format!(" and {more} more") } else { String::new() }),
                )
            } else {
                (
                    "Required changed files beyond the review list".to_owned(),
                    format!("{} required changed files were not in the review's individual file list, so the review could not read them",
                        gap[REQUIRED_GAP].as_u64().unwrap_or(0)),
                )
            };
            // The number of required files the gap names lets the runtime review
            // them in further coverage slices (`review::coverage_chunk_tx`).
            json!({"item":item,"blocker":"tool_unavailable","reason":reason,
                REQUIRED_GAP:gap[REQUIRED_GAP].as_u64().unwrap_or(0)})
        })
        .collect();
    result["reviewer_verdict"] = result["verdict"].take();
    result["verdict"] = json!("INCOMPLETE");
    result["review_partial_coverage"] = json!(true);
    result["not_covered"] = json!(not_covered);
    true
}
/// Whether `assignment` is the follow-up review slice of an earlier review of this
/// task (`REVIEW_RERUN`): its required files are not excused by earlier refusals.
fn followup_slice(db: &rusqlite::Connection, task: &str, assignment: &str) -> CoreResult<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM runtime_events e JOIN runtime_nodes n
           ON n.task_id=e.task_id AND n.node_id=json_extract(e.payload_json,'$.rerun')
           WHERE e.task_id=? AND e.type='REVIEW_RERUN' AND n.assignment_ref=?)",
        (task, assignment),
        |r| r.get(0),
    )?)
}
// A rebound packet can replace bytes after both refusal opportunities were spent.
// Let this same reviewer finish the changed files before opening another slice.
// Unchanged gaps retain their budget, and repeated churn gets at most one extra pair.
fn coverage_settled(
    db: &rusqlite::Connection,
    task: &str,
    assignment: &str,
    gaps: &[CoverageGap],
) -> CoreResult<bool> {
    if gaps.is_empty() {
        return Ok(false);
    }
    let cap = COVERAGE_REFUSALS * 2;
    let refused = db
        .prepare(
            "SELECT id FROM runtime_events WHERE task_id=? AND type='WORKER_RESULT_REFUSED'
           AND json_extract(payload_json,'$.assignment_ref')=?
           AND json_extract(payload_json,'$.code')='review_file_coverage_required'
           ORDER BY id DESC LIMIT ?",
        )?
        .query_map((task, assignment, cap), |r| r.get::<_, i64>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    if refused.len() as i64 >= cap {
        return Ok(true);
    }
    if (refused.len() as i64) < COVERAGE_REFUSALS {
        return Ok(false);
    }
    let mut remaining: BTreeMap<_, _> = gaps
        .iter()
        .filter_map(|(_, key)| key.as_ref().map(|key| (key, COVERAGE_REFUSALS)))
        .collect();
    for event in refused {
        let files = packet_hashes_at(db, task, assignment, event)?;
        remaining.retain(|(path, sha), count| {
            if files.get(path) == Some(sha) {
                *count -= 1;
            }
            *count > 0
        });
        if remaining.is_empty() {
            return Ok(true);
        }
    }
    Ok(false)
}

fn packet_hashes_at(
    db: &rusqlite::Connection,
    task: &str,
    assignment: &str,
    event: i64,
) -> CoreResult<BTreeMap<String, String>> {
    let packet = review_packet_at(db, task, assignment, event)?.unwrap_or_default();
    Ok(packet["changed_files"]["files"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|f| {
            Some((
                f["path"].as_str()?.to_owned(),
                f["current_sha256"].as_str()?.to_owned(),
            ))
        })
        .collect())
}
/// The changed files, by `(path, sha256)` of their exact bytes, that the task's
/// review lineage already settled as unread since the task was last reopened: a
/// file named in `COVERAGE_REFUSALS` coverage refusals of any review assignment
/// (reassignments, later review cycles and later plan revisions count together,
/// so a fresh assignment does not start the count again), or one an approval
/// already disclosed under `Changed files the reviewer did not read`. Such bytes
/// are never required again; changed bytes are a new file to read (owner store
/// 2026-11-21: three review assignments were refused twice each for the same 32
/// files).
pub fn settled_unread_tx(
    db: &rusqlite::Connection,
    task: &str,
) -> CoreResult<BTreeSet<(String, String)>> {
    let rows = db
        .prepare(
            "SELECT type,payload_json,id FROM runtime_events WHERE task_id=?1
             AND id>coalesce((SELECT max(id) FROM runtime_events WHERE task_id=?1 AND type='TASK_REOPENED'),0)
             AND (type='WORKER_RESULT_REFUSED' AND json_extract(payload_json,'$.code')='review_file_coverage_required'
                  OR type='REVIEW_CHANGE_SET_LIMITED')
             ORDER BY id",
        )?
        .query_map([task], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    let mut counts: BTreeMap<(String, String), i64> = BTreeMap::new();
    let mut settled = BTreeSet::new();
    for (kind, raw, event) in rows {
        let v: Value = serde_json::from_str(&raw)?;
        let Some(assignment) = v["assignment_ref"].as_str() else {
            continue;
        };
        // A later packet of this assignment may already name different bytes.
        let files = packet_hashes_at(db, task, assignment, event)?;
        let paths: Vec<&str> = if kind == "WORKER_RESULT_REFUSED" {
            // Each item is `<path> (<reason>)` (see `outstanding_tx`).
            v["missing"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .filter_map(|item| {
                    item.strip_suffix(')')
                        .and_then(|s| s.rsplit_once(" ("))
                        .map(|(path, _)| path)
                })
                .collect()
        } else {
            v["limits"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|l| l["name"] == "Changed files the reviewer did not read")
                .flat_map(|l| l["paths"].as_array().into_iter().flatten())
                .filter_map(Value::as_str)
                .collect()
        };
        for path in paths {
            let Some(sha) = files.get(path) else {
                continue;
            };
            let key = (path.to_owned(), sha.clone());
            let count = counts.entry(key.clone()).or_default();
            *count += 1;
            if kind != "WORKER_RESULT_REFUSED" || *count >= COVERAGE_REFUSALS {
                settled.insert(key);
            }
        }
    }
    Ok(settled)
}
/// A report whose input changed must actually reach the current reviewer.
/// A predecessor reading limit may disclose a gap but cannot make that old
/// report current. Evidence findings and incomplete verdicts remain available.
fn consumer_report_gap(
    db: &Connection,
    task: &str,
    assignment: &str,
) -> CoreResult<Option<(&'static str, Vec<String>)>> {
    let packet = review_packet_of(db, task, assignment)?.unwrap_or(Value::Null);
    let Some(changed) = packet["previous_review"]["changed_inputs"].as_object() else {
        return Ok(None);
    };
    let identity: Option<(String, String)> = db
        .query_row(
            "SELECT channel_id,attempt_id FROM trusted_channels WHERE task_id=? AND assignment_id=?
         AND revoked_at IS NULL AND attempt_id IS NOT NULL ORDER BY rowid DESC LIMIT 1",
            (task, assignment),
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let mut unread = Vec::new();
    for node in changed.keys() {
        let report = packet["predecessor_reports"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|r| r["node"].as_str() == Some(node.as_str()));
        let Some((report, id)) = report.and_then(|r| Some((r, r["report_id"].as_str()?))) else {
            return Ok(Some((
                "review_coverage_unfinished",
                vec![format!(
                    "Consumer {node}: report unavailable after input change"
                )],
            )));
        };
        let Some((channel, attempt)) = &identity else {
            return Ok(Some((
                "review_predecessor_reports_required",
                vec![id.to_owned()],
            )));
        };
        if !crate::required_reports::read_coverage(
            db, task, assignment, channel, attempt, report, None,
        )?
        .complete
        {
            unread.push(id.to_owned());
        }
    }
    Ok((!unread.is_empty()).then_some(("review_predecessor_reports_required", unread)))
}

#[test]
fn check_only_consumer_requires_current_review_receipt() -> CoreResult<()> {
    let db = Connection::open_in_memory()?;
    db.execute_batch(
        "CREATE TABLE runtime_events(id INTEGER PRIMARY KEY,task_id,actor,type,payload_json);
         CREATE TABLE trusted_channels(task_id,assignment_id,channel_id,attempt_id,revoked_at);
         INSERT INTO trusted_channels VALUES ('t','r','c','current',NULL);",
    )?;
    let insert = |kind: &str, body: Value| {
        db.execute(
        "INSERT INTO runtime_events(task_id,actor,type,payload_json) VALUES ('t','runtime',?,?)",
        (kind,body.to_string()),
    )
    };
    let sha = "a".repeat(64);
    insert(
        "REVIEW_PACKET",
        json!({"assignment_ref":"r","packet":{
            "previous_review":{"changed_inputs":{"D":["impl"]}},
            "predecessor_reports":[{"node":"D","report_id":"consumer","sha256":sha}]
        }}),
    )?;
    for attempt in ["old", "current"] {
        assert_eq!(
            consumer_report_gap(&db, "t", "r")?,
            Some((
                "review_predecessor_reports_required",
                vec!["consumer".to_owned()]
            ))
        );
        insert(
            "REPORT_PAGE_READ",
            json!({"assignment_ref":"r","channel_id":"c","attempt":attempt,
            "report_id":"consumer","sha256":sha,"required_inline":true,
            "start_character":0,"end_character":21,"total_characters":21}),
        )?;
    }
    assert_eq!(consumer_report_gap(&db, "t", "r")?, None);
    Ok(())
}

/// What a submitted result leaves undone that its worker can still do, as the
/// refusal code and the exact outstanding items. `None` when the result may be
/// recorded. A worker finishes its own assignment: only a dead end it names with
/// its blocker category (see `review::COVERAGE_BLOCKERS`) is accepted as unfinished.
pub fn outstanding_tx(
    db: &rusqlite::Connection,
    task: &str,
    assignment: &str,
    stage: &str,
    result: &Value,
) -> CoreResult<Option<(&'static str, Vec<String>)>> {
    if result["assignment_outcome"] == "failed"
        && result["blocker"]["kind"] == "tool_unavailable"
        && ["capability", "detail"].iter().any(|field| {
            result["blocker"][*field]
                .as_str()
                .is_none_or(|value| value.trim().is_empty())
        })
    {
        return Ok(Some(("tool_blocker_evidence_required", Vec::new())));
    }
    if result["assignment_outcome"] == "failed"
        && !(super::review::valid_blocker(&result["blocker"]["kind"])
            && result["blocker"]["detail"]
                .as_str()
                .is_some_and(|d| !d.trim().is_empty()))
    {
        return Ok(Some(("assignment_blocker_required", Vec::new())));
    }
    if stage != "review" {
        // A worker whose objective is only partly done names what remains, and may
        // submit that only at a dead end: as a failed assignment with its blocker,
        // which returns the remaining work to the coordinator's next plan.
        if result["objective_status"] == "partial" {
            let remaining: Vec<String> = result["remaining"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|r| {
                    r.as_str()
                        .filter(|r| !r.trim().is_empty())
                        .map(str::to_owned)
                })
                .collect();
            if remaining.is_empty() || result["assignment_outcome"] != "failed" {
                return Ok(Some(("objective_partial_blocker_required", remaining)));
            }
        }
        return Ok(None);
    }
    // An approval reports, for every goal outcome of the plan, whether the reviewed
    // work delivers it (`goal_coverage`). A sprint plan review judges a plan.
    let approval = result["verdict"]
        .as_str()
        .is_some_and(|v| v.eq_ignore_ascii_case("APPROVE"));
    if approval
        && !super::sprint_planning::is_plan_review(
            &db.query_row(
                "SELECT node_id FROM runtime_nodes WHERE task_id=? AND assignment_ref=?",
                (task, assignment),
                |r| r.get::<_, String>(0),
            )
            .optional()?
            .unwrap_or_default(),
        )
    {
        let missing = if super::outcome_review::scoped_assignment(db, task, assignment)? {
            let packet = review_packet_of(db, task, assignment)?.unwrap_or(Value::Null);
            let id = &packet["outcome_review"]["id"];
            let coverage = result["goal_coverage"].as_array();
            // A node review judges one execution node, not a goal outcome.
            if packet["outcome_review"]["node_review"] == true {
                Vec::new()
            } else if id.is_string()
                && coverage.is_some_and(|coverage| {
                    coverage.len() == 1
                        && coverage[0]["id"] == *id
                        && coverage[0]["delivered"].is_boolean()
                })
            {
                Vec::new()
            } else {
                vec![format!(
                    "{}: {}",
                    id.as_str().unwrap_or_default(),
                    packet["outcome_review"]["outcome"]["statement"]
                        .as_str()
                        .unwrap_or_default()
                )]
            }
        } else {
            goal_coverage_missing(db, task, result)?
        };
        if !missing.is_empty() {
            return Ok(Some(("review_goal_coverage_required", missing)));
        }
    }
    // A re-review requesting changes only for late findings is recorded as an
    // approval with follow-up notes (`review::rereview`), so it answers goal_coverage.
    let late_only = result["verdict"]
        .as_str()
        .is_some_and(|v| v.eq_ignore_ascii_case("REQUEST_CHANGES"))
        && !super::outcome_review::scoped_assignment(db, task, assignment)?
        && super::review::rereview::late_only(db, task, assignment, result)?;
    if late_only {
        let missing = goal_coverage_missing(db, task, result)?;
        if !missing.is_empty() {
            return Ok(Some(("review_goal_coverage_required", missing)));
        }
    }
    if approval || late_only {
        if let Some(gap) = consumer_report_gap(db, task, assignment)? {
            return Ok(Some(gap));
        }
    }
    // An incomplete review names what it did not cover; only that verdict does.
    let incomplete = result["verdict"]
        .as_str()
        .is_some_and(|v| v.eq_ignore_ascii_case("INCOMPLETE"));
    if incomplete
        != result["not_covered"]
            .as_array()
            .is_some_and(|a| !a.is_empty())
    {
        return Ok(Some(("review_not_covered_required", Vec::new())));
    }
    if super::review::block_without_findings(result) {
        return Ok(Some(("review_block_findings_required", Vec::new())));
    }
    let unfinished = super::review::unfinished_coverage(result);
    if !unfinished.is_empty() {
        return Ok(Some(("review_coverage_unfinished", unfinished)));
    }
    let mut typed = result["not_covered"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|gap| gap.get("check_id").is_some());
    if let Some(gap) = typed.next() {
        let packet = review_packet_of(db, task, assignment)?.unwrap_or(Value::Null);
        if typed.next().is_some() || !super::review::private_handoff::valid_gap(gap, &packet) {
            return Ok(Some(("review_private_handoff_check_invalid", Vec::new())));
        }
    }
    let missing = pending_coverage_gaps(db, task, assignment, result)?;
    if !missing.is_empty() && !coverage_settled(db, task, assignment, &missing)? {
        let items = missing
            .iter()
            .map(|(m, _)| match m["path"].as_str() {
                Some(path) => format!("{path} ({})", m["reason"].as_str().unwrap_or("")),
                None => format!(
                    "{} ({})",
                    m["kind"].as_str().unwrap_or("change"),
                    m["reason"].as_str().unwrap_or("")
                ),
            })
            .collect();
        return Ok(Some(("review_file_coverage_required", items)));
    }
    Ok(None)
}

/// The plan's goal outcomes an approval's `goal_coverage` does not answer exactly
/// once (and ids it names that the plan does not have). Empty for a plan accepted
/// before plans named outcomes.
pub fn goal_coverage_missing(
    db: &rusqlite::Connection,
    task: &str,
    result: &Value,
) -> CoreResult<Vec<String>> {
    let Some(planned) = plan::task_outcomes(db, task)? else {
        return Ok(Vec::new());
    };
    let coverage = result["goal_coverage"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let mut missing = Vec::new();
    for outcome in &planned {
        let answers = coverage
            .iter()
            .filter(|c| c["id"] == outcome["id"] && c["delivered"].is_boolean())
            .count();
        if answers != 1 {
            missing.push(format!(
                "{}: {}",
                outcome["id"].as_str().unwrap_or(""),
                outcome["statement"]
                    .as_str()
                    .unwrap_or("")
                    .chars()
                    .take(200)
                    .collect::<String>()
            ));
        }
    }
    for c in &coverage {
        if !planned.iter().any(|o| o["id"] == c["id"]) {
            missing.push(format!(
                "{} (not an outcome of the plan)",
                c["id"].as_str().unwrap_or("?")
            ));
        }
    }
    Ok(missing)
}
/// The plan outcomes an approval reports as not delivered.
pub fn undelivered_outcomes(
    db: &rusqlite::Connection,
    task: &str,
    result: &Value,
) -> CoreResult<Vec<Value>> {
    let Some(planned) = plan::task_outcomes(db, task)? else {
        return Ok(Vec::new());
    };
    Ok(planned
        .into_iter()
        .filter(|o| {
            !result["goal_coverage"].as_array().is_some_and(|c| {
                c.iter()
                    .any(|g| g["id"] == o["id"] && g["delivered"] == true)
            })
        })
        .map(|o| json!({"id":o["id"],"statement":o["statement"]}))
        .collect())
}
fn review_independence_tx(
    db: &Transaction<'_>,
    task: &str,
    assignment: &str,
    revision: i64,
) -> CoreResult<Independence> {
    let route = |sql: &str, params: &[&dyn rusqlite::ToSql]| -> CoreResult<Vec<Value>> {
        Ok(db
            .prepare(sql)?
            .query_map(params, |r| r.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?
            .iter()
            .filter_map(|s| serde_json::from_str(s).ok())
            .collect())
    };
    let own = route(
        "SELECT payload_json FROM runtime_events WHERE task_id=? AND type='NATIVE_ROUTE_SELECTED'
        AND json_extract(payload_json,'$.assignment_ref')=? ORDER BY id DESC LIMIT 1",
        &[&task, &assignment],
    )?;
    let producer: Option<String> = db.query_row(
        "SELECT json_extract(e.payload_json,'$.producer_node') FROM runtime_events e
         JOIN runtime_nodes n ON n.task_id=e.task_id AND n.node_id=json_extract(e.payload_json,'$.node')
         WHERE e.task_id=? AND e.type IN ('OUTCOME_REVIEW_QUEUED','NODE_REVIEW_QUEUED') AND n.assignment_ref=? AND n.revision=?
         ORDER BY e.id DESC LIMIT 1",
        (task, assignment, revision), |row| row.get(0),
    ).optional()?;
    let reviewed = route(
        "SELECT e.payload_json FROM runtime_events e WHERE e.task_id=? AND e.type='NATIVE_ROUTE_SELECTED'
        AND EXISTS(SELECT 1 FROM runtime_nodes n JOIN runtime_tasks t USING(task_id)
            WHERE n.task_id=e.task_id AND n.revision=?2 AND n.stage='execution'
              AND n.node_id=json_extract(e.payload_json,'$.node') AND (?3 IS NULL OR n.node_id=?3)
              AND (json_extract(e.payload_json,'$.revision')=?2 OR
                (n.assignment_ref IS NULL AND n.status='completed' AND EXISTS(
                    SELECT 1 FROM json_each(t.plan_json,'$._retained_execution') prior
                    WHERE prior.key=n.node_id AND json_extract(prior.value,'$.assignment')
                       =json_extract(e.payload_json,'$.assignment_ref'))))) ORDER BY e.id",
        &[&task, &revision, &producer],
    )?;
    let (Some(own), false) = (own.first(), reviewed.is_empty()) else {
        return Ok(Independence::Unverified(
            json!({"status":"unverified","reason":"route_not_recorded"}),
        ));
    };
    let model = own["model"].as_str().unwrap_or("");
    let models: BTreeSet<&str> = reviewed
        .iter()
        .filter_map(|r| r["model"].as_str())
        .collect();
    if model.is_empty() || models.is_empty() {
        return Ok(Independence::Unverified(
            json!({"status":"unverified","reason":"model_not_recorded"}),
        ));
    }
    let engines: BTreeSet<&str> = reviewed
        .iter()
        .filter_map(|r| r["route_engine"].as_str())
        .collect();
    let same_engine = own["route_engine"]
        .as_str()
        .is_some_and(|e| engines.contains(e));
    if !models.contains(model) {
        return Ok(Independence::Independent(
            json!({"status":"independent","model":model,"same_engine_as_reviewed":same_engine}),
        ));
    }
    let warning = &own["decision"]["independence"];
    if warning["status"] == "warning" {
        let mut facts = json!({"status":"warning","model":model,
            "same_engine_as_reviewed":same_engine,"warning":warning["warning"]});
        if warning["mode"].is_string() {
            facts["mode"] = warning["mode"].clone();
        }
        return Ok(Independence::Warning(facts));
    }
    Ok(Independence::Refused)
}
fn assignment_runs(
    db: &Connection,
    task: &str,
    assignment: Option<&str>,
    snapshot: &EvidenceSnapshot,
) -> CoreResult<Vec<super::worker_checks::Run>> {
    let channel: Option<String> = db
        .query_row(
            "SELECT c.channel_id FROM trusted_channels c JOIN delegation_provisioning p
           ON p.task_id=c.task_id AND p.attempt_id=c.attempt_id
           WHERE c.task_id=? AND p.idempotency_key=? ORDER BY c.rowid DESC LIMIT 1",
            (task, assignment),
            |r| r.get(0),
        )
        .optional()?;
    let mut runs = match channel {
        Some(channel) => super::worker_checks::load_runs(db, task, &channel)?,
        None => Vec::new(),
    };
    super::worker_checks::observe_outputs(db, task, &mut runs, &snapshot.artifacts)?;
    Ok(runs)
}

fn prepare_check_replacements(
    db: &Connection,
    task: &str,
    assignment: &str,
    stage: &str,
    result: &mut Value,
    snapshot: &EvidenceSnapshot,
) -> CoreResult<()> {
    strip_replacement_reviews(result);
    let Some(checks) = result["checks"].as_array_mut() else {
        return Ok(());
    };
    if !checks
        .iter()
        .any(|c| c.get("replacement_proposal").is_some())
    {
        return Ok(());
    }
    if stage != "execution" || snapshot.metadata_only || snapshot.cap_reached || snapshot.incomplete
    {
        return refuse("invalid_replacement_proposal");
    }
    let digest = digest(snapshot)?;
    let runs = assignment_runs(db, task, Some(assignment), snapshot)?;
    let observed = super::worker_checks::evaluate(checks, &runs, Some(digest))?;
    for (check, current) in checks.iter_mut().zip(&observed) {
        if check.get("replacement_proposal").is_none() {
            continue;
        }
        let pending = &current["replacement_review"];
        if !exact_replacement_target(pending, &observed, digest) {
            return refuse("invalid_replacement_proposal");
        }
        check["replacement_review"] = pending.clone();
    }
    Ok(())
}

fn strip_replacement_reviews(result: &mut Value) {
    if let Some(checks) = result["checks"].as_array_mut() {
        for fields in checks.iter_mut().filter_map(Value::as_object_mut) {
            fields.remove("replacement_review");
        }
    }
}

fn exact_replacement_target(pending: &Value, checks: &[Value], digest: &str) -> bool {
    pending["status"] == "pending"
        && checks.iter().any(|c| {
            c["outcome"] == "passed"
                && c["evidence_strength"] == "verified"
                && c["revision_binding"]["kind"] == "checkout"
                && c["revision_digest"] == digest
                && c["tool_call_ref"] == pending["corrected_receipt"]
        })
}

pub fn record_result_tx(
    db: &Transaction<'_>,
    task: &str,
    assignment: &str,
    result: &Value,
    snapshot: &EvidenceSnapshot,
) -> CoreResult<()> {
    record_result(db, task, assignment, result, snapshot, None)
}

pub fn record_unstable_review_result_tx(
    db: &Transaction<'_>,
    task: &str,
    assignment: &str,
    result: &Value,
    snapshot: &EvidenceSnapshot,
    key: &str,
) -> CoreResult<()> {
    let observation =
        super::review::unstable_handoff_observation(db, task, assignment, key, result)?
            .ok_or(CoreError::Refused(super::review::UNSTABLE_CHECKOUT))?;
    record_result(db, task, assignment, result, snapshot, Some(observation))
}

fn record_result(
    db: &Transaction<'_>,
    task: &str,
    assignment: &str,
    result: &Value,
    snapshot: &EvidenceSnapshot,
    unstable_review: Option<i64>,
) -> CoreResult<()> {
    let (state, revision) = domain::task_tx(db, task)?;
    if !matches!(state, TaskState::Executing | TaskState::Reviewing) {
        return refuse("stale_assignment_result");
    }
    waits::check_mutation_tx(db, task, assignment)?;
    let row:Option<(i64,String,String,Option<String>,String)>=db.query_row("SELECT revision,stage,status,result_json,node_id FROM runtime_nodes WHERE task_id=? AND assignment_ref=?",
        (task,assignment),|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?))).optional()?;
    let (rev, stage, status, old, node) =
        row.ok_or(CoreError::Refused("stale_assignment_result"))?;
    if rev != revision {
        return refuse("stale_assignment_result");
    }
    let scoped_review = stage == super::outcome_review::STAGE;
    let stage = if scoped_review {
        "review".into()
    } else {
        stage
    };
    if let Some(old) = old {
        let mut old: Value = serde_json::from_str(&old)?;
        let mut proposed = result.clone();
        strip_replacement_reviews(&mut old);
        strip_replacement_reviews(&mut proposed);
        if let Some(o) = old.as_object_mut() {
            o.remove("report_digest");
            o.remove("project_digest");
            o.remove("ignored_digest");
        }
        return if old == proposed {
            Ok(())
        } else {
            refuse("conflicting_assignment_result")
        };
    }
    crate::deliverables::check_replacement_base(db, task, revision, &node)?;
    if status != "running" {
        return refuse("assignment_not_running");
    }
    let report = result["report_ref"]
        .as_str()
        .ok_or(CoreError::Refused("assignment_report_missing"))?;
    let attempt: Option<String> = db
        .query_row(
            "SELECT attempt_id FROM delegation_provisioning WHERE task_id=? AND idempotency_key=?",
            (task, assignment),
            |r| r.get(0),
        )
        .optional()?
        .flatten();
    let attempt = attempt.ok_or(CoreError::Refused("assignment_report_missing"))?;
    if unstable_review.is_none()
        && result["required_reports_waived"] != true
        && !crate::required_reports::for_assignment(db, task, assignment)?.is_empty()
    {
        let channel: Option<String> = db.query_row(
            "SELECT channel_id FROM delegation_provisioning WHERE task_id=? AND idempotency_key=? AND attempt_id=?",
            (task, assignment, &attempt), |r| r.get(0),
        )?;
        if !crate::required_reports::unread(
            db,
            task,
            assignment,
            channel.as_deref().unwrap_or(""),
            &attempt,
        )?
        .is_empty()
        {
            return refuse("required_reports_unread");
        }
    }
    let published:bool=db.query_row("SELECT EXISTS(SELECT 1 FROM reports r JOIN task_events e ON e.task_id=r.task_id
        WHERE r.task_id=? AND r.id=? AND e.assignment_ref IN (?,?) AND e.event_type='worker_result' AND e.superseded=0
        AND json_extract(e.payload_json,'$.report_ref')=r.id)",(task,report,assignment,&attempt),|r|r.get(0))?;
    if !published {
        return refuse("assignment_report_mismatch");
    }
    let artifact = snapshot
        .artifacts
        .get(report)
        .filter(|s| s.len() == 64)
        .ok_or(CoreError::Refused("assignment_report_missing"))?;
    let mut result = result.clone();
    if !result.is_object() {
        return refuse("invalid_assignment_result");
    }
    result["report_digest"] = json!(artifact);
    if let Some(observation) = unstable_review {
        result["review_binding"] = json!(super::review::UNSTABLE_HANDOFF);
        event_tx(
            db,
            task,
            "REVIEW_UNSTABLE_HANDOFF",
            json!({
                "assignment_ref":assignment, "attempt_id":attempt, "revision":revision,
                "report_ref":report, "instability_event":observation, "blocked":result["not_covered"]
            }),
        )?;
        return settle_recorded_result_tx(db, task, assignment, &attempt, &result, false, &stage);
    }
    if let Some(digest) = &snapshot.project_digest {
        result["project_digest"] = json!(digest);
    }
    if let Some(digest) = &snapshot.ignored_digest {
        result["ignored_digest"] = json!(digest);
    }
    prepare_check_replacements(db, task, assignment, &stage, &mut result, snapshot)?;
    // Nothing the worker can still do may be left undone; result_submit refuses the
    // same before publication with the exact items, and the assignment stays active.
    if let Some((code, _)) = outstanding_tx(db, task, assignment, &stage, &result)? {
        if code == "review_file_coverage_required" {
            let missing = review_coverage_missing_tx(db, task, assignment, &result)?;
            event_tx(
                db,
                task,
                "REVIEW_COVERAGE_REQUIRED",
                json!({"assignment_ref":assignment,"missing":missing,
                    "message":"Read every listed changed file marked required with project_read before submitting this verdict, or submit INCOMPLETE naming each part you cannot reach with its blocker. A verdict recorded with required files still unread after repeated refusals is recorded as INCOMPLETE, never as an approval."}),
            )?;
        }
        return refuse(code);
    }
    // A reviewer that requests changes may cite a failing check as the finding;
    // that is a completed review that starts a fix cycle, not a failed reviewer.
    // Only an explicit assignment_outcome=failed marks the review itself failed.
    // The same holds for BLOCK and INCOMPLETE: the verdict, not the cited check, routes it.
    let requests_changes = stage == "review"
        && ["REQUEST_CHANGES", "BLOCK", "INCOMPLETE"]
            .contains(&result["verdict"].as_str().unwrap_or(""));
    // A partly done objective (only with its dead end, `outstanding_tx`) is a node
    // that did not succeed: the coordinator plans what remains.
    let failed = result["assignment_outcome"] == "failed"
        || result["objective_status"] == "partial"
        || (!requests_changes
            && result["checks"].as_array().is_some_and(|c| {
                c.iter().any(|c| {
                    c["outcome"] == "failed"
                        && !super::worker_checks::resolved(c)
                        && c["replacement_review"]["status"] != "pending"
                })
            }));
    // A runtime-created review repair that was refused the typed output it was
    // scheduled to replace has produced an untyped copy, never the deliverable. Only the
    // coordinator can rebind that output, so the attempt fails into the existing handoff
    // now instead of reaching another review of a binding already known to be stale.
    // The coordinator's recorded decision for this assignment ends the escalation.
    let failed = failed
        || (stage == "execution"
            && node.starts_with("_fix_")
            && !crate::deliverables::unresolved_ownership_refusal(db, task, assignment)?
                .is_empty()
            && !db.query_row(
                "SELECT EXISTS(SELECT 1 FROM runtime_events WHERE task_id=? AND type='HANDOFF_COORDINATOR_FALLBACK'
                 AND json_extract(payload_json,'$.assignment_ref')=?)",
                (task, assignment),
                |r| r.get::<_, bool>(0),
            )?);
    if stage == "execution" && !failed {
        super::waits::dependency::require_result(db, task, revision, &node, assignment)?;
    }
    // Passed worker checks are not promoted into final verification evidence.
    if stage == "review" {
        if !["APPROVE", "REQUEST_CHANGES", "BLOCK", "INCOMPLETE"]
            .contains(&result["verdict"].as_str().unwrap_or(""))
        {
            return refuse("review_verdict_required");
        }
        // Corrected failed checks remain historical evidence until this exact,
        // independent review decides their criterion.  Keep the decision on the
        // immutable review result; never mutate the execution result into a pass.
        super::review::validate_replacement_decisions_tx(
            db,
            task,
            assignment,
            revision,
            &mut result,
        )?;
        let start: String = db
            .query_row(
                "SELECT payload_json FROM runtime_events WHERE task_id=? AND type='REVIEW_STARTED'
            AND json_extract(payload_json,'$.assignment_ref')=? ORDER BY id DESC LIMIT 1",
                (task, assignment),
                |r| r.get(0),
            )
            .optional()?
            .ok_or(CoreError::Refused("review_revision_unavailable"))?;
        let start: Value = serde_json::from_str(&start)?;
        let (bound, binding) = review_digest_tx(db, task, assignment, snapshot)?;
        if start["assignment_ref"] != assignment
            || start["revision_digest"] != bound
            || start.get("review_checkout") != snapshot.review_checkout_evidence.as_ref()
        {
            return refuse("review_resubmit_required");
        }
        // Independence rests on the recorded routes: a reviewer on the model of the
        // work it judges is refused unless routing found no other model and said so.
        // A reviewer is never the attempt that executed work (hard guard); routing
        // evidence adds model independence on top of it.
        let same_attempt: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM delegation_provisioning p JOIN runtime_nodes n
            ON p.task_id=n.task_id AND p.idempotency_key=n.assignment_ref
            WHERE p.task_id=? AND n.stage='execution' AND p.attempt_id=?)",
            (task, &attempt),
            |r| r.get(0),
        )?;
        if same_attempt {
            return refuse("review_not_independent");
        }
        // A plan review judges a plan, never executed work: it has no execution routes
        // to be independent of, so no independence is recorded or warned about (a null
        // field reads as no warning).
        let plan_review = super::sprint_planning::is_plan_review(
            &db.query_row(
                "SELECT node_id FROM runtime_nodes WHERE task_id=? AND assignment_ref=?",
                (task, assignment),
                |r| r.get::<_, String>(0),
            )
            .optional()?
            .unwrap_or_default(),
        );
        match if plan_review {
            Independence::Independent(Value::Null)
        } else {
            review_independence_tx(db, task, assignment, revision)?
        } {
            Independence::Independent(facts) => {
                result["review_independence"] = facts;
            }
            // Independence that cannot be established is shown like a known
            // violation, never as a silent field.
            Independence::Warning(facts) | Independence::Unverified(facts) => {
                event_tx(
                    db,
                    task,
                    "REVIEW_INDEPENDENCE_WARNING",
                    json!({"assignment_ref":assignment,"independence":facts}),
                )?;
                result["review_independence"] = facts;
            }
            Independence::Refused => return refuse("review_not_independent"),
        }
        // An approval covers the changed files its packet listed. What the host
        // could not list stays with the result as unverified checks the final
        // result must disclose, never as covered.
        if result["verdict"] == "APPROVE" {
            let limits = review_change_set_limits_tx(db, task, assignment)?;
            if !limits.is_empty() {
                event_tx(
                    db,
                    task,
                    "REVIEW_CHANGE_SET_LIMITED",
                    json!({"assignment_ref":assignment,"limits":limits}),
                )?;
                // Required files left uncovered keep the gate closed: the result is
                // recorded as INCOMPLETE naming them, never as an approval.
                if !plan_review && partial_coverage_tx(&mut result, &limits) {
                    event_tx(
                        db,
                        task,
                        "REVIEW_PARTIAL_COVERAGE",
                        json!({"assignment_ref":assignment,"not_covered":result["not_covered"],
                            "message":"The review approved a change whose required files it did not all read. It is recorded as INCOMPLETE and not approved: further review slices cover the unread files until every required file is reviewed."}),
                    )?;
                }
                match result["checks"].as_array_mut() {
                    Some(checks) => checks.extend(limits),
                    None => result["checks"] = json!(limits),
                }
            }
        }
        // `project_digest` stays the whole checkout observed with the verdict (when
        // observed); `review_digest` is what the verdict binds and what verification
        // and completion compare.
        if binding == "checkout" {
            result["project_digest"] = json!(digest(snapshot)?);
        }
        result["review_digest"] = json!(bound);
        result["review_binding"] = json!(binding);
        result = tag_checkout(result, snapshot);
    }
    settle_recorded_result_tx(db, task, assignment, &attempt, &result, failed, &stage)
}

fn settle_recorded_result_tx(
    db: &Transaction<'_>,
    task: &str,
    assignment: &str,
    attempt: &str,
    result: &Value,
    failed: bool,
    stage: &str,
) -> CoreResult<()> {
    db.execute(
        "UPDATE runtime_nodes SET status=?,result_json=? WHERE task_id=? AND assignment_ref=?",
        (
            if failed { "failed" } else { "completed" },
            result.to_string(),
            task,
            assignment,
        ),
    )?;
    domain::revoke_tx(db, task, Some(assignment))?;
    domain::graph_attempt_tx(
        db,
        task,
        assignment,
        if failed { "failed" } else { "reported" },
        if failed { Some("worker_failed") } else { None },
    )?;
    let mut event = json!({"assignment_ref":assignment,"attempt_id":attempt,"result":result});
    if failed && stage == "execution" {
        if let Some(subject) =
            super::worker_retry::failure_subject(db, task, assignment, &result["blocker"])?
        {
            event["retry_subject"] = subject;
        }
    }
    event_tx(
        db,
        task,
        if failed {
            "WORKER_FAILED"
        } else {
            "WORKER_COMPLETED"
        },
        event,
    )?;
    crate::workspace::record_worker_conversation_outcome_tx(db, task, assignment, attempt)?;
    if failed && stage == "execution" {
        super::obstacles::classify_failed_tx(db, task)?;
    }
    Ok(())
}
pub(super) fn review_binding_tx(
    db: &rusqlite::Connection,
    task: &str,
) -> CoreResult<(i64, String)> {
    if let Some(CompletionReview {
        node,
        status,
        result,
        assignment,
    }) = completion_review(db, task)?
    {
        let v: Value = serde_json::from_str(&result.unwrap_or_default())
            .map_err(|_| CoreError::Refused("completion_review_missing"))?;
        if v["review_binding"] == super::review::UNSTABLE_HANDOFF {
            return refuse("completion_review_missing");
        }
        // An INCOMPLETE review never binds by itself. Only the owner's own decision to
        // close its unreachable parts as is (an answered owner question about exactly
        // those parts) lets it bind like an approval, with the parts disclosed as
        // unverified limits (`REVIEW_LIMIT_DISCLOSED`, `owner_authorized`).
        let disclosed = v["verdict"] == "INCOMPLETE"
            && v["review_limit_disclosed"] == true
            && v["review_limit_owner_authorized"] == true;
        if status != "completed" || !(v["verdict"] == "APPROVE" || disclosed) {
            return refuse("completion_review_missing");
        }
        let plan_review = super::sprint_planning::is_submitted_plan_review(&node);
        if plan_review && assignment.is_none() {
            return refuse("completion_review_missing");
        }
        let id: Option<i64> = db.query_row(
            "SELECT id FROM runtime_events WHERE task_id=?1 AND type='WORKER_COMPLETED' AND actor='runtime'
             AND json_extract(payload_json,'$.result.report_ref')=?2
             AND json_extract(payload_json,'$.assignment_ref') IS ?3
             AND (json_extract(payload_json,'$.node') IS NULL OR json_extract(payload_json,'$.node')=?4)
             ORDER BY id DESC LIMIT 1",
            (task, v["report_ref"].as_str(), assignment.as_deref(), &node),
            |r| r.get(0),
        ).optional()?;
        let id = id.ok_or(CoreError::Refused("completion_review_missing"))?;
        if plan_review && super::sprint_planning::approved_plan_event(db, task, id)?.is_none() {
            return refuse("completion_review_missing");
        }
        // An approval recorded before task-file bindings binds the whole checkout.
        return Ok((
            id,
            v["review_digest"]
                .as_str()
                .or(v["project_digest"].as_str())
                .ok_or(CoreError::Refused("completion_review_missing"))?
                .into(),
        ));
    }
    let (_, revision) = domain::task_tx(db, task)?;
    let (id, v) = latest(db, task, "REVIEW_NOT_REQUIRED")?
        .ok_or(CoreError::Refused("completion_review_missing"))?;
    if v["revision"] != revision {
        return refuse("completion_review_missing");
    }
    Ok((
        id,
        v["revision_digest"]
            .as_str()
            .ok_or(CoreError::Refused("completion_review_missing"))?
            .into(),
    ))
}
/// The answer is a separate verification basis, never an approval. It expires
/// on a return to planning, a new owner question, or a new plan/work cycle.
fn owner_close_binding_tx(db: &Connection, task: &str) -> CoreResult<Option<(i64, Value)>> {
    let (state, revision) = domain::task_tx(db, task)?;
    if !matches!(state, TaskState::Verifying | TaskState::AnswerReady) {
        return Ok(None);
    }
    let row: Option<(i64, String)> = db.query_row(
        "SELECT id,payload_json FROM runtime_events WHERE task_id=?1 AND type='ANSWER_SUBMITTED'
         AND id>coalesce((SELECT max(id) FROM runtime_events WHERE task_id=?1 AND
            (type IN ('PLAN_ACCEPTED','PLAN_AMENDED','TASK_REOPENED','ASSIGNMENT_CREATED','VERIFICATION_REVISED',
                      'USER_QUESTION_REQUESTED','REPLAN_REQUEST_ACCEPTED')
             OR type='TASK_STATE_CHANGED' AND json_extract(payload_json,'$.state')='PLANNING')),0)
         ORDER BY id DESC LIMIT 1",
        [task], |r| Ok((r.get(0)?, r.get(1)?)),
    ).optional()?;
    let Some((id, raw)) = row else {
        return Ok(None);
    };
    let answer: Value = serde_json::from_str(&raw)?;
    if answer["revision"] != revision {
        return Ok(None);
    }
    Ok(answer["owner_close"]["revision_digest"]
        .is_string()
        .then(|| (id, answer["owner_close"].clone())))
}

struct VerificationBinding {
    review: Option<i64>,
    owner_close: Option<i64>,
    digest: String,
}

fn verification_binding_tx(db: &Connection, task: &str) -> CoreResult<VerificationBinding> {
    if let Some((answer, close)) = owner_close_binding_tx(db, task)? {
        let digest = close["checkout_digest"]
            .as_str()
            .or(close["revision_digest"].as_str())
            .ok_or(CoreError::Refused("project_revision_unavailable"))?
            .to_owned();
        return Ok(VerificationBinding {
            review: None,
            owner_close: Some(answer),
            digest,
        });
    }
    let (review, digest) = review_binding_tx(db, task)?;
    Ok(VerificationBinding {
        review: Some(review),
        owner_close: None,
        digest,
    })
}

/// The exact reviewed input or owner decision authorizing this verification.
pub fn verification_authority(
    db: &Connection,
    task: &str,
) -> CoreResult<(Option<i64>, Option<i64>, String)> {
    let binding = verification_binding_tx(db, task)?;
    Ok((binding.review, binding.owner_close, binding.digest))
}

pub(super) fn reused_comparison(
    check: &Value,
    snapshot: &EvidenceSnapshot,
    peer_commands: &[Value],
) -> bool {
    retained_check_states(check, snapshot)
        .is_some_and(|states| check["comparison_inputs"] == json!(states))
        && !peer_commands.contains(&check["argv"])
}

fn comparison_selection(db: &Connection, task: &str) -> CoreResult<Option<Value>> {
    if let Some((_, close)) = owner_close_binding_tx(db, task)? {
        return Ok(Some(close));
    }
    if domain::task_tx(db, task)?.0 != TaskState::Verifying {
        return Ok(None);
    }
    let raw: Option<String> = db
        .query_row(
            "SELECT payload_json FROM runtime_events WHERE task_id=?1 AND actor='runtime'
          AND type='VERIFICATION_REVISION_CHANGED'
          AND json_extract(payload_json,'$.reason')='comparison_input_changed'
          AND id=(SELECT max(id) FROM runtime_events WHERE task_id=?1 AND type IN
            ('VERIFICATION_REVISION_CHANGED','VERIFICATION_PASSED','VERIFICATION_FAILED',
             'VERIFICATION_REVISED','VERIFICATION_ENVIRONMENT_WAIT','PLAN_ACCEPTED','PLAN_AMENDED',
             'TASK_REOPENED','ASSIGNMENT_CREATED','REVIEW_STARTED','WORKER_COMPLETED'))",
            [task],
            |row| row.get(0),
        )
        .optional()?;
    raw.map(|s| Ok(serde_json::from_str(&s)?)).transpose()
}

/// Keep the accepted plan intact. A recorded subset applies only to its recheck.
pub fn verification_commands(
    db: &Connection,
    task: &str,
    plan: &Value,
) -> CoreResult<Vec<Vec<String>>> {
    let commands = plan::verification(&plan["verification"])?;
    let Some(close) = comparison_selection(db, task)? else {
        return Ok(commands);
    };
    let Some(reused) = close["reused_check_indices"].as_array() else {
        return Ok(commands);
    };
    Ok(commands
        .into_iter()
        .enumerate()
        .filter_map(|(index, argv)| (!reused.contains(&json!(index))).then_some(argv))
        .collect())
}

fn require_reused_comparisons(
    db: &Connection,
    task: &str,
    snapshot: &EvidenceSnapshot,
) -> CoreResult<()> {
    let Some(close) = comparison_selection(db, task)? else {
        return Ok(());
    };
    let Some(indices) = close["reused_check_indices"]
        .as_array()
        .filter(|a| !a.is_empty())
    else {
        return Ok(());
    };
    let pass = close["previous_verification_event"]
        .as_i64()
        .ok_or(CoreError::Refused("completion_verification_missing"))?;
    let raw: String = db.query_row(
        "SELECT payload_json FROM runtime_events WHERE task_id=? AND id=? AND actor='runtime' AND type='VERIFICATION_PASSED'",
        (task, pass), |r| r.get(0),
    ).optional()?.ok_or(CoreError::Refused("completion_verification_missing"))?;
    let mut prior: Value = serde_json::from_str(&raw)?;
    if !retained_verification_pass(db, task, pass, &prior)? {
        return refuse("completion_verification_missing");
    }
    expand_comparisons(db, task, pass, &mut prior)?;
    let peer = super::peer_verification::outstanding(db, task)?;
    for index in indices {
        let prior = index
            .as_u64()
            .and_then(|i| usize::try_from(i).ok())
            .and_then(|i| prior["checks"].get(i))
            .ok_or(CoreError::Refused("completion_verification_missing"))?;
        if !reused_comparison(prior, snapshot, &peer) {
            let expected = &prior["comparison_inputs"];
            let current = retained_check_states(prior, snapshot);
            let fingerprint = |states: &Value| {
                states
                    .is_object()
                    .then(|| crate::digest(states.to_string().as_bytes()))
            };
            let peer_check_owed = peer.contains(&prior["argv"]);
            return Err(CoreError::CompletionRevisionDrift(json!({
                "comparison":if peer_check_owed { "reused_comparison_peer_check_owed" }
                    else { "reused_comparison_inputs" },
                "scope":"check_inputs","verification_event":pass,"check_index":index,
                "expected_digest":fingerprint(expected),"observed_digest":fingerprint(&json!(current)),
                "inputs":drift_paths(expected,current.as_ref())
            })));
        }
    }
    Ok(())
}

pub fn verification_observation_matches(
    db: &Connection,
    task: &str,
    snapshot: &EvidenceSnapshot,
    expected: &str,
) -> CoreResult<bool> {
    if bound_digest_tx(db, task, snapshot)? != expected {
        return Ok(false);
    }
    match require_reused_comparisons(db, task, snapshot) {
        Ok(()) => Ok(true),
        Err(error) if error.code() == "completion_project_revision_changed" => Ok(false),
        Err(error) => Err(error),
    }
}
/// Host preflight before any command effect; retain_check repeats these gates.
pub fn verification_preflight_tx(
    db: &Transaction<'_>,
    task: &str,
    snapshot: &EvidenceSnapshot,
) -> CoreResult<()> {
    if domain::task_tx(db, task)?.0 != TaskState::Verifying {
        return refuse("verification_not_expected");
    }
    let binding = verification_binding_tx(db, task)?;
    if !verification_observation_matches(db, task, snapshot, &binding.digest)? {
        return refuse("verification_review_revision_changed");
    }
    let active: bool = db.query_row("SELECT EXISTS(SELECT 1 FROM capacity_reservations WHERE task_id=? AND kind='worker' AND state!='released')", [task], |r| r.get(0))?;
    if active {
        return refuse("workers_still_live_or_unknown");
    }
    super::pinned_checks::retire_superseded_tx(db, task)?;
    super::owner_retirement::retire_tx(db, task)?;
    Ok(())
}

/// A retained pass may describe an older state. Only the latest runtime
/// decision for the active plan can resolve gaps or supersede uncertainty.
pub(super) fn current_reviewed_pass(
    db: &Connection,
    task: &str,
) -> CoreResult<Option<(i64, Value)>> {
    let latest: Option<(i64, String, String, String)> = db
        .query_row(
            "SELECT id,type,actor,payload_json FROM runtime_events WHERE task_id=?1
         AND type IN ('VERIFICATION_PASSED','VERIFICATION_FAILED','VERIFICATION_REVISED',
                      'VERIFICATION_REVISION_CHANGED','VERIFICATION_ENVIRONMENT_WAIT')
         AND id > coalesce((SELECT max(id) FROM runtime_events WHERE task_id=?1
             AND type IN ('TASK_REOPENED','PLAN_ACCEPTED','PLAN_AMENDED')),0)
         ORDER BY id DESC LIMIT 1",
            [task],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()?;
    let Some((id, kind, actor, raw)) = latest else {
        return Ok(None);
    };
    if kind != "VERIFICATION_PASSED" || actor != "runtime" {
        return Ok(None);
    }
    let mut pass: Value = serde_json::from_str(&raw)?;
    if !pass["owner_close_event"].is_null() || !retained_verification_pass(db, task, id, &pass)? {
        return Ok(None);
    }
    expand_comparisons(db, task, id, &mut pass)?;
    Ok(Some((id, pass)))
}

/// Resolve explicit references without publishing a receipt a second time.
/// Each reference points directly to its original observation, never a chain.
pub(super) fn expand_comparisons(
    db: &Connection,
    task: &str,
    event: i64,
    pass: &mut Value,
) -> CoreResult<()> {
    let Some(links) = pass.get("retained_comparisons").cloned() else {
        return Ok(());
    };
    let missing = || CoreError::Refused("completion_verification_missing");
    let checks = pass["checks"].as_array_mut().ok_or_else(missing)?;
    let mut last = None;
    for link in links.as_array().ok_or_else(missing)? {
        let index = link["index"]
            .as_u64()
            .and_then(|i| usize::try_from(i).ok())
            .ok_or_else(missing)?;
        if index > checks.len() || last.is_some_and(|prior| index <= prior) {
            return Err(missing());
        }
        let reference = link["receipt_ref"].as_str().ok_or_else(missing)?;
        let source = link["source_event"]
            .as_i64()
            .filter(|id| *id < event)
            .ok_or_else(missing)?;
        let raw: String = db
            .query_row(
                "SELECT c.value FROM runtime_events e, json_each(e.payload_json,'$.checks') c
             WHERE e.task_id=? AND e.id=? AND e.actor='runtime' AND e.type='VERIFICATION_PASSED'
               AND json_extract(c.value,'$.receipt_ref')=?
               AND json_extract(c.value,'$.owner_epoch') BETWEEN 1 AND
                  (SELECT epoch FROM task_owners WHERE task_id=e.task_id)
               AND json_extract(c.value,'$.owner_epoch')=coalesce(
                  json_extract(e.payload_json,'$.owner_epoch'),
                  (SELECT epoch FROM task_owners WHERE task_id=e.task_id))",
                (task, source, reference),
                |r| r.get(0),
            )
            .optional()?
            .ok_or_else(missing)?;
        let check: Value = serde_json::from_str(&raw)?;
        if !check["comparison_inputs"].is_object() {
            return Err(missing());
        }
        checks.insert(index, check);
        last = Some(index);
    }
    pass.as_object_mut().unwrap().remove("retained_comparisons");
    Ok(())
}

#[test]
fn superseded_pass_cannot_clear_command_uncertainty_or_gaps() -> CoreResult<()> {
    let db = Connection::open_in_memory()?;
    db.execute_batch(
        "CREATE TABLE runtime_events(id INTEGER PRIMARY KEY,task_id,type,actor,payload_json);
         INSERT INTO runtime_events VALUES (1,'t','VERIFICATION_PASSED','runtime','{}');",
    )?;
    // The superseded pass must never be selected for receipt validation.
    let snapshot = EvidenceSnapshot::default();
    for decision in [
        "VERIFICATION_FAILED",
        "VERIFICATION_REVISED",
        "VERIFICATION_REVISION_CHANGED",
        "VERIFICATION_ENVIRONMENT_WAIT",
        "PLAN_AMENDED",
        "PLAN_ACCEPTED",
        "TASK_REOPENED",
    ] {
        db.execute(
            "INSERT INTO runtime_events VALUES (2,'t',?,'runtime','{}')",
            [decision],
        )?;
        assert!(super::reconciliation::current_reviewed_verification(&db, "t")?.is_none());
        assert!(verified_after_uncertainty(&db, "t", &snapshot, 1, 0)?.is_none());
        db.execute("DELETE FROM runtime_events WHERE id=2", [])?;
    }
    Ok(())
}

/// Cross-task reads distinguish recorded outcomes from evidence attributable to
/// an exact review of the plan in force and the runtime's full check receipts.
pub fn retained_verification_pass(
    db: &rusqlite::Connection,
    task: &str,
    event: i64,
    payload: &Value,
) -> CoreResult<bool> {
    let (_, revision) = domain::task_tx(db, task)?;
    let (review, digest) = match review_binding_tx(db, task) {
        Ok(binding) => binding,
        Err(CoreError::Refused(_)) => return Ok(false),
        Err(error) => return Err(error),
    };
    if event <= review
        || payload["revision"] != revision
        || payload["review_event"] != review
        || payload["revision_digest"] != digest
    {
        return Ok(false);
    }
    let (epoch, plan): (i64, Option<String>) = db.query_row(
        "SELECT o.epoch,t.plan_json FROM runtime_tasks t JOIN task_owners o ON o.task_id=t.task_id WHERE t.task_id=?",
        [task], |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let Some(plan) = plan else { return Ok(false) };
    let plan: Value = serde_json::from_str(&plan)?;
    // A settled pass survives owner reacquisition. Bind the supplied payload
    // to the exact runtime decision before using its recorded authority.
    // Legacy decisions without that stamp still need the current owner.
    let committed: Option<String> = db
        .query_row(
            "SELECT payload_json FROM runtime_events WHERE task_id=? AND id=?
             AND actor='runtime' AND type='VERIFICATION_PASSED'",
            (task, event),
            |row| row.get(0),
        )
        .optional()?;
    let Some(raw) = committed else {
        return Ok(false);
    };
    if serde_json::from_str::<Value>(&raw)? != *payload {
        return Ok(false);
    }
    let decision_epoch = match payload.get("owner_epoch") {
        None => epoch,
        Some(stamp) => {
            let Some(stamp) = stamp.as_i64().filter(|n| (1..=epoch).contains(n)) else {
                return Ok(false);
            };
            stamp
        }
    };
    // Direct observations belong to this pass. expand_comparisons checks
    // linked observations against the epoch of their own source event.
    if payload["checks"].as_array().is_none_or(|checks| {
        checks
            .iter()
            .any(|check| check["owner_epoch"] != decision_epoch)
    }) {
        return Ok(false);
    }
    let mut expanded;
    let payload = if payload.get("retained_comparisons").is_some() {
        expanded = payload.clone();
        expand_comparisons(db, task, event, &mut expanded)?;
        &expanded
    } else {
        payload
    };
    let (Some(commands), Some(checks)) = (
        plan["verification"].as_array(),
        payload["checks"].as_array(),
    ) else {
        return Ok(false);
    };
    if commands.is_empty() || commands.len() != checks.len() {
        return Ok(false);
    }
    let mut seen = BTreeSet::new();
    for (argv, check) in commands.iter().zip(checks) {
        let Some(reference) = check["receipt_ref"].as_str().filter(|s| !s.is_empty()) else {
            return Ok(false);
        };
        if !seen.insert(reference)
            || check["argv"] != *argv
            || check["complete"] != true
            || check["truncated"] == true
            || check["output_truncated"] == true
            || check["exit_code"] != 0
            || !check["failure"].is_null()
            || !check["signal"].is_null()
            || check["revision"] != revision
            || check["revision_digest"] != digest
            || check["review_event"] != review
            || !crate::workspace::worktrees::receipt_matches(db, task, check, true)?
            || (check.get("checkout").is_some() && check["task"] != task)
        {
            return Ok(false);
        }
        if !retained_receipt_once(db, task, reference, check)? {
            return Ok(false);
        }
    }
    Ok(true)
}

fn retained_receipt_once(
    db: &Connection,
    task: &str,
    reference: &str,
    check: &Value,
) -> CoreResult<bool> {
    let receipts = db.prepare(
        "SELECT result_json FROM runtime_requests WHERE task_id=? AND actor='runtime-verifier'
         AND operation='verification_command' AND json_extract(result_json,'$.receipt_ref')=? LIMIT 2",
    )?.query_map((task, reference), |r| r.get::<_, String>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    if receipts.len() != 1 || serde_json::from_str::<Value>(&receipts[0])? != *check {
        return Ok(false);
    }
    let outcomes: i64 = db.query_row(
        "SELECT count(*) FROM runtime_events e, json_each(e.payload_json,'$.checks') c
         WHERE e.task_id=? AND e.type IN ('VERIFICATION_PASSED','VERIFICATION_FAILED')
         AND json_extract(c.value,'$.receipt_ref')=?",
        (task, reference),
        |r| r.get(0),
    )?;
    Ok(outcomes == 1)
}

/// An owner-accepted verification gap can settle the current result without a
/// passing command. Retained acceptance must follow the exact current review.
pub fn retained_verification_waiver(
    db: &rusqlite::Connection,
    task: &str,
    event: i64,
    payload: &Value,
) -> CoreResult<bool> {
    let (_, revision) = domain::task_tx(db, task)?;
    let (review, _) = match review_binding_tx(db, task) {
        Ok(binding) => binding,
        Err(CoreError::Refused(_)) => return Ok(false),
        Err(error) => return Err(error),
    };
    if event <= review || payload["revision"] != revision {
        return Ok(false);
    }
    let plan: Option<String> = db.query_row(
        "SELECT plan_json FROM runtime_tasks WHERE task_id=?",
        [task],
        |r| r.get(0),
    )?;
    let plan: Option<Value> = plan.map(|raw| serde_json::from_str(&raw)).transpose()?;
    if !plan.is_some_and(|plan| plan["verification"].as_array().is_some_and(Vec::is_empty)) {
        return Ok(false);
    }
    let accepted = super::automatic::owner_accepted_commands(db, task)?;
    Ok(payload["accepted_unverified"]
        .as_array()
        .is_some_and(|argv| !argv.is_empty() && argv.iter().all(|v| accepted.contains(v))))
}
/// Runtime CommandExecutor returns this observation; no model JSON is accepted.
/// A receipt belongs to exactly one argv, revision and observed digest.
pub fn retain_check_tx(
    db: &Transaction<'_>,
    task: &str,
    owner: &OwnerEpoch,
    key: &str,
    argv: &[String],
    observed: &CommandObservation,
    snapshot: &EvidenceSnapshot,
) -> CoreResult<Value> {
    retain_check_with_inputs_tx(db, task, owner, key, argv, observed, snapshot, None)
}

pub fn retain_check_with_inputs_tx(
    db: &Transaction<'_>,
    task: &str,
    owner: &OwnerEpoch,
    key: &str,
    argv: &[String],
    observed: &CommandObservation,
    snapshot: &EvidenceSnapshot,
    before: Option<&EvidenceSnapshot>,
) -> CoreResult<Value> {
    ownership::check_tx(db, task, owner)?;
    let (state, revision) = domain::task_tx(db, task)?;
    if state != TaskState::Verifying || observed.receipt_ref.is_empty() || argv.is_empty() {
        return refuse("verification_not_expected");
    }
    let binding = verification_binding_tx(db, task)?;
    let (review_event, reviewed) = (binding.review, binding.digest);
    if reviewed != bound_digest_tx(db, task, snapshot)? {
        return refuse("verification_review_revision_changed");
    }
    require_reused_comparisons(db, task, snapshot)?;
    let mut value = json!({"argv":argv,"complete":observed.complete,"exit_code":observed.exit_code,
        "receipt_ref":observed.receipt_ref,"revision":revision,"revision_digest":reviewed,"owner_epoch":owner.epoch,"review_event":review_event});
    if let Some(answer) = binding.owner_close {
        value["owner_close_event"] = json!(answer);
    }
    // Why an incomplete or failing run failed (a timeout, a signal, an unavailable
    // sandbox), from the runtime's own retained output receipt of the same run;
    // without one the cause stays unknown (null), never invented.
    let raw: Option<String> = db
        .query_row(
            "SELECT result_json FROM runtime_requests
             WHERE task_id=? AND actor='native-verifier-output' AND operation='native_command_output'
             AND json_extract(result_json,'$.tool_call_ref')=? LIMIT 1",
            (task, &observed.receipt_ref),
            |r| r.get(0),
        )
        .optional()?;
    let raw: Value = raw
        .map(|s| serde_json::from_str(&s))
        .transpose()?
        .unwrap_or(Value::Null);
    if !crate::workspace::worktrees::receipt_matches(db, task, &raw, true)? {
        return refuse("verification_checkout_mismatch");
    }
    let cause = &raw["observation"];
    if let Some(binding) = raw.get("checkout") {
        if raw["task"] != task
            || raw["owner_epoch"] != owner.epoch
            || raw["argv"] != json!(argv)
            || raw["revision_digest"] != reviewed
            || !(raw["profile"] == "native-readonly-landlock"
                || (raw["profile"] == "offline-private-container-v2"
                    && raw["source_evidence"]["kind"] == "immutable_snapshot"))
            || cause["complete"] != observed.complete
            || cause["exit_code"] != json!(observed.exit_code)
        {
            return refuse("verification_checkout_mismatch");
        }
        value["checkout"] = binding.clone();
        value["task"] = json!(task);
        value["cwd"] = raw["cwd"].clone();
    }
    if let Some(source) = raw.get("source_evidence") {
        value["source_evidence"] = source.clone();
    }
    let mut retained = value.clone();
    retained["failure"] = cause["failure"].clone();
    retained["signal"] = cause["signal"].clone();
    if raw["truncated"] == true
        || raw["output_truncated"] == true
        || cause["truncated"] == true
        || cause["output_truncated"] == true
    {
        retained["output_truncated"] = json!(true);
    }
    let source = &value["source_evidence"];
    if source["kind"] == "isolated_file_copy" && observed.complete {
        if before.is_some_and(|before| isolated_file_matches(argv, before, source))
            && isolated_file_matches(argv, snapshot, source)
            && cause["output_truncated"] == false
            && raw["argv"] == json!(argv)
        {
            if observed.exit_code == Some(0) {
                retained["comparison_inputs"] = source["inputs"].clone();
            }
        } else {
            retained["complete"] = json!(false);
            retained["failure"] = json!("isolated_verification_input_changed");
        }
    }
    if let Some(before) = before {
        if let Some(inputs) = comparison_states(argv, snapshot) {
            if before.project_digest == snapshot.project_digest
                && raw["observed_checkout_digest"] == json!(snapshot.project_digest)
                && raw["source_evidence"]["after_checkout_digest"] == json!(snapshot.project_digest)
                && comparison_states(argv, before).as_ref() == Some(&inputs)
                && inputs.keys().all(|path| {
                    before.verification_files.get(path) == snapshot.verification_files.get(path)
                })
                && cause["output_truncated"] == false
                && observed.complete
                && observed.exit_code == Some(0)
            {
                retained["comparison_inputs"] = json!(inputs);
            }
        }
    }
    // The request identity stays the command observation itself.
    request_tx(
        db,
        task,
        "runtime-verifier",
        key,
        "verification_command",
        &value,
        || Ok(retained),
    )
}
/// Why a runtime verification command's observed outcome says nothing about the
/// reviewed work: the verifier's environment failed it, so the runtime reruns the
/// identical command itself (`VERIFICATION_RERUN`) and, if it fails the same way
/// again, waits (`VERIFICATION_ENVIRONMENT_WAIT`) instead of replanning. `None`
/// for a real outcome: a complete run that passed, or a nonzero exit with complete
/// output, which stays a failure.
///
/// Environmental: an incomplete run (output that never reached its end, a launch
/// or sandbox that failed, a process killed from outside before the verifier's own
/// deadline); exit 126 or 127 (the program could not be executed or found where
/// the verifier looked); a full disk or exceeded quota; and a refused loopback connection when a worker
/// passed the same command on the same checkout. A prior pass alone cannot
/// distinguish an environment failure from an intermittent project defect. Real: exceeding the verifier's own deadline
/// (`command_timeout`), output past the retained limit (`command_output_limit`),
/// a signal, and the owner stopping the command.
pub fn verifier_environment(observation: &Value, worker_passed: bool) -> Option<&'static str> {
    let failure = observation["failure"].as_str();
    if matches!(
        failure,
        Some("command_output_limit" | "command_timeout" | "command_signalled" | "owner_stopped")
    ) {
        return None;
    }
    // The kernel stopped the command inside its own memory budget (the host, not the
    // reviewed work, ran out): the runtime reruns it once and then waits.
    if failure == Some("command_out_of_memory") {
        return Some("out_of_memory");
    }
    if observation["complete"] != true {
        return Some(match failure {
            Some("verification_snapshot_unavailable") => "verification_snapshot_unavailable",
            Some("shared_verification_snapshot_mismatch") => "sealed_snapshot_input_changed",
            Some("command_output_unavailable") => "output_unavailable",
            Some(
                "native_verification_sandbox_unavailable" | "native_command_sandbox_unavailable",
            ) => "sandbox_unavailable",
            Some("native_effect_unavailable") => "launch_unavailable",
            Some("command_wait_failed") => "wait_failed",
            _ => "incomplete",
        });
    }
    let code = observation["exit_code"].as_i64()?;
    match code {
        0 => return None,
        126 => return Some("not_executable"),
        127 => return Some("program_not_found"),
        _ => {}
    }
    let tail = |k: &str| {
        let s = observation[k].as_str().unwrap_or("");
        let mut start = s.len().saturating_sub(64 * 1024);
        while !s.is_char_boundary(start) {
            start += 1;
        }
        s[start..].to_owned()
    };
    let output = format!("{}\n{}", tail("stdout"), tail("stderr"));
    if output.contains("No space left on device") || output.contains("ENOSPC") {
        return Some("disk_full");
    }
    if output.contains("Disk quota exceeded") || output.contains("EDQUOT") {
        return Some("disk_quota");
    }
    if output.contains("native_command_sandbox_unavailable")
        || output.contains("native_verification_sandbox_unavailable")
    {
        return Some("sandbox_unavailable");
    }
    if observation["output_truncated"] != true
        && verifier_output_write_diagnostic(observation).is_some()
    {
        return Some("verification_output_write_denied");
    }
    if observation["output_truncated"] != true
        && verifier_setup_permission_diagnostic(observation).is_some()
        && super::verification_repair::classify(observation) != Some("named_test")
    {
        return Some("verification_setup_permission_denied");
    }
    if worker_passed {
        let loopback = ["127.0.0.1", "localhost", "::1"]
            .iter()
            .any(|h| output.contains(h));
        let refused = output.contains("ECONNREFUSED") || output.contains("Connection refused");
        if refused && loopback {
            return Some("network_refused");
        }
    }
    None
}

/// A TypeScript emit diagnostic identifies a failed output write, rather than a
/// type error. Read the bounded retained streams because the final line may
/// contain only the build wrapper's exit summary.
pub fn verifier_output_write_diagnostic(observation: &Value) -> Option<&str> {
    let diagnostics = ["stderr", "stdout"]
        .into_iter()
        .filter_map(|field| observation[field].as_str())
        .flat_map(str::lines)
        .filter(|line| line.contains("error TS"));
    let mut first = None;
    for line in diagnostics {
        if !line.contains("error TS5033:")
            || !line.contains("Could not write file")
            || ![
                "EACCES",
                "EROFS",
                "Permission denied",
                "Read-only file system",
            ]
            .iter()
            .any(|reason| line.contains(reason))
        {
            // A real compiler error may accompany an emit failure.
            return None;
        }
        first.get_or_insert(line);
    }
    first
}

/// A command that cannot open its configuration never reaches the intended
/// check. Keep this narrow so a test assertion mentioning permissions remains a
/// product failure. The returned line is bounded by the retained command output
/// and is used only as a redacted diagnostic by the caller. Configuration
/// warnings may precede a real check, so they never prove that setup failed.
pub fn verifier_setup_permission_diagnostic(observation: &Value) -> Option<&str> {
    let permission = [
        "permission denied",
        "eacces",
        "operation not permitted",
        "read-only file system",
        "erofs",
    ];
    let setup_errors = [
        "error loading",
        "failed to load",
        "failed to open",
        "cannot open",
        "could not open",
    ];
    ["stderr", "stdout"]
        .into_iter()
        .filter_map(|field| observation[field].as_str())
        .flat_map(str::lines)
        .find(|line| {
            let lower = line.trim_start().to_ascii_lowercase();
            let config = lower.contains("config") || lower.contains(".env");
            let failed_open = lower.starts_with("open ")
                || (lower.starts_with("error:") && lower.contains(", open "));
            !lower.starts_with("warning")
                && config
                && (failed_open || setup_errors.iter().any(|marker| lower.starts_with(marker)))
                && permission.iter().any(|marker| lower.contains(marker))
        })
}
/// Whether a worker of the task ran exactly `argv` and it passed (complete, exit 0,
/// no failure) with an observation matching one of the checkout or review
/// digests. This is diagnostic context for an environmental failure, not proof
/// that either command read particular bytes.
pub fn worker_passed_tx(
    db: &rusqlite::Connection,
    task: &str,
    argv: &[String],
    digests: &[&str],
    verifier: &Value,
) -> CoreResult<bool> {
    if !crate::workspace::worktrees::receipt_matches(db, task, verifier, true)? {
        return Ok(false);
    }
    let argv = serde_json::to_string(argv)?;
    let checkout = verifier.get("checkout").map(Value::to_string);
    for digest in digests.iter().filter(|d| !d.is_empty()) {
        let passed: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM (SELECT CASE WHEN operation='outside_command'
                 THEN json_extract(result_json,'$.reply.structuredContent') ELSE result_json END AS r
               FROM runtime_requests WHERE task_id=? AND operation IN ('command_run','outside_command'))
             WHERE json_valid(r) AND json_extract(r,'$.argv')=json(?) AND json_extract(r,'$.complete')=1
               AND json_extract(r,'$.exit_code')=0 AND json_extract(r,'$.failure') IS NULL
               AND json_extract(r,'$.revision_digest')=?
                AND (?4 IS NULL OR (json_extract(r,'$.checkout')=json(?4) AND json_extract(r,'$.cwd')=?5)))",
            (task, &argv, digest, checkout.as_deref(), verifier["cwd"].as_str()),
            |r| r.get(0),
        )?;
        if passed {
            return Ok(true);
        }
    }
    Ok(false)
}
/// Delays between the runtime's own rechecks of a verification its environment
/// failed twice: 1, 2, 5 and 10 minutes. No model is called. If the 10-minute recheck
/// still fails the same environmental way, the runtime asks the owner one question
/// instead of waiting longer (`record_verification_wait_tx`).
pub const VERIFICATION_WAIT_BACKOFF: [u64; 4] = [60, 120, 300, 600];
/// The verification environment wait in force for the task's current revision, if
/// any: the latest `VERIFICATION_ENVIRONMENT_WAIT` not followed by a verification
/// outcome, a revised procedure, a new plan, a new review or a reopen. Its payload
/// carries `retry_not_before` (Unix seconds) and `attempt`.
pub fn verification_wait_tx(db: &rusqlite::Connection, task: &str) -> CoreResult<Option<Value>> {
    let (state, revision): (String, i64) = db.query_row(
        "SELECT state,revision FROM runtime_tasks WHERE task_id=?",
        [task],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    if state != "VERIFYING" {
        return Ok(None);
    }
    let last: Option<(i64, String, String)> = db
        .query_row(
            "SELECT id,type,payload_json FROM runtime_events WHERE task_id=? AND type IN
             ('VERIFICATION_ENVIRONMENT_WAIT','VERIFICATION_PASSED','VERIFICATION_FAILED','VERIFICATION_REVISED',
              'PLAN_ACCEPTED','REVIEW_STARTED','TASK_REOPENED') ORDER BY id DESC LIMIT 1",
            [task],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    let Some((id, kind, raw)) = last else {
        return Ok(None);
    };
    if kind != "VERIFICATION_ENVIRONMENT_WAIT" {
        return Ok(None);
    }
    verification_wait_payload(id, &raw, revision)
}

pub(crate) fn verification_wait_payload(
    id: i64,
    raw: &str,
    revision: i64,
) -> CoreResult<Option<Value>> {
    let mut wait: Value = serde_json::from_str(raw)?;
    if wait["revision"] != revision {
        return Ok(None);
    }
    wait["id"] = json!(id);
    Ok(Some(wait))
}
/// Records that the runtime itself reruns the identical verification command once,
/// with no model call, because its first outcome was environmental (`reason`).
pub fn record_verification_rerun_tx(
    db: &Transaction<'_>,
    task: &str,
    argv: &Value,
    reason: &str,
    receipt_ref: &Value,
) -> CoreResult<()> {
    let (_, revision) = domain::task_tx(db, task)?;
    event_tx(
        db,
        task,
        "VERIFICATION_RERUN",
        json!({"revision":revision,"argv":argv,"reason":reason,"first_receipt":receipt_ref}),
    )?;
    Ok(())
}
/// Identity of a complete write-denied diagnostic on an observed checkout.
pub struct DeterministicVerificationFailure<'a> {
    pub identity: &'a str,
    pub repeated_in_run: bool,
}

#[derive(Default)]
pub struct VerificationRetryEvidence<'a> {
    pub deterministic: Option<DeterministicVerificationFailure<'a>>,
    pub remaining_commands: &'a [Vec<String>],
}

/// The verification of the current revision failed the same environmental way
/// after the runtime's own rerun: the task stays VERIFYING as the runtime's own
/// wait (no replan, no ladder rung, no model call) and the runtime runs the
/// verification again after the next backoff step. The receipts stay as retained
/// diagnostics; nothing is recorded as passed.
pub fn record_verification_wait_tx(
    db: &Transaction<'_>,
    task: &str,
    argv: &Value,
    reason: &str,
    receipts: &Value,
    now: f64,
    evidence: VerificationRetryEvidence<'_>,
) -> CoreResult<Value> {
    let (state, revision) = domain::task_tx(db, task)?;
    if state != TaskState::Verifying {
        return refuse("verification_not_expected");
    }
    let previous = verification_wait_tx(db, task)?;
    let attempt = previous
        .as_ref()
        .and_then(|w| w["attempt"].as_i64())
        .unwrap_or(0)
        + 1;
    let key = super::loop_guard::key("verifier_environment", "", &format!("{argv}|{reason}"));
    let mut wait = json!({"revision":revision,"argv":argv,"reason":reason,"receipts":receipts,
        "attempt":attempt,"class":"verifier_environment","key":key,
        "remaining_commands":evidence.remaining_commands});
    let mut stable = false;
    if let Some(evidence) = evidence
        .deterministic
        .filter(|_| reason == "verification_output_write_denied")
    {
        let identity = crate::digest(&serde_json::to_vec(&json!([
            argv,
            reason,
            evidence.identity
        ]))?);
        let receipt = receipts
            .as_array()
            .and_then(|refs| refs.last())
            .and_then(Value::as_str);
        let first = receipts.get(0).and_then(Value::as_str);
        if let Some(receipt) = receipt {
            stable = (evidence.repeated_in_run && first.is_some_and(|first| first != receipt))
                || previous.as_ref().is_some_and(|wait| {
                    wait["deterministic_key"] == identity
                        && wait["receipts"].as_array().is_some_and(|refs| {
                            !refs.is_empty()
                                && refs.iter().all(|other| {
                                    other.as_str().is_some_and(|other| other != receipt)
                                })
                        })
                });
            wait["deterministic_key"] = json!(identity);
        }
    }
    let delay = if stable || reason == "verification_snapshot_unavailable" {
        None
    } else {
        VERIFICATION_WAIT_BACKOFF.get(attempt as usize - 1).copied()
    };
    if let Some(delay) = delay {
        wait["retry_after_s"] = json!(delay);
        wait["retry_not_before"] = json!(now + delay as f64);
    }
    let id = event_tx(db, task, "VERIFICATION_ENVIRONMENT_WAIT", wait.clone())?;
    if attempt >= 2 || stable {
        event_tx(
            db,
            task,
            "LOOP_OBSERVED",
            json!({"key":key,"kind":"verifier_environment","node":"","count":attempt.max(2)}),
        )?;
    }
    if delay.is_none() {
        if owner_close_binding_tx(db, task)?.is_some() {
            db.execute(
                "UPDATE runtime_tasks SET synthesis=NULL WHERE task_id=?",
                [task],
            )?;
        }
        verification_environment_question_tx(db, task, revision, argv, reason, &key, id, stable)?;
        wait["technical_consultation"] = json!(true);
        db.execute(
            "UPDATE runtime_events SET payload_json=? WHERE id=?",
            (wait.to_string(), id),
        )?;
    }
    Ok(wait)
}
/// What an environmental verification outcome means, in plain words.
fn environment_words(reason: &str, ru: bool) -> &'static str {
    match (reason, ru) {
        ("output_unavailable", false) => "its output never reached its end",
        ("output_unavailable", true) => "её вывод так и не дошёл до конца",
        ("sandbox_unavailable", false) => "the verifier's sandbox could not start",
        ("sandbox_unavailable", true) => "песочница проверки не запускается",
        ("launch_unavailable", false) => "it could not be started",
        ("launch_unavailable", true) => "её не удаётся запустить",
        ("wait_failed", false) => "its end could not be observed",
        ("wait_failed", true) => "не удаётся увидеть её завершение",
        ("not_executable", false) => "the program cannot be executed there",
        ("not_executable", true) => "программу там нельзя запустить",
        ("program_not_found", false) => "the program is not found there",
        ("program_not_found", true) => "программа там не найдена",
        ("out_of_memory", false) => "it ran out of its memory budget and was stopped",
        ("out_of_memory", true) => "ей не хватило выделенной памяти, и её остановили",
        ("disk_full", false) => "the disk is full",
        ("disk_full", true) => "диск заполнен",
        ("disk_quota", false) => "the disk quota is exceeded",
        ("disk_quota", true) => "превышена дисковая квота",
        ("sealed_snapshot_input_changed", false) => "the sealed inputs did not match the canonical checkout and its reviewed files",
        ("sealed_snapshot_input_changed", true) => "запечатанный снимок не совпал с общей папкой и проверенными файлами",
        ("verification_snapshot_unavailable", false) => "the verifier could not confirm the npm build snapshot and its private dist directory",
        ("verification_snapshot_unavailable", true) => "не удалось подтвердить снимок исходников npm-сборки и её приватный каталог dist",
        ("verification_output_write_denied", false) => "the compiler could not write generated output. Direct output to the verifier's temporary directory or use an isolated build with a writable output directory",
        ("verification_output_write_denied", true) => "компилятор не смог записать сгенерированные файлы. Укажите временный каталог проверки или выполните сборку в изолированной среде с доступным для записи каталогом",
        ("network_refused", false) => "a local service it needs refuses the connection inside the verifier's sandbox, while the same command passed for a worker on the same files",
        ("network_refused", true) => "нужный ей локальный сервис отказывает в соединении внутри песочницы проверки, хотя у исполнителя та же команда на тех же файлах прошла",
        ("environment_difference", false) => "it fails there while the same command passed for a worker on the same files",
        ("environment_difference", true) => "там она падает, хотя у исполнителя та же команда на тех же файлах прошла",
        (_, false) => "it was stopped before it finished",
        (_, true) => "её остановили до завершения",
    }
}
/// The runtime's one question (no model call) when its own reruns of a verification
/// command at 1, 2, 5 and 10 minutes all failed the same environmental way: it names
/// the command and the reason in the task's language and offers the loop question's
/// answers (`automatic::LOOP_OPTIONS`): retry now, another approach (the coordinator
/// changes the verification procedure), accept as not verified (a disclosed limit,
/// never a pass) or retry later. Returns the question id.
fn verification_environment_question_tx(
    db: &Transaction<'_>,
    task: &str,
    revision: i64,
    argv: &Value,
    reason: &str,
    key: &str,
    wait_event: i64,
    deterministic_repeated: bool,
) -> CoreResult<()> {
    let history = super::loop_guard::history(db, task, key, false)?;
    let attempt: i64 = db.query_row(
        "SELECT count(*)+1 FROM runtime_events WHERE task_id=?1 AND type='LOOP_BROKEN'
           AND json_extract(payload_json,'$.key')=?2 AND json_extract(payload_json,'$.action')='ask_owner'
           AND id>coalesce((SELECT max(id) FROM runtime_events WHERE task_id=?1 AND type='TASK_REOPENED'),0)",
        (task, key),
        |r| r.get(0),
    )?;
    let ru = domain::task_language_tx(db, task)? == "ru";
    let name = super::automatic::task_name(db, task)?;
    let command: String = argv
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(160)
        .collect();
    let words = environment_words(reason, ru);
    let again = if attempt > 1 {
        if ru {
            format!("Попытка {attempt}. ")
        } else {
            format!("Attempt {attempt}. ")
        }
    } else {
        String::new()
    };
    let retried = match (reason, deterministic_repeated, ru) {
        ("verification_snapshot_unavailable", _, true) => "Среда проверки требует подтверждённый снимок входных данных. Результат проверки не установлен.",
        ("verification_snapshot_unavailable", _, false) => "The verifier requires a confirmed input snapshot. The result remains unverified.",
        (_, true, true) => "Две попытки на тех же входных данных дали одинаковую ошибку записи. Результат проверки не установлен.",
        (_, true, false) => "Two attempts on the same inputs produced the same write error. The result remains unverified.",
        (_, false, true) => "Среда выполнения автоматически повторила проверку через 1, 2, 5 и 10 минут; ошибка в самой работе не установлена.",
        (_, false, false) => "The runtime itself ran it again after 1, 2, 5 and 10 minutes. The result remains unverified.",
    };
    let text = if ru {
        format!("{again}Задача «{name}»: итоговая проверка `{command}` не может выполниться в среде проверки: {words}. {retried} Как продолжить?")
    } else {
        format!("{again}Task \"{name}\": the final check `{command}` cannot run in the verifier's environment: {words}. {retried} How should it continue?")
    };
    let details = json!({"class":"verifier_environment","reason":"verifier_environment","revision":revision,
        "strategy":"ask_owner","loop_key":key,"switch_coordinator":false,"reports":[],
        "events":[{"id":wait_event,"type":"VERIFICATION_ENVIRONMENT_WAIT"}],
        "verification_environment":{"argv":argv,"reason":reason,"wait_event":wait_event}});
    super::automatic::technical_question_tx(
        db,
        task,
        revision,
        "verifier_environment",
        &history,
        &[command.clone(), reason.to_owned()],
        details,
        &text,
        attempt,
        ru,
    )?;
    Ok(())
}
/// The verifier's exact unfinished intents on the current revision. Inspect and
/// settle these under the serialized driver's replacement transaction.
pub fn interrupted_verification_runs(
    db: &Connection,
    task: &str,
) -> CoreResult<Vec<(String, Value)>> {
    let (_, revision) = domain::task_tx(db, task)?;
    let mut statement = db.prepare(
        "SELECT request_key,result_json FROM runtime_requests i
         WHERE task_id=?1 AND actor='native-verifier' AND operation='native_verification_intent'
         AND json_extract(result_json,'$.revision')=?2 AND NOT EXISTS(SELECT 1 FROM runtime_requests f
            WHERE f.task_id=i.task_id AND f.actor='native-verifier-finish' AND f.request_key=i.request_key
            AND f.operation='native_verification_finished')
         ORDER BY i.rowid",
    )?;
    let runs = statement.query_map((task, revision), |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })?;
    runs.map(|row| {
        let (key, raw) = row?;
        Ok((key, serde_json::from_str(&raw)?))
    })
    .collect()
}

/// Retire the unfinished runs as unknown, never passed or failed. The serialized
/// driver first checks whether it can run a replacement without replaying effects.
pub fn settle_interrupted_verification_tx(db: &Transaction<'_>, task: &str) -> CoreResult<usize> {
    let (_, revision) = domain::task_tx(db, task)?;
    let runs = interrupted_verification_runs(db, task)?;
    if runs.is_empty() {
        return Ok(0);
    }
    let plan: Option<String> = db.query_row(
        "SELECT plan_json FROM runtime_tasks WHERE task_id=?",
        [task],
        |r| r.get(0),
    )?;
    let commands = plan
        .and_then(|p| serde_json::from_str::<Value>(&p).ok())
        .map(|p| p["verification"].clone())
        .unwrap_or(Value::Null);
    for (run, _) in &runs {
        let settled = json!({"settled":true,"outcome":"unknown","settled_by":"runtime_reverify","revision":revision});
        request_tx(
            db,
            task,
            "native-verifier-finish",
            run,
            "native_verification_finished",
            &json!({"settled_by":"runtime_reverify"}),
            || Ok(settled.clone()),
        )?;
        event_tx(
            db,
            task,
            "VERIFICATION_RERUN",
            json!({"revision":revision,"argv":commands,"reason":"outcome_unknown","intent":run,
                "outcome":"unknown","settled_by":"runtime_reverify"}),
        )?;
    }
    Ok(runs.len())
}
/// Normalized identity of a failed verification: each failing command's argv, exit
/// code and a digest of the normalized end of its retained output (lowercased,
/// digits, hex runs and absolute paths masked, whitespace collapsed, last 2 KB), so
/// the same failure repeated on new runs has the same key.
/// Per failed verification command, a bounded excerpt of its retained output naming
/// what failed: failing steps, panics with their next lines, assertion values,
/// compiler errors and test failures, at most [`DIAGNOSTIC_LINES`] lines and
/// [`DIAGNOSTIC_CHARS`] characters each. The full output stays the runtime's own
/// record, which no worker channel can read; without this excerpt every failed
/// verification cost a plan revision that only rediscovered the failing test
/// (owner store 2026-11-22).
pub fn verification_diagnostics(
    db: &rusqlite::Connection,
    task: &str,
    checks: &[Value],
) -> CoreResult<Vec<Value>> {
    let mut out = Vec::new();
    for check in checks {
        if check["complete"] == true && check["exit_code"] == 0 {
            continue;
        }
        let output: Option<(String, String, String)> = db
            .query_row(
                "SELECT coalesce(json_extract(result_json,'$.observation.test_fast_failures'),'')||char(10)||
                        coalesce(json_extract(result_json,'$.observation.stdout'),'')||char(10)||
                        coalesce(json_extract(result_json,'$.observation.stderr'),''),
                        coalesce(json_extract(result_json,'$.observation.restart_failures'),''),
                        coalesce(json_extract(result_json,'$.observation.stderr'),'')
                 FROM runtime_requests WHERE task_id=? AND actor='native-verifier-output'
                 AND operation='native_command_output' AND json_extract(result_json,'$.tool_call_ref')=? LIMIT 1",
                (task, check["receipt_ref"].as_str().unwrap_or("")),
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        let (ordinary, captured, stderr) = output.unwrap_or_default();
        // Restart records are priority evidence only from the verifier capture of a
        // `test-fast` run, and only the typed form the capture retained. Any other
        // command's output, and the raw prefix of a `test-fast` run, never promotes one.
        let test_fast = check["argv"]
            .as_array()
            .is_some_and(|argv| is_test_fast_argv(argv.iter().map(|a| a.as_str().unwrap_or(""))));
        let excerpt = if test_fast {
            build_excerpt(&ordinary, Some(&captured))
        } else {
            build_excerpt(&format!("{ordinary}\n{captured}"), None)
        };
        // A failed command that wrote stderr but matched no formatter mark (a sandbox
        // startup error such as `bwrap: Failed to make / slave`) still keeps a bounded,
        // redacted tail of that stderr, so recovery never sees only a generic exit code.
        let excerpt = if excerpt.is_empty() {
            stderr_tail_excerpt(&stderr)
        } else {
            excerpt
        };
        if excerpt.is_empty() {
            continue;
        }
        out.push(json!({"argv":check["argv"],"exit_code":check["exit_code"],"failure":check["failure"],"excerpt":excerpt}));
    }
    Ok(out)
}
/// Last lines of a failed command's stderr kept when no formatter mark matched.
const STDERR_FALLBACK_LINES: usize = 8;

/// Bounded, redacted tail of `stderr`: the last [`STDERR_FALLBACK_LINES`] non-empty
/// lines, each control-stripped, redacted and cut to 300 characters, within
/// [`DIAGNOSTIC_CHARS`]. Empty when stderr has no text.
fn stderr_tail_excerpt(stderr: &str) -> String {
    let lines: Vec<String> = stderr
        .lines()
        .map(|l| {
            redact_diagnostic_line(l)
                .chars()
                .take(300)
                .collect::<String>()
        })
        .filter(|l| !l.trim().is_empty())
        .collect();
    let mut tail: Vec<&String> = lines.iter().rev().take(STDERR_FALLBACK_LINES).collect();
    tail.reverse();
    let mut out = String::new();
    for line in tail {
        if out.chars().count() + line.chars().count() + 1 > DIAGNOSTIC_CHARS {
            break;
        }
        out.push_str(line);
        out.push('\n');
    }
    out
}

/// Masks what must never reach a diagnostic: absolute paths, the value of a
/// `NAME=value` assignment whose name looks secret, and long token-like words.
pub(super) fn redact_diagnostic_line(line: &str) -> String {
    let clean: String = line
        .chars()
        .filter(|c| !c.is_control() || *c == '\t')
        .collect();
    clean
        .split(' ')
        .map(|word| {
            if let Some((name, value)) = word.split_once('=') {
                let n = name.to_ascii_lowercase();
                if !value.is_empty()
                    && [
                        "token", "secret", "key", "password", "passwd", "auth", "cookie",
                    ]
                    .iter()
                    .any(|m| n.contains(m))
                {
                    return format!("{name}=[redacted]");
                }
            }
            let tokenish = word.len() >= 24
                && word.bytes().all(|b| {
                    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'+' | b'/' | b'=')
                })
                && word.bytes().any(|b| b.is_ascii_digit());
            if tokenish {
                return "[redacted]".to_owned();
            }
            if word.starts_with('/') && word.len() > 1 && word[1..].contains('/') {
                return "[path]".to_owned();
            }
            word.to_owned()
        })
        .collect::<Vec<_>>()
        .join(" ")
}
const DIAGNOSTIC_LINES: usize = 40;
const DIAGNOSTIC_CHARS: usize = 4000;
mod restart_record;
pub use restart_record::{
    admit_restart_record, canonical_restart_record, restart_record_rank, RestartAdmission,
    RestartRecordSource,
};

/// Whether `argv` is a `test-fast` run of the xtask launcher: the one command whose
/// verifier capture keeps restart failure records.
pub fn is_test_fast_argv<'a>(argv: impl IntoIterator<Item = &'a str>) -> bool {
    let mut argv = argv.into_iter();
    matches!(
        (argv.next(), argv.next()),
        (Some(program), Some("test-fast"))
            if std::path::Path::new(program).file_name().and_then(|s| s.to_str())
                == Some("cortex-xtask.sh")
    )
}

/// Recognize a bounded test-fast stage and exit record.
pub fn test_fast_failure_line(line: &str) -> bool {
    let Some(rest) = line.strip_prefix("test-fast: step=") else {
        return false;
    };
    let Some((index, rest)) = rest.split_once(" stage=") else {
        return false;
    };
    let Some((stage, code)) = rest.split_once(" exit=") else {
        return false;
    };
    index.parse::<usize>().is_ok_and(|n| n > 0)
        && code.parse::<u8>().is_ok_and(|n| n > 0)
        && (stage == "[unlabelled]"
            || (!stage.is_empty()
                && stage.len() <= 80
                && stage
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')))
}

/// Marker of one restart failure record: a bounded, single-line account of why a
/// worker-question restart journey stalled. A test prints these lines (one fact each)
/// where it fails; the verifier capture (`native_effects`) keeps them from the full
/// output stream and [`failure_excerpt`] lists them right after the stage records,
/// before any other matching line, so earlier noise can never crowd them out.
///
/// Format, one record per line, ASCII only, at most [`RESTART_RECORD_MAX_BYTES`] bytes:
/// `restart-failure: <kind> <key>=<value> ...` with single spaces between tokens, a
/// `kind` from [`RESTART_RECORD_KINDS`] and at most [`RESTART_RECORD_MAX_FIELDS`]
/// fields. A key comes from [`RESTART_RECORD_KEYS`] and occurs once; a value is 1 to
/// 48 characters of `A-Z a-z 0-9 _ . : @ + -`. Syntax is not the safeguard: every record
/// is parsed by its kind into a typed value (numbers are integers; `what`, `state`,
/// `view`, `comm`, `why`, `seen`, `now`, `who`, `reason` and `at` are closed labels,
/// anything else becoming `other`/`unclassified`) and only the canonical serialization of
/// that value is retained, so no input text is ever copied (see `restart_record`). A line
/// that does not parse (unknown kind or key, a missing required field, a non-numeric
/// number, a `comm` over 15 characters) is dropped. Kinds: `deadline` (what stalled:
/// `what`, `state`), `summary` (requires `view`; the contemporaneous decision counts
/// `startup_*`/`recheck_*`, `decisions`, `settled_events`, `last`), `fence` (which
/// holders the latest recorded fencing decision itself named, never rebuilt from other
/// lines: `state=none`, or `state=fenced` with its `last` decision, `named` holders of its
/// own list, `more` it counted without naming and `after`, the decisions logged since, so a
/// later clear is explicit), `look` (a wait's own final look at one owned peer, saved from
/// the poll that failed, not a later sample: numeric `pid`, its `registered` start or
/// `unknown`, and a `now`/`why` pair that must be one the classifier can give: `alive`
/// with `match`; `departed` with `no_process`, `zombie` or `start_mismatch`; `unknown`
/// with `stat_unreadable`, `stat_unparseable`, `registered_unparseable` or `pid_mismatch`;
/// any other pair is dropped), `no_decision` and
/// `log_unreadable` (explicitly no observation, never a clear decision), `holder`
/// (requires numeric `pid` and `start`, which may be `unobserved` when the process's
/// start identity could not be read; `registered`, the registry's expected start; `comm`,
/// `why`, `errno`, `seen`, `now`, `who`, and `latest=yes` when the latest fencing
/// decision's own list named it), `overflow` (`listed`, `not_listed`, `not_named`,
/// `not_looked`), `snapshot` (taken at the deadline, never what a decision saw: `opaque`,
/// `pid`, `who`, `reason`, `at`). `capture_overflow` and `excerpt_overflow` are written by
/// the runtime itself (`dropped`, `rejected`) and are refused when a test prints them.
/// When a bounded capture or excerpt cannot keep every record, the decision-bound ones
/// (`deadline`, `summary`, `fence`, `look`, `no_decision`, `log_unreadable`) are kept
/// before the holders the latest fence named, those before the holders of earlier
/// decisions, and those before `overflow` and `snapshot`; records of one priority keep
/// arrival order and the first to arrive.
/// Records are priority evidence only from the verifier capture of a `test-fast` run
/// ([`is_test_fast_argv`]); the cargo stage stays the existing
/// `test-fast: step=N stage=cargo exit=N` record.
pub const RESTART_RECORD_PREFIX: &str = "restart-failure: ";
/// Longest restart record, prefix included.
pub const RESTART_RECORD_MAX_BYTES: usize = 280;
/// Most fields of one restart record.
pub const RESTART_RECORD_MAX_FIELDS: usize = 16;
/// Most distinct restart records one capture keeps (and one excerpt lists).
pub const MAX_RESTART_RECORDS: usize = 12;
/// Characters of the excerpt reserved for restart records; the other failure lines keep
/// the rest of [`DIAGNOSTIC_CHARS`].
const RESTART_EXCERPT_CHARS: usize = 2400;
/// Characters reserved for the merged `excerpt_overflow` note (at most 93 with 20-digit counts).
const RESTART_NOTE_RESERVE: usize = 96;
/// Record kinds a producer may emit, then the two the runtime writes.
pub const RESTART_RECORD_KINDS: [&str; 11] = [
    "deadline",
    "summary",
    "fence",
    "look",
    "no_decision",
    "log_unreadable",
    "holder",
    "overflow",
    "snapshot",
    "capture_overflow",
    "excerpt_overflow",
];
/// Field keys a restart record may carry.
pub const RESTART_RECORD_KEYS: [&str; 34] = [
    "registered",
    "what",
    "state",
    "view",
    "decisions",
    "startup_clear",
    "startup_fenced",
    "startup_unreadable",
    "recheck_clear",
    "recheck_fenced",
    "recheck_unreadable",
    "settled_events",
    "last",
    "pid",
    "start",
    "comm",
    "why",
    "errno",
    "seen",
    "now",
    "who",
    "listed",
    "not_listed",
    "not_named",
    "opaque",
    "reason",
    "at",
    "dropped",
    "rejected",
    "latest",
    "named",
    "more",
    "after",
    "not_looked",
];

/// Whether a line is a restart failure record candidate (carries the marker), valid or not.
pub fn restart_record_candidate(line: &str) -> bool {
    line.starts_with(RESTART_RECORD_PREFIX)
}

/// Whether a line is a well-formed restart failure record (see [`RESTART_RECORD_PREFIX`]):
/// it parses by its kind (any of [`RESTART_RECORD_KINDS`]). Anything else carrying the
/// marker is hostile or garbled and is never retained. This validates the format only;
/// what a consumer retains is [`canonical_restart_record`].
pub fn restart_failure_record(line: &str) -> bool {
    canonical_restart_record(line, RestartRecordSource::Any).is_some()
}

/// The lines of a command's output that say what failed (see
/// [`verification_diagnostics`]); empty when nothing matches.
///
/// `text` is read as a `test-fast` capture stream: its restart records are priority
/// evidence. [`verification_diagnostics`] applies that only to the capture of a
/// `test-fast` run and treats any other command's output as ordinary text.
pub fn failure_excerpt(text: &str) -> String {
    build_excerpt(text, Some(text))
}

/// The excerpt of `ordinary` output lines, with the restart records of `priority` (the
/// retained capture text of a `test-fast` run) listed first. When `priority` is given,
/// marker lines of `ordinary` are never copied or promoted: only the typed canonical
/// form of a record in `priority` is. Without it every line is ordinary text.
fn build_excerpt(ordinary: &str, priority: Option<&str>) -> String {
    let text = ordinary;
    let marks = [
        "panicked at",
        "assertion",
        "left:",
        "right:",
        "error[",
        "error:",
        " failed",
        "FAILED",
        "failures:",
        "Error:",
        "AssertionError",
        "FAIL ",
        "✗",
        "×",
        "timed out",
        // Sandbox startup failures, which never name a test or compiler error.
        "bwrap:",
    ];
    let lines: Vec<&str> = text.lines().collect();
    let mut stages = Vec::new();
    let mut seen_stages = BTreeSet::new();
    let mut restart: Vec<String> = Vec::new();
    let mut seen_restart = BTreeSet::new();
    let mut rejected = 0usize;
    // Loss counts of the capture layer, merged into the one final note so that neither
    // layer's dropped/rejected counts are lost when both record caps are hit.
    let mut capture_dropped = 0usize;
    let mut capture_rejected = 0usize;
    for line in priority.into_iter().flat_map(str::lines) {
        if !restart_record_candidate(line) {
            continue;
        }
        // A well-formed record is listed once, in its canonical form; a garbled or
        // hostile one is only counted, never copied.
        match canonical_restart_record(line, RestartRecordSource::Capture) {
            Some(record) if record.starts_with("restart-failure: capture_overflow ") => {
                let count = |key: &str| {
                    record
                        .split(' ')
                        .find_map(|f| f.strip_prefix(key))
                        .and_then(|v| v.parse::<usize>().ok())
                        .unwrap_or(0)
                };
                capture_dropped = capture_dropped.saturating_add(count("dropped="));
                capture_rejected = capture_rejected.saturating_add(count("rejected="));
            }
            Some(record) => {
                if seen_restart.insert(record.clone()) {
                    restart.push(record);
                }
            }
            None => rejected += 1,
        }
    }
    let mut keep = BTreeSet::new();
    for (i, line) in lines.iter().enumerate() {
        if test_fast_failure_line(line) {
            if seen_stages.insert(*line) {
                stages.push(i);
            }
            continue;
        }
        if priority.is_some() && restart_record_candidate(line) {
            continue;
        }
        // A passing test line is never failure evidence, even when its name contains a
        // mark such as `failed` (`test failed_verification_case ... ok`).
        if line.starts_with("test result: ok.") || line.ends_with(" ... ok") {
            continue;
        }
        let failing_step =
            line.starts_with("Step ") && line.contains(": exit=") && !line.contains(": exit=0,");
        if failing_step || marks.iter().any(|m| line.contains(m)) {
            keep.insert(i);
            // A panic's message follows on the next lines.
            if line.contains("panicked at") {
                for j in i + 1..(i + 4).min(lines.len()) {
                    keep.insert(j);
                }
            }
        }
    }
    let mut excerpt = String::new();
    let mut taken = 0usize;
    let mut room = true;
    for i in stages {
        let line: String = lines[i].chars().take(300).collect();
        if taken == DIAGNOSTIC_LINES
            || excerpt.chars().count() + line.chars().count() + 1 > DIAGNOSTIC_CHARS
        {
            room = false;
            break;
        }
        excerpt.push_str(&line);
        excerpt.push('\n');
        taken += 1;
    }
    let rejected = rejected.saturating_add(capture_rejected);
    if room && (!restart.is_empty() || rejected > 0 || capture_dropped > 0) {
        // Restart records come right after the stage records and have their own budget,
        // so neither earlier noise nor many records can hide the other. A short list fits
        // whole; a long or noisy one leaves room for the line that says what was left out.
        let total: usize = restart.iter().map(|r| r.len() + 1).sum();
        // Any loss at either layer means the note is owed, so its line and characters are
        // reserved inside the restart budget (and the global one) before listing records.
        let whole = restart.len() <= MAX_RESTART_RECORDS
            && total <= RESTART_EXCERPT_CHARS
            && rejected == 0
            && capture_dropped == 0
            && taken + restart.len() <= DIAGNOSTIC_LINES
            && excerpt.chars().count() + total <= DIAGNOSTIC_CHARS;
        let (most, chars, reserve) = if whole {
            (MAX_RESTART_RECORDS, RESTART_EXCERPT_CHARS, 0)
        } else {
            (
                MAX_RESTART_RECORDS - 1,
                RESTART_EXCERPT_CHARS - RESTART_NOTE_RESERVE,
                RESTART_NOTE_RESERVE,
            )
        };
        // The records that fit are chosen by priority (decision-bound evidence, then the
        // latest fence's holders, then history, then counts and the snapshot; arrival order
        // within one priority) and listed in arrival order, so a long list or a long line
        // can only cost the least important record, never the one that explains the stall.
        let mut by_priority: Vec<usize> = (0..restart.len()).collect();
        by_priority.sort_by_key(|&i| (restart_record_rank(&restart[i]), i));
        let (mut listed, mut listed_chars) = (0usize, 0usize);
        let (base_lines, base_chars) = (taken, excerpt.chars().count());
        let mut chosen = vec![false; restart.len()];
        for i in by_priority {
            let line = &restart[i];
            if listed == most
                || listed_chars + line.len() + 1 > chars
                || base_lines + listed + usize::from(reserve > 0) >= DIAGNOSTIC_LINES
                || base_chars + listed_chars + line.len() + 1 + reserve > DIAGNOSTIC_CHARS
            {
                break;
            }
            chosen[i] = true;
            listed += 1;
            listed_chars += line.len() + 1;
        }
        for (line, _) in restart.iter().zip(&chosen).filter(|(_, c)| **c) {
            excerpt.push_str(line);
            excerpt.push('\n');
            taken += 1;
        }
        let dropped = (restart.len() - listed).saturating_add(capture_dropped);
        if dropped > 0 || rejected > 0 {
            let note = format!(
                "{RESTART_RECORD_PREFIX}excerpt_overflow dropped={dropped} rejected={rejected}"
            );
            if taken < DIAGNOSTIC_LINES
                && excerpt.chars().count() + note.len() + 1 <= DIAGNOSTIC_CHARS
            {
                excerpt.push_str(&note);
                excerpt.push('\n');
                taken += 1;
            }
        }
    }
    if room {
        for i in keep {
            // The one emission point for ordinary lines: on the priority path a line that
            // carries the raw marker is never copied, however it entered `keep`.
            if priority.is_some() && restart_record_candidate(lines[i]) {
                continue;
            }
            let line: String = lines[i].chars().take(300).collect();
            if taken == DIAGNOSTIC_LINES
                || excerpt.chars().count() + line.chars().count() + 1 > DIAGNOSTIC_CHARS
            {
                break;
            }
            excerpt.push_str(&line);
            excerpt.push('\n');
            taken += 1;
        }
    }
    excerpt
}
#[cfg(test)]
mod failure_excerpt_tests {
    use super::*;

    #[test]
    fn late_stage_failure_survives_excerpt_limits() {
        let marker = "test-fast: step=28 stage=ui-display exit=23";
        let timeout = "test-fast: step=29 stage=remote exit=124";
        let output = format!(
            "{}{}test-fast: step=27 stage=ui exit=0\n\
             test-fast: step=28 stage=/private/path exit=23\n\
             {marker}\n{timeout}\n{marker}\n",
            "test result: ok. 35 passed; 0 failed; 0 ignored\n".repeat(100),
            format!("error: {}\n", "é".repeat(400)).repeat(100),
        );
        let excerpt = failure_excerpt(&output);
        assert!(excerpt.starts_with(&format!("{marker}\n{timeout}\nerror: ")));
        // Two stage records plus thirteen 300-character error lines fit in 4,000 characters.
        assert_eq!(excerpt.lines().count(), 15);
        assert_eq!(excerpt.lines().nth(2).unwrap().chars().count(), 300);
        assert!(excerpt.chars().count() <= DIAGNOSTIC_CHARS);
        assert!(!excerpt.contains("0 failed"));
        assert!(!excerpt.contains("/private/path"));
        assert!(!excerpt.contains("exit=0"));
    }

    #[test]
    fn passing_test_lines_do_not_crowd_out_the_failure_that_follows() {
        // Many passing tests with a mark in their name come first; the failure and its
        // message lines come last.
        let mut output = "test failed_verification_case_x ... ok\n".repeat(80);
        for line in [
            "test restart::case ... FAILED",
            "thread 'main' (1) panicked at tests/x.rs:1:1:",
            "restart signal deadline: no resumed settlement",
            "error: census holder pid=42 start=999 comm=codex-acp why=cwd_unreadable",
            "test-fast: step=1 stage=cargo exit=101",
        ] {
            output.push_str(line);
            output.push('\n');
        }
        let excerpt = failure_excerpt(&output);
        assert!(!excerpt.contains("... ok"), "{excerpt}");
        for kept in [
            "test-fast: step=1 stage=cargo exit=101",
            "test restart::case ... FAILED",
            "panicked at tests/x.rs:1:1:",
            "restart signal deadline",
            "error: census holder pid=42 start=999 comm=codex-acp why=cwd_unreadable",
        ] {
            assert!(excerpt.contains(kept), "{kept} missing from {excerpt}");
        }
        // Unrelated limits are unchanged: a long failing line is still cut at 300 characters.
        let long = format!("error: {}\n", "x".repeat(500));
        assert_eq!(
            failure_excerpt(&long)
                .lines()
                .next()
                .unwrap()
                .chars()
                .count(),
            300
        );
    }

    #[test]
    fn verification_uses_stage_records_from_its_exact_receipt() {
        let db = rusqlite::Connection::open_in_memory().unwrap();
        db.execute_batch("CREATE TABLE runtime_requests(task_id, actor, operation, result_json)")
            .unwrap();
        let marker = "test-fast: step=28 stage=ui-display exit=23";
        let observation = json!({
            "tool_call_ref": "exact-receipt",
            "observation": {
                "stdout": "test result: ok. 35 passed; 0 failed\n".repeat(100),
                "stderr": "error: synthetic context\n",
                "test_fast_failures": format!("{marker}\n")
            }
        });
        db.execute(
            "INSERT INTO runtime_requests VALUES ('task', 'native-verifier-output', 'native_command_output', ?)",
            [observation.to_string()],
        )
        .unwrap();
        let checks = [json!({
            "argv": ["scripts/cortex-xtask.sh", "test-fast"],
            "complete": false,
            "exit_code": 1,
            "failure": "command_output_limit",
            "receipt_ref": "exact-receipt"
        })];
        let diagnostics = verification_diagnostics(&db, "task", &checks).unwrap();
        assert_eq!(diagnostics[0]["exit_code"], 1);
        assert_eq!(diagnostics[0]["failure"], "command_output_limit");
        assert_eq!(
            diagnostics[0]["excerpt"],
            format!("{marker}\nerror: synthetic context\n")
        );
        assert!(verification_diagnostics(&db, "other-task", &checks)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn sandbox_startup_stderr_reaches_recovery_diagnostics_redacted() {
        let db = rusqlite::Connection::open_in_memory().unwrap();
        db.execute_batch("CREATE TABLE runtime_requests(task_id, actor, operation, result_json)")
            .unwrap();
        let secret = "ghp_abcdefghijklmnopqrstuvwxyz0123456789";
        let observation = json!({
            "tool_call_ref": "receipt-1",
            "observation": {
                "stdout": "",
                "stderr": format!(
                    "bwrap: Failed to make / slave: Operation not permitted\nGH_TOKEN={secret} at /home/owner/project\n"
                ),
            }
        });
        db.execute(
            "INSERT INTO runtime_requests VALUES ('task', 'native-verifier-output', 'native_command_output', ?)",
            [observation.to_string()],
        )
        .unwrap();
        // A second failed command whose only stderr matches no formatter mark.
        let unmatched = json!({
            "tool_call_ref": "receipt-2",
            "observation": {"stdout": "", "stderr": "gate: cannot proceed\n"}
        });
        db.execute(
            "INSERT INTO runtime_requests VALUES ('task', 'native-verifier-output', 'native_command_output', ?)",
            [unmatched.to_string()],
        )
        .unwrap();
        let checks = [
            json!({"argv":["gate"],"complete":true,"exit_code":2,"failure":null,"receipt_ref":"receipt-1"}),
            json!({"argv":["gate2"],"complete":true,"exit_code":2,"failure":null,"receipt_ref":"receipt-2"}),
        ];
        let diagnostics = verification_diagnostics(&db, "task", &checks).unwrap();
        assert_eq!(diagnostics.len(), 2);
        let first = diagnostics[0]["excerpt"].as_str().unwrap();
        assert!(first.contains("bwrap: Failed to make / slave: Operation not permitted"));
        assert!(
            !first.contains(secret) && !first.contains("/home/owner"),
            "{first}"
        );
        assert_eq!(diagnostics[0]["exit_code"], 2);
        let second = diagnostics[1]["excerpt"].as_str().unwrap();
        assert!(second.contains("gate: cannot proceed"));
        assert!(second.chars().count() <= DIAGNOSTIC_CHARS);
    }

    #[test]
    fn passing_summaries_do_not_mask_a_legacy_failure() {
        let output = format!(
            "{}test result: FAILED. 0 passed; 1 failed\nStep 2: exit=101, 2.0s\n",
            "test result: ok. 2 passed; 0 failed\n".repeat(100),
        );
        assert_eq!(
            failure_excerpt(&output),
            "test result: FAILED. 0 passed; 1 failed\nStep 2: exit=101, 2.0s\n"
        );
    }

    const DEADLINE: &str =
        "restart-failure: deadline what=restart_signal_deadline state=RECOVERING_native_session_outcome_unknown";
    const SUMMARY: &str = "restart-failure: summary view=registry decisions=3 startup_fenced=1 recheck_clear=1 settled_events=0 last=recheck:clear@1700000030";
    const HOLDER: &str = "restart-failure: holder pid=4001 start=111 comm=codex-acp why=cwd_unreadable errno=13 seen=startup_fenced+recheck_fenced now=alive who=owned_blocker";
    const SNAPSHOT: &str = "restart-failure: snapshot opaque=1 pid=4001 who=owned_blocker";

    #[test]
    fn restart_record_format_accepts_the_documented_shape_only() {
        for ok in [
            DEADLINE,
            SUMMARY,
            HOLDER,
            SNAPSHOT,
            "restart-failure: no_decision reason=none_logged settled_events=0",
            "restart-failure: log_unreadable reason=errno_13",
            "restart-failure: overflow listed=6 not_listed=234 not_named=892",
            "restart-failure: capture_overflow dropped=3 rejected=2",
            "restart-failure: holder pid=1 start=2",
        ] {
            assert!(restart_failure_record(ok), "{ok}");
        }
        let long_value = "v".repeat(49);
        let many = format!(
            "restart-failure: summary view=a {}",
            RESTART_RECORD_KEYS[1..18]
                .iter()
                .map(|k| format!("{k}=1"))
                .collect::<Vec<_>>()
                .join(" ")
        );
        let overlong = format!("{HOLDER} why={}", "w".repeat(RESTART_RECORD_MAX_BYTES));
        for bad in [
            "restart-failure: holder pid=1 start=2 comm=evil/../bin",
            "restart-failure: holder pid=1 start=2 why=$(id)",
            "restart-failure: holder pid=1 start=2 why=\"quoted\"",
            "restart-failure: holder pid=1 start=2 why=a;b",
            "restart-failure: holder pid=1 start=2  why=double_space",
            "restart-failure: holder pid=1 start=2 path=/home/user",
            "restart-failure: holder pid=1 pid=2 start=2",
            "restart-failure: holder pid=1 start=2 cmdline=x",
            "restart-failure: holder pid=x start=2",
            "restart-failure: holder start=2",
            "restart-failure: holder pid=1 start=2 errno=EACCES",
            "restart-failure: holder pid=1 start=2 comm=sixteen_chars_xx",
            "restart-failure: holder pid=1 start=2 why=",
            "restart-failure: holder pid=1 start=2 why=caf\u{e9}",
            "restart-failure: summary decisions=3",
            "restart-failure: command pid=1 start=2",
            "restart-failure:holder pid=1 start=2",
            "restart-failure: ",
            "error: restart-failure: holder pid=1 start=2",
            "restart-failure: holder pid=1 start=2 why=cwd_unreadable\r",
        ] {
            assert!(!restart_failure_record(bad), "{bad:?}");
        }
        assert!(!restart_failure_record(&format!(
            "restart-failure: holder pid=1 start=2 why={long_value}"
        )));
        assert!(!restart_failure_record(&many), "{many}");
        assert!(!restart_failure_record(&overlong));
    }

    #[test]
    fn restart_records_survive_earlier_matching_noise() {
        // Forty long matching lines would exhaust the 4,000 characters on their own; the
        // records, the cargo stage and a share of the ordinary failure lines all remain.
        let noise = format!(
            "warning: unit-test fixture path failed validation {}\n",
            "n".repeat(310)
        )
        .repeat(40);
        let output = format!(
            "{noise}thread 'main' panicked at tests/native_desktop.rs:1:1:\n{DEADLINE}\n{SUMMARY}\n{HOLDER}\n{SNAPSHOT}\ntask: RECOVERING\nStep 1: exit=101, 533.92s\ntest-fast: step=1 stage=cargo exit=101\n"
        );
        let excerpt = failure_excerpt(&output);
        let lines: Vec<&str> = excerpt.lines().collect();
        assert_eq!(
            &lines[..5],
            [
                "test-fast: step=1 stage=cargo exit=101",
                DEADLINE,
                SUMMARY,
                HOLDER,
                SNAPSHOT
            ]
        );
        assert!(excerpt.chars().count() <= DIAGNOSTIC_CHARS && lines.len() <= DIAGNOSTIC_LINES);
        // The ordinary failures still get the remaining budget (not only the records).
        assert!(lines.len() > 8, "{excerpt}");
        assert!(
            lines[5..].iter().all(|l| l.starts_with("warning:")),
            "{excerpt}"
        );
        assert!(!excerpt.contains("excerpt_overflow"));
        // Without the records the same output is the unchanged excerpt of ordinary lines.
        let plain = failure_excerpt(&noise);
        assert!(plain.lines().all(|l| l.starts_with("warning:")));
        assert_eq!(plain.lines().count(), 13);
    }

    #[test]
    fn hostile_and_overflowing_restart_records_are_counted_never_copied() {
        let mut output = String::new();
        for pid in 0..30 {
            output.push_str(&format!(
                "restart-failure: holder pid={} start={} comm=codex-acp why=cwd_unreadable errno=13\n",
                4000 + pid,
                100 + pid
            ));
            // Exact duplicates are listed once.
            output.push_str(&format!(
                "restart-failure: holder pid={} start={} comm=codex-acp why=cwd_unreadable errno=13\n",
                4000 + pid,
                100 + pid
            ));
        }
        for hostile in [
            "restart-failure: holder pid=1 start=2 comm=/home/user/.ssh/id_rsa",
            "restart-failure: holder pid=1 start=2 why=$(cat_/etc/shadow)",
            "restart-failure: holder pid=1 start=2 token=ghp_secret",
            "restart-failure: /usr/bin/codex-acp --api-key sk-secret",
            "restart-failure: holder pid=9 start=9 why=\u{1b}[31m",
        ] {
            output.push_str(hostile);
            output.push('\n');
        }
        output.push_str("test-fast: step=1 stage=cargo exit=101\n");
        let excerpt = failure_excerpt(&output);
        let records: Vec<&str> = excerpt
            .lines()
            .filter(|l| l.starts_with(RESTART_RECORD_PREFIX))
            .collect();
        assert!(records.len() <= MAX_RESTART_RECORDS, "{excerpt}");
        assert!(records.iter().all(|l| restart_failure_record(l)));
        assert_eq!(
            records[0],
            "restart-failure: holder pid=4000 start=100 comm=codex-acp why=cwd_unreadable errno=13"
        );
        assert_eq!(
            *records.last().unwrap(),
            "restart-failure: excerpt_overflow dropped=19 rejected=5"
        );
        assert_eq!(records.len(), MAX_RESTART_RECORDS);
        assert!(excerpt.starts_with("test-fast: step=1 stage=cargo exit=101\n"));
        for leaked in ["/home", "shadow", "secret", "ghp_", "api-key", "\u{1b}"] {
            assert!(!excerpt.contains(leaked), "{leaked} leaked");
        }
    }

    #[test]
    fn raw_marker_lines_in_panic_context_are_never_emitted() {
        let sentinel = "sk-FAKE0123456789abcdef";
        let raw = format!("restart-failure: holder pid=4001 start=1 why={sentinel}");
        let output = format!(
            "thread 'main' panicked at tests/x.rs:1:1:\n{raw}\nordinary context line\nanother context line\ntest-fast: step=1 stage=cargo exit=101\n"
        );
        let excerpt = failure_excerpt(&output);
        assert!(
            !excerpt.contains("FAKE") && !excerpt.contains("sk-"),
            "{excerpt}"
        );
        assert!(
            excerpt.contains("restart-failure: holder pid=4001 start=1 why=other"),
            "{excerpt}"
        );
        assert!(excerpt.contains("ordinary context line"), "{excerpt}");
        assert!(excerpt.contains("panicked at"), "{excerpt}");
        // Without a priority capture the same lines are ordinary text, unchanged.
        let plain = build_excerpt(&output, None);
        assert!(plain.contains(sentinel), "{plain}");
    }

    #[test]
    fn restart_section_respects_its_budgets_for_every_loss_combination() {
        for records in 0..=30usize {
            for rejects in 0..=5usize {
                let mut output = String::new();
                for pid in 0..records {
                    output.push_str(&format!("restart-failure: holder pid={pid} start=1\n"));
                }
                for r in 0..rejects {
                    output.push_str(&format!("restart-failure: bogus x={r}\n"));
                }
                output.push_str("test-fast: step=1 stage=cargo exit=101\n");
                let excerpt = failure_excerpt(&output);
                let lines: Vec<&str> = excerpt
                    .lines()
                    .filter(|l| l.starts_with(RESTART_RECORD_PREFIX))
                    .collect();
                let chars: usize = lines.iter().map(|l| l.len() + 1).sum();
                let ctx = format!("records={records} rejects={rejects}: {excerpt}");
                assert!(lines.len() <= MAX_RESTART_RECORDS, "{ctx}");
                assert!(chars <= RESTART_EXCERPT_CHARS, "{ctx}");
                assert!(excerpt.chars().count() <= DIAGNOSTIC_CHARS, "{ctx}");
                let lossy = records > MAX_RESTART_RECORDS || rejects > 0;
                if lossy {
                    let listed = records.min(MAX_RESTART_RECORDS - 1);
                    assert_eq!(lines.len(), listed + 1, "{ctx}");
                    assert_eq!(
                        *lines.last().unwrap(),
                        format!(
                            "restart-failure: excerpt_overflow dropped={} rejected={rejects}",
                            records - listed
                        ),
                        "{ctx}"
                    );
                } else {
                    assert_eq!(lines.len(), records, "{ctx}");
                    assert!(!excerpt.contains("excerpt_overflow"), "{ctx}");
                }
            }
        }
    }

    #[test]
    fn verification_lists_restart_records_from_the_capture_even_when_the_raw_text_lost_them() {
        let db = rusqlite::Connection::open_in_memory().unwrap();
        db.execute_batch("CREATE TABLE runtime_requests(task_id, actor, operation, result_json)")
            .unwrap();
        // The raw prefix kept only noise; the capture carried the records.
        let observation = json!({
            "tool_call_ref": "exact-receipt",
            "observation": {
                "stdout": format!("error: {}\n", "n".repeat(500)).repeat(30),
                "stderr": "",
                "test_fast_failures": "test-fast: step=1 stage=cargo exit=101\n",
                "restart_failures": format!("{DEADLINE}\n{HOLDER}\n")
            }
        });
        db.execute(
            "INSERT INTO runtime_requests VALUES ('task', 'native-verifier-output', 'native_command_output', ?)",
            [observation.to_string()],
        )
        .unwrap();
        let checks = [json!({
            "argv": ["scripts/cortex-xtask.sh", "test-fast", "--only", "cargo"],
            "complete": false,
            "exit_code": 1,
            "failure": "command_output_limit",
            "receipt_ref": "exact-receipt"
        })];
        let diagnostics = verification_diagnostics(&db, "task", &checks).unwrap();
        let excerpt = diagnostics[0]["excerpt"].as_str().unwrap();
        assert!(
            excerpt.starts_with(&format!(
                "test-fast: step=1 stage=cargo exit=101\n{DEADLINE}\n{HOLDER}\nerror: "
            )),
            "{excerpt}"
        );
    }

    /// A harmless credential-shaped value that no closed label or integer can carry.
    const SENTINEL: &str = "sk-FAKE0123456789abcdef";

    fn canonical(line: &str) -> Option<String> {
        canonical_restart_record(line, RestartRecordSource::Producer)
    }

    #[test]
    fn records_are_reserialized_from_typed_fields_never_copied() {
        // Format-compatible fields (right alphabet and length) holding the sentinel:
        // every free-text field maps to a closed label, nothing of the input survives.
        for (line, want) in [
            (
                format!("restart-failure: holder pid=4001 start=111 comm={SENTINEL} why={SENTINEL} now={SENTINEL} who={SENTINEL}"),
                None,
            ),
            (
                format!("restart-failure: holder pid=4001 start=111 comm=sk-FAKE0123456 why={SENTINEL} seen=startup_fenced+{SENTINEL} now={SENTINEL} who={SENTINEL}"),
                Some("restart-failure: holder pid=4001 start=111 comm=other why=other seen=startup_fenced now=unknown who=unknown"),
            ),
            (
                format!("restart-failure: deadline what={SENTINEL} state={SENTINEL}"),
                Some("restart-failure: deadline what=unclassified state=unclassified"),
            ),
            (
                format!("restart-failure: deadline what=answered_delivery_after_20s state=task_RECOVERING_{SENTINEL}"),
                Some("restart-failure: deadline what=answered_delivery_after_20s state=task_RECOVERING_other"),
            ),
            (
                format!("restart-failure: summary view={SENTINEL}+registry decisions=3 last=startup:fenced@17"),
                Some("restart-failure: summary view=registry+other decisions=3 last=startup:fenced@17"),
            ),
            (
                format!("restart-failure: snapshot at={SENTINEL} reason=unobservable_{SENTINEL} who={SENTINEL}"),
                Some("restart-failure: snapshot at=other who=unknown reason=unobservable_other"),
            ),
            (
                format!("restart-failure: no_decision reason={SENTINEL}"),
                Some("restart-failure: no_decision reason=other"),
            ),
            (
                format!("restart-failure: log_unreadable reason={SENTINEL} settled_events=unreadable"),
                Some("restart-failure: log_unreadable reason=other settled_events=unreadable"),
            ),
        ] {
            let got = canonical(&line);
            assert_eq!(got.as_deref(), want, "{line}");
            assert!(!got.unwrap_or_default().contains("FAKE"));
        }
        // Numbers are integers: a leading zero is normalized, a sentinel in a number drops it.
        assert_eq!(
            canonical("restart-failure: holder pid=0004001 start=00111 errno=13").as_deref(),
            Some("restart-failure: holder pid=4001 start=111 errno=13")
        );
        for bad in [
            format!("restart-failure: holder pid={SENTINEL} start=1"),
            format!("restart-failure: holder pid=1 start={SENTINEL}"),
            format!("restart-failure: holder pid=1 start=2 errno={SENTINEL}"),
            format!("restart-failure: overflow listed={SENTINEL}"),
            format!("restart-failure: summary view=registry last={SENTINEL}"),
            "restart-failure: holder pid=99999999999999999999999 start=1".to_owned(),
        ] {
            assert_eq!(canonical(&bad), None, "{bad}");
        }
        // A start that could not be observed stays a holder: PID and reason are kept.
        assert_eq!(
            canonical("restart-failure: holder pid=4001 start=unobserved registered=111 why=cwd_unreadable").as_deref(),
            Some("restart-failure: holder pid=4001 start=unobserved registered=111 why=cwd_unreadable")
        );
        assert_eq!(
            canonical(
                "restart-failure: snapshot at=decision pid=4006 who=unknown reason=cwd_unreadable"
            )
            .as_deref(),
            Some(
                "restart-failure: snapshot at=decision pid=4006 who=unknown reason=cwd_unreadable"
            )
        );
    }

    #[test]
    fn malformed_unknown_and_runtime_only_records_are_dropped() {
        for bad in [
            "restart-failure: command pid=1 start=2",
            "restart-failure: holder pid=1",
            "restart-failure: holder pid=1 start=2 comm=sk-FAKE0123456789abcdef",
            "restart-failure: holder pid=1 start=2 secret=x",
            "restart-failure: deadline state=none",
            "restart-failure: summary decisions=1",
            "restart-failure: capture_overflow dropped=1",
            "restart-failure: capture_overflow dropped=0 rejected=0",
            "restart-failure: excerpt_overflow dropped=0 rejected=0",
        ] {
            assert_eq!(canonical(bad), None, "{bad}");
        }
        // The capture's own note passes only from the capture; the excerpt's never does.
        let note = "restart-failure: capture_overflow dropped=3 rejected=2";
        assert_eq!(
            canonical_restart_record(note, RestartRecordSource::Capture).as_deref(),
            Some(note)
        );
        assert!(canonical_restart_record(
            "restart-failure: excerpt_overflow dropped=0 rejected=0",
            RestartRecordSource::Capture
        )
        .is_none());
        assert!(restart_failure_record(
            "restart-failure: excerpt_overflow dropped=0 rejected=0"
        ));
    }

    fn receipt_db(argv: Value, observation: Value) -> (rusqlite::Connection, [Value; 1]) {
        let db = rusqlite::Connection::open_in_memory().unwrap();
        db.execute_batch("CREATE TABLE runtime_requests(task_id, actor, operation, result_json)")
            .unwrap();
        let receipt = json!({"tool_call_ref": "exact-receipt", "observation": observation});
        db.execute(
            "INSERT INTO runtime_requests VALUES ('task', 'native-verifier-output', 'native_command_output', ?)",
            [receipt.to_string()],
        )
        .unwrap();
        let check = json!({"argv": argv, "complete": false, "exit_code": 1, "failure": null,
            "receipt_ref": "exact-receipt"});
        (db, [check])
    }

    #[test]
    fn capture_to_excerpt_never_carries_a_sentinel_from_a_compatible_field() {
        // What the capture retained (typed already) and, separately, what the raw prefix
        // of the same run still holds: a sentinel in an otherwise valid record.
        let raw = format!(
            "restart-failure: holder pid=7 start=8 comm=codex-acp why={SENTINEL} now=alive\n\
             restart-failure: deadline what=restart_signal_deadline state={SENTINEL} failed\n\
             error: ordinary failure\n"
        );
        let captured = canonical(&format!(
            "restart-failure: holder pid=7 start=8 comm=codex-acp why={SENTINEL} now=alive"
        ))
        .unwrap();
        let (db, checks) = receipt_db(
            json!(["scripts/cortex-xtask.sh", "test-fast", "--only", "cargo"]),
            json!({"stdout": raw, "stderr": "", "test_fast_failures":
                "test-fast: step=1 stage=cargo exit=101\n", "restart_failures": format!("{captured}\n")}),
        );
        let diagnostics = verification_diagnostics(&db, "task", &checks).unwrap();
        let excerpt = diagnostics[0]["excerpt"].as_str().unwrap();
        assert_eq!(
            excerpt,
            "test-fast: step=1 stage=cargo exit=101\n\
             restart-failure: holder pid=7 start=8 comm=codex-acp why=other now=alive\n\
             error: ordinary failure\n"
        );
        assert!(!excerpt.contains("FAKE") && !excerpt.contains("sk-"));
    }

    #[test]
    fn only_the_test_fast_capture_promotes_restart_records() {
        let record = "restart-failure: holder pid=7 start=8 comm=codex-acp why=cwd_in_project";
        let observation = json!({"stdout": format!("{record}\nerror: boom\n"), "stderr": "",
            "restart_failures": format!("{record}\n")});
        // Another command, even one whose receipt carries a capture field: ordinary text.
        for argv in [
            json!(["/bin/sh", "-c", "false"]),
            json!(["cargo", "test"]),
            json!(["scripts/other.sh", "test-fast"]),
            json!(["scripts/cortex-xtask.sh", "check-generated"]),
            json!([]),
        ] {
            let (db, checks) = receipt_db(argv.clone(), observation.clone());
            let diagnostics = verification_diagnostics(&db, "task", &checks).unwrap();
            let excerpt = diagnostics[0]["excerpt"].as_str().unwrap();
            assert_eq!(excerpt, "error: boom\n", "{argv}: {excerpt}");
        }
        // test-fast: the capture's record is listed once; the raw prefix line is not copied.
        let (db, checks) = receipt_db(json!(["scripts/cortex-xtask.sh", "test-fast"]), observation);
        let diagnostics = verification_diagnostics(&db, "task", &checks).unwrap();
        assert_eq!(
            diagnostics[0]["excerpt"].as_str().unwrap(),
            format!("{record}\nerror: boom\n")
        );
        // Raw-prefix records without a capture are not promoted either.
        let (db, checks) = receipt_db(
            json!(["scripts/cortex-xtask.sh", "test-fast"]),
            json!({"stdout": format!("{record}\nerror: boom\n"), "stderr": ""}),
        );
        let diagnostics = verification_diagnostics(&db, "task", &checks).unwrap();
        assert_eq!(diagnostics[0]["excerpt"].as_str().unwrap(), "error: boom\n");
        assert!(is_test_fast_argv([
            "/repo/scripts/cortex-xtask.sh",
            "test-fast",
            "--only"
        ]));
        assert!(!is_test_fast_argv(["cortex-xtask.sh"]));
    }

    const FENCE: &str =
        "restart-failure: fence state=fenced last=recheck:fenced@15 named=1 more=0 after=0";
    const LOOK: &str =
        "restart-failure: look pid=4101 registered=200 now=unknown why=stat_unreadable";
    const LATEST: &str = "restart-failure: holder pid=9000 start=779000 why=cwd_in_project seen=recheck_fenced latest=yes";
    const OVERFLOW: &str = "restart-failure: overflow listed=5 not_listed=3 not_named=0";

    fn history(i: usize) -> String {
        format!(
            "restart-failure: holder pid={} start=1 why=cwd_in_project seen=startup_fenced",
            1000 + i
        )
    }

    #[test]
    fn records_rank_decision_evidence_then_latest_holders_then_history_then_counts() {
        let rank = restart_record_rank;
        for decision_bound in [
            DEADLINE,
            SUMMARY,
            FENCE,
            LOOK,
            "restart-failure: no_decision reason=none_logged",
            "restart-failure: log_unreadable reason=errno_13",
        ] {
            assert_eq!(rank(decision_bound), 0, "{decision_bound}");
        }
        assert_eq!(rank(LATEST), 1);
        assert_eq!(rank(&history(0)), 2);
        assert_eq!(rank(HOLDER), 2);
        assert_eq!(rank(OVERFLOW), 3);
        assert_eq!(rank(SNAPSHOT), 3);
        // Not a record: last.
        assert_eq!(
            rank("restart-failure: look pid=0 registered=1 now=alive why=match"),
            u8::MAX
        );
        assert_eq!(rank("error: boom"), u8::MAX);
        // Every look verdict pair the classifier gives is a record; the others are not.
        assert!(restart_failure_record(
            "restart-failure: look pid=1 registered=unknown now=unknown why=pid_mismatch"
        ));
        assert!(!restart_failure_record(
            "restart-failure: look pid=1 registered=1 now=alive why=zombie"
        ));
    }

    /// Contention between the classes in the excerpt: sixteen records, the decision-bound
    /// and the latest-fence ones arriving last, behind eight history holders, a snapshot and
    /// the overflow counts. In arrival order the first eleven would keep none of the evidence
    /// that explains the stall; by priority the excerpt keeps all of it, and loses only the
    /// least important records.
    #[test]
    fn decision_bound_evidence_survives_a_full_excerpt_behind_history_and_incidental_records() {
        let mut records: Vec<String> = (0..8).map(history).collect();
        records.push(OVERFLOW.to_owned());
        records.push(SNAPSHOT.to_owned());
        for late in [DEADLINE, SUMMARY, FENCE, LOOK, LATEST, "restart-failure: holder pid=9001 start=779001 why=cwd_in_project seen=recheck_fenced latest=yes"] {
            records.push(late.to_owned());
        }
        assert_eq!(records.len(), 16);
        // Negative control: the arrival-order selection of the earlier excerpt.
        let by_arrival = &records[..MAX_RESTART_RECORDS - 1];
        assert!(!by_arrival
            .iter()
            .any(|r| r == FENCE || r == LOOK || r == LATEST));
        let output = format!(
            "{}\ntest-fast: step=1 stage=cargo exit=101\n",
            records.join("\n")
        );
        let excerpt = failure_excerpt(&output);
        let lines: Vec<&str> = excerpt
            .lines()
            .filter(|l| l.starts_with(RESTART_RECORD_PREFIX))
            .collect();
        assert_eq!(lines.len(), MAX_RESTART_RECORDS, "{excerpt}");
        for kept in [DEADLINE, SUMMARY, FENCE, LOOK, LATEST] {
            assert!(lines.contains(&kept), "{kept} lost from:\n{excerpt}");
        }
        assert!(excerpt.contains("pid=9001 "), "{excerpt}");
        // The cost falls on the least important: the snapshot and counts first, then the
        // newest history holders; the five oldest history holders remain, in arrival order.
        assert!(
            !lines.contains(&OVERFLOW) && !lines.contains(&SNAPSHOT),
            "{excerpt}"
        );
        assert!(
            lines.contains(&history(4).as_str()) && !lines.contains(&history(5).as_str()),
            "{excerpt}"
        );
        assert_eq!(lines[0], history(0), "records are listed in arrival order");
        assert_eq!(
            *lines.last().unwrap(),
            "restart-failure: excerpt_overflow dropped=5 rejected=0",
            "{excerpt}"
        );
        assert!(excerpt.starts_with("test-fast: step=1 stage=cargo exit=101\n"));
        // The ordinary path is unchanged: records that all fit are listed whole, in order.
        let few = format!("{DEADLINE}\n{FENCE}\n{LOOK}\n{}\n{OVERFLOW}\n", history(0));
        let excerpt = failure_excerpt(&few);
        assert_eq!(
            excerpt,
            format!("{DEADLINE}\n{FENCE}\n{LOOK}\n{}\n{OVERFLOW}\n", history(0))
        );
    }

    #[test]
    fn character_pressure_costs_the_least_important_record_not_the_decision_evidence() {
        // Long holder lines (about 250 bytes) crowd the 2,400-character restart budget.
        let long = |i: usize| {
            format!(
                "restart-failure: holder pid={} start={} registered={} comm=cortex-workspac why=stat_unparseable errno=4294967295 seen=startup_fenced+startup_unreadable+recheck_clear now=unknown who=registered_peer",
                4_000_000_000u64 + i as u64,
                10_000_000_000_000_000_000u64 + i as u64,
                10_000_000_000_000_000_000u64 + i as u64,
            )
        };
        let mut records: Vec<String> = (0..9).map(long).collect();
        records.push(DEADLINE.to_owned());
        records.push(FENCE.to_owned());
        records.push(LOOK.to_owned());
        assert!(
            records.iter().all(|r| restart_failure_record(r)),
            "{records:?}"
        );
        let excerpt = failure_excerpt(&records.join("\n"));
        for kept in [DEADLINE, FENCE, LOOK] {
            assert!(
                excerpt.lines().any(|l| l == kept),
                "{kept} lost from:\n{excerpt}"
            );
        }
        let restart_chars: usize = excerpt
            .lines()
            .filter(|l| l.starts_with(RESTART_RECORD_PREFIX))
            .map(|l| l.len() + 1)
            .sum();
        assert!(restart_chars <= RESTART_EXCERPT_CHARS, "{excerpt}");
        assert!(excerpt.chars().count() <= DIAGNOSTIC_CHARS);
        assert!(excerpt.contains("excerpt_overflow dropped="), "{excerpt}");
        // Only holders were lost.
        assert!(
            excerpt.contains("pid=4000000000 ") && !excerpt.contains("pid=4000000008 "),
            "{excerpt}"
        );
    }

    #[test]
    fn admission_keeps_the_first_of_a_priority_and_lets_a_more_important_record_displace_the_least()
    {
        let (mut kept, mut ranks) = (Vec::new(), Vec::new());
        let mut admit = |record: &str| {
            admit_restart_record(
                &mut kept,
                &mut ranks,
                record.to_owned(),
                MAX_RESTART_RECORDS,
            )
        };
        for i in 0..MAX_RESTART_RECORDS {
            assert_eq!(admit(&history(i)), RestartAdmission::Kept);
        }
        // An exact duplicate costs nothing; an equal-priority newcomer is dropped (the first
        // to arrive stay); a lower one is dropped.
        assert_eq!(admit(&history(3)), RestartAdmission::Duplicate);
        assert_eq!(admit(&history(40)), RestartAdmission::Dropped);
        assert_eq!(admit(SNAPSHOT), RestartAdmission::Dropped);
        // A more important record displaces the latest of the least important kept ones,
        // and the next displaces the one before it.
        assert_eq!(admit(LOOK), RestartAdmission::Displaced);
        assert_eq!(admit(FENCE), RestartAdmission::Displaced);
        assert_eq!(admit(LATEST), RestartAdmission::Displaced);
        // Decision-bound records are never displaced by a flood of lesser ones.
        for i in 100..140 {
            assert_eq!(admit(&history(i)), RestartAdmission::Dropped);
        }
        assert_eq!(admit(OVERFLOW), RestartAdmission::Dropped);
        let _ = admit;
        assert_eq!(kept.len(), MAX_RESTART_RECORDS);
        assert_eq!(kept.len(), ranks.len());
        assert_eq!(&kept[MAX_RESTART_RECORDS - 3..], [LOOK, FENCE, LATEST]);
        assert_eq!(kept[0], history(0));
        assert_eq!(kept[MAX_RESTART_RECORDS - 4], history(8));
        assert!(!kept.contains(&history(9)));
        // A full set of decision-bound records keeps the first to arrive.
        let (mut kept, mut ranks) = (Vec::new(), Vec::new());
        for i in 0..MAX_RESTART_RECORDS + 3 {
            let look = format!(
                "restart-failure: look pid={} registered=1 now=alive why=match",
                4000 + i
            );
            let admission = admit_restart_record(&mut kept, &mut ranks, look, MAX_RESTART_RECORDS);
            assert_eq!(admission == RestartAdmission::Kept, i < MAX_RESTART_RECORDS);
        }
    }
}

fn verification_failure_key(
    db: &Transaction<'_>,
    task: &str,
    checks: &[Value],
) -> CoreResult<String> {
    let mut failing = Vec::new();
    for check in checks {
        if check["complete"] == true && check["exit_code"] == 0 {
            continue;
        }
        let output: Option<String> = db
            .query_row(
                "SELECT coalesce(json_extract(result_json,'$.observation.stdout'),'')||char(10)||
                        coalesce(json_extract(result_json,'$.observation.stderr'),'')
                 FROM runtime_requests WHERE task_id=? AND actor='native-verifier-output'
                 AND operation='native_command_output' AND json_extract(result_json,'$.tool_call_ref')=? LIMIT 1",
                (task, check["receipt_ref"].as_str().unwrap_or("")),
                |r| r.get(0),
            )
            .optional()?;
        let tail = normalized_tail(output.as_deref().unwrap_or(""), 2048);
        failing.push(json!([
            check["argv"],
            check["exit_code"],
            check["failure"],
            crate::digest(tail.as_bytes())
        ]));
    }
    Ok(crate::digest(json!(failing).to_string().as_bytes()))
}
fn normalized_tail(text: &str, limit: usize) -> String {
    let mut out = String::new();
    for word in text.split_whitespace() {
        let word = word.to_lowercase();
        let masked: String = if word.starts_with('/') {
            "/p".into()
        } else {
            let mut m = String::new();
            let mut run = String::new();
            let flush = |run: &mut String, m: &mut String| {
                if run.len() >= 6 {
                    m.push('#');
                } else {
                    m.extend(
                        run.chars()
                            .map(|c| if c.is_ascii_digit() { '0' } else { c }),
                    );
                }
                run.clear();
            };
            for c in word.chars() {
                if c.is_ascii_hexdigit() {
                    run.push(c);
                } else {
                    flush(&mut run, &mut m);
                    m.push(c);
                }
            }
            flush(&mut run, &mut m);
            m
        };
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(&masked);
    }
    let mut start = out.len().saturating_sub(limit);
    while !out.is_char_boundary(start) {
        start += 1;
    }
    out[start..].to_owned()
}
pub fn record_verification_tx(
    db: &Transaction<'_>,
    task: &str,
    receipt_keys: &[String],
    snapshot: &EvidenceSnapshot,
) -> CoreResult<bool> {
    record_verification(db, task, receipt_keys, snapshot, None)
}

/// A later environmental block leaves the remaining commands owed. Keep the
/// earlier command evidence and route its observed failure normally.
pub fn record_verification_failure_before_environment_tx(
    db: &Transaction<'_>,
    task: &str,
    receipt_keys: &[String],
    snapshot: &EvidenceSnapshot,
    environment: &Value,
) -> CoreResult<()> {
    record_verification(db, task, receipt_keys, snapshot, Some(environment)).map(|_| ())
}

fn record_verification(
    db: &Transaction<'_>,
    task: &str,
    receipt_keys: &[String],
    snapshot: &EvidenceSnapshot,
    environment: Option<&Value>,
) -> CoreResult<bool> {
    let (state, revision) = domain::task_tx(db, task)?;
    if state != TaskState::Verifying {
        return refuse("verification_not_expected");
    }
    let binding = verification_binding_tx(db, task)?;
    let (review_event, reviewed) = (binding.review, binding.digest);
    if reviewed != bound_digest_tx(db, task, snapshot)? {
        return refuse("verification_review_revision_changed");
    }
    require_reused_comparisons(db, task, snapshot)?;
    let plan: String = db.query_row(
        "SELECT plan_json FROM runtime_tasks WHERE task_id=?",
        [task],
        |r| r.get(0),
    )?;
    let plan: Value = serde_json::from_str(&plan)?;
    let deferred = plan::reviewed_deferred_outcomes(db, task, revision, review_event)?;
    let ordered_verification = binding.owner_close.is_none()
        && (!deferred.is_empty()
            || !plan::after_verification(&plan).is_empty()
            || plan::verified_outcomes_pending(db, task)?);
    if binding.owner_close.is_none()
        && deferred.is_empty()
        && !plan::after_verification(&plan).is_empty()
    {
        return refuse("completion_review_missing");
    }
    if ordered_verification {
        let approved: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM runtime_events e JOIN runtime_nodes n
                ON n.task_id=e.task_id AND n.assignment_ref=json_extract(e.payload_json,'$.assignment_ref')
              WHERE e.task_id=? AND e.id=? AND e.actor='runtime' AND e.type='WORKER_COMPLETED'
                AND n.revision=? AND n.stage='review' AND n.status='completed'
                AND json_extract(n.result_json,'$.verdict')='APPROVE')",
            (task, review_event, revision), |row| row.get(0),
        )?;
        if !approved {
            return refuse("completion_review_missing");
        }
    }
    let commands = verification_commands(db, task, &plan)?
        .into_iter()
        .map(|argv| json!(argv))
        .collect::<Vec<_>>();
    if commands.is_empty() && binding.owner_close.is_none() {
        return refuse("verification_commands_missing");
    }
    let peer_commands = super::peer_verification::outstanding(db, task)?;
    if peer_commands.iter().any(|argv| !commands.contains(argv)) {
        return refuse("automatic_required_check_missing");
    }
    let mut checks = Vec::new();
    let mut ids = BTreeSet::new();
    let mut passed = commands.len() == receipt_keys.len();
    let mut unresolved = Vec::new();
    let mut complete_receipts = passed;
    let mut unconfirmed = Vec::new();
    let mut observed_failure = false;
    let mut verified_handoff_receipts = Vec::new();
    // Receipts name their commands in plan order; after a targeted verification repair
    // the runtime runs the previously failed commands first and may stop at the first
    // repeated failure, so the retained receipts are an ordered subset of the commands.
    // Only every command, each with its own passing receipt, is a pass.
    let mut matched = vec![false; commands.len()];
    let mut last_slot: Option<usize> = None;
    let epoch: i64 = db.query_row(
        "SELECT epoch FROM task_owners WHERE task_id=?",
        [task],
        |r| r.get(0),
    )?;
    for key in receipt_keys {
        let s:Option<String>=db.query_row("SELECT result_json FROM runtime_requests WHERE task_id=? AND actor='runtime-verifier'
            AND request_key=? AND operation='verification_command'",(task,key),|r|r.get(0)).optional()?;
        let v: Value =
            serde_json::from_str(&s.ok_or(CoreError::Refused("verification_receipt_missing"))?)?;
        let receipt = v["receipt_ref"]
            .as_str()
            .ok_or(CoreError::Refused("verification_receipt_missing"))?;
        if !ids.insert(receipt.to_owned()) {
            return refuse("verification_receipt_replayed");
        }
        let reused: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM runtime_events e, json_each(e.payload_json,'$.checks') c
            WHERE e.task_id=? AND e.type IN ('VERIFICATION_PASSED','VERIFICATION_FAILED')
            AND json_extract(c.value,'$.receipt_ref')=?)",
            (task, receipt),
            |r| r.get(0),
        )?;
        if reused {
            return refuse("verification_receipt_replayed");
        }
        let sealed = v["argv"][0] == "cortex-verify-container";
        let slot = commands
            .iter()
            .enumerate()
            .find(|(i, argv)| {
                !matched[*i] && last_slot.is_none_or(|last| *i > last) && **argv == v["argv"]
            })
            .map(|(i, _)| i);
        if let Some(s) = slot {
            matched[s] = true;
            last_slot = Some(s);
        }
        let bound_receipt = v["complete"] == true
            && (!sealed || immutable_source_matches(snapshot, &v["source_evidence"]))
            && (v["source_evidence"]["kind"] != "isolated_file_copy"
                || slot
                    .and_then(|index| {
                        serde_json::from_value::<Vec<String>>(commands[index].clone()).ok()
                    })
                    .is_some_and(|argv| {
                        isolated_file_matches(&argv, snapshot, &v["source_evidence"])
                    }))
            && v["exit_code"].as_i64().is_some()
            && v["failure"].is_null()
            && v["signal"].is_null()
            && v["revision"] == revision
            && v["revision_digest"] == reviewed
            && v["review_event"] == json!(review_event)
            && v["owner_close_event"] == json!(binding.owner_close)
            && v["owner_epoch"] == epoch
            && slot.is_some()
            && crate::workspace::worktrees::receipt_matches(db, task, &v, true)?
            && (v.get("checkout").is_none() || v["task"] == task);
        let untruncated = v["truncated"] != true && v["output_truncated"] != true;
        observed_failure |= bound_receipt
            && untruncated
            && v["exit_code"]
                .as_i64()
                .is_some_and(|code| (1..126).contains(&code));
        complete_receipts &= bound_receipt
            && untruncated
            && v["exit_code"]
                .as_i64()
                .is_some_and(|code| (0..126).contains(&code));
        if !bound_receipt || !untruncated {
            unconfirmed.push(json!({"argv":v["argv"],"receipt_ref":receipt,
                "bound":bound_receipt,"complete":v["complete"],"exit_code":v["exit_code"],
                "failure":v["failure"],"signal":v["signal"],"output_truncated":!untruncated}));
        }
        let mut valid = bound_receipt && untruncated && v["exit_code"] == 0;
        if peer_commands.contains(&v["argv"]) {
            valid = valid && super::peer_verification::retained_peer_pass(db, task, &v)?;
            if valid {
                verified_handoff_receipts.push(receipt.to_owned());
            }
        }
        if !valid {
            passed = false;
            unresolved.extend(slot.and_then(|s| commands.get(s)).cloned());
        }
        checks.push(v);
    }
    let mut verification = json!({"revision":revision,"revision_digest":reviewed,"review_event":review_event,"checks":checks});
    if let Some(environment) = environment {
        if !observed_failure
            || receipt_keys.len() >= commands.len()
            || !commands
                .iter()
                .enumerate()
                .any(|(i, argv)| !matched[i] && *argv == environment["argv"])
        {
            return refuse("verification_receipt_missing");
        }
        verification["environment_blocker"] = environment.clone();
    }
    if passed && binding.owner_close.is_none() {
        verification["reviewed_task_files"] = verified_task_files(db, task, snapshot)?;
        if let Some(selection) = comparison_selection(db, task)? {
            if selection["retained_comparisons"]
                .as_array()
                .is_some_and(|links| !links.is_empty())
            {
                verification["retained_comparisons"] = selection["retained_comparisons"].clone();
                verification["previous_verification_event"] =
                    selection["previous_verification_event"].clone();
            }
        }
    }
    if !checks.is_empty()
        && checks
            .iter()
            .all(|check| check["source_evidence"]["kind"] == "live_checkout")
    {
        verification["source_evidence"] = json!({"kind":"live_checkout"});
    }
    if passed {
        verification["owner_epoch"] = json!(epoch);
        if !verified_handoff_receipts.is_empty() {
            verification["verified_handoff_receipts"] = json!(verified_handoff_receipts);
        }
        if let Some(plan) = review_event
            .map(|event| super::sprint_planning::approved_plan_event(db, task, event))
            .transpose()?
            .flatten()
        {
            verification["runtime"] = json!("sprint_plan");
            verification["plan_event"] = json!(plan);
        }
    }
    if let Some(answer) = binding.owner_close {
        verification["owner_close_event"] = json!(answer);
        if let Some((_, close)) = owner_close_binding_tx(db, task)? {
            verification["previous_verification_event"] =
                close["previous_verification_event"].clone();
            verification["reused_checks"] = close["reused_checks"].clone();
        }
    }
    // Preserve the checkout observed for review and drift comparison separately.
    // Only the source evidence of an enforced snapshot identifies command inputs.
    if !(snapshot.incomplete || snapshot.metadata_only || snapshot.cap_reached) {
        if let Some(checkout) = snapshot.project_digest.as_deref() {
            verification["observed_checkout_digest"] = json!(checkout);
            if passed
                && !checks.is_empty()
                && checks.iter().all(|check| {
                    check["source_evidence"]["kind"] == "immutable_snapshot"
                        && check["source_evidence"]["source_digest"] == checkout
                })
            {
                verification["source_evidence"] = json!({
                    "kind":"immutable_snapshot","source_digest":checkout,
                });
            }
        }
    }
    if !passed {
        if !unconfirmed.is_empty() || (!observed_failure && matched.contains(&false)) {
            verification["incomplete_observations"] = json!({
                "observations":unconfirmed,
                "commands":commands.iter().enumerate().filter(|(index, _)| !matched[*index])
                    .map(|(_, argv)| argv).collect::<Vec<_>>(),
            });
        }
        unresolved.extend(
            commands
                .iter()
                .enumerate()
                .filter(|(i, _)| !matched[*i])
                .map(|(_, argv)| argv.clone()),
        );
        verification["unresolved_commands"] = json!(unresolved);
    }
    if !passed && super::automatic::enabled(db, task)? {
        verification["commands"] = json!(commands);
    }
    if !passed {
        let checks = verification["checks"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        verification["failure_key"] = json!(verification_failure_key(db, task, &checks)?);
        // The scenario that failed inside each command (the failing test and a stable
        // marker): the identity of a repeated failure, kept across plans and retries.
        let scenarios = super::diagnosis::scenario_records(db, task, &checks)?;
        if !scenarios.is_empty() {
            verification["failure_scenarios"] = json!(scenarios);
        }
        // Observed resource signals and command output shapes.
        let classes = super::verification_repair::failure_classes(db, task, &checks)?;
        let mut pressure = Vec::new();
        for (check, class) in checks
            .iter()
            .filter(|c| !(c["complete"] == true && c["exit_code"] == 0))
            .zip(&classes)
        {
            if class["class"] == "memory_pressure" {
                if let Some(pair) =
                    super::verification_repair::memory_rerun_evidence(db, task, check)?
                {
                    pressure.push(pair);
                }
            }
        }
        if !pressure.is_empty() {
            // A different snapshot after diagnosis still owes the whole suite.
            verification["memory_pressure_reruns"] = json!(pressure);
            verification["commands"] = json!(commands);
        }
        let mut diagnostics = verification_diagnostics(db, task, &checks)?;
        for diagnostic in &mut diagnostics {
            if let Some(class) = classes.iter().find(|c| c["argv"] == diagnostic["argv"]) {
                diagnostic["class"] = class["class"].clone();
            }
        }
        if !diagnostics.is_empty() {
            verification["diagnostics"] = json!(diagnostics);
        }
        if !classes.is_empty() {
            verification["failure_classes"] = json!(classes);
        }
    }
    let verification_event = event_tx(
        db,
        task,
        if passed {
            "VERIFICATION_PASSED"
        } else {
            "VERIFICATION_FAILED"
        },
        verification.clone(),
    )?;
    if passed {
        if (ordered_verification || verification.get("retained_comparisons").is_some())
            && !retained_verification_pass(db, task, verification_event, &verification)?
        {
            return refuse("verification_receipt_missing");
        }
        if !deferred.is_empty() && binding.owner_close.is_none() {
            event_tx(
                db,
                task,
                "VERIFIED_OUTCOMES_PENDING",
                json!({
                    "revision":revision,"review_event":review_event,"verification_event":verification_event,
                    "revision_digest":reviewed,"outcomes":deferred,
                }),
            )?;
            if !domain::return_to_coordinator_tx(db, task, "verified_outcomes_pending")? {
                domain::stop_tx(db, task, "verified_outcomes_pending")?;
            }
            return Ok(true);
        }
        let target = if binding.owner_close.is_some() {
            TaskState::AnswerReady
        } else {
            TaskState::Reconciling
        };
        domain::state_tx(db, task, target, None)?;
    } else {
        // A transfer can settle only a complete set of observations with no
        // ordered delivery depending on a pass. A review waiver does not
        // independently certify the source task's work.
        let approved: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM runtime_events e JOIN runtime_nodes n ON n.task_id=e.task_id
               AND n.assignment_ref=json_extract(e.payload_json,'$.assignment_ref')
             WHERE e.task_id=? AND e.id=? AND n.revision=?
               AND e.actor='runtime' AND e.type='WORKER_COMPLETED'
               AND n.stage='review' AND n.role='worker-code-reviewer' AND n.status='completed'
               AND json_extract(n.result_json,'$.verdict')='APPROVE'
               AND json_extract(e.payload_json,'$.result.verdict')='APPROVE')",
            (task, review_event, revision), |r| r.get(0),
        )?;
        if complete_receipts
            && verification["memory_pressure_reruns"].is_null()
            && !ordered_verification
            && plan::after_verification(&plan).is_empty()
            && !plan::verified_outcomes_pending(db, task)?
            && (approved || binding.owner_close.is_some())
            && !snapshot.metadata_only
            && !snapshot.incomplete
            && !snapshot.cap_reached
        {
            let handoffs = super::peer_verification::transfer_tx(
                db,
                task,
                verification_event,
                &verification,
                snapshot,
            )?;
            let disposition = if !handoffs.is_empty() {
                event_tx(
                    db,
                    task,
                    "VERIFICATION_HANDOFF_RECORDED",
                    json!({"revision":revision,"verification_event":verification_event,"handoffs":handoffs}),
                )?;
                true
            } else if let Some(answer) = binding.owner_close {
                let owner_answer: Option<i64> = db.query_row(
                    "SELECT json_extract(payload_json,'$.owner_finish_answer_event') FROM runtime_events
                     WHERE task_id=? AND id=? AND type='ANSWER_SUBMITTED'",
                    (task, answer), |r| r.get(0),
                )?;
                match owner_answer {
                    Some(owner_answer)
                        if super::reconciliation::owner_close_as_is(db, task, owner_answer)? =>
                    {
                        event_tx(
                            db,
                            task,
                            "VERIFICATION_OWNER_CLOSE_RECORDED",
                            json!({"revision":revision,"verification_event":verification_event,
                                "owner_answer_event":owner_answer,"owner_close_event":answer}),
                        )?;
                        true
                    }
                    _ => false,
                }
            } else {
                false
            };
            if disposition {
                let target = if binding.owner_close.is_some() {
                    TaskState::AnswerReady
                } else {
                    TaskState::Reconciling
                };
                domain::state_tx(db, task, target, None)?;
                return Ok(false);
            }
        }
        if binding.owner_close.is_some() {
            db.execute(
                "UPDATE runtime_tasks SET synthesis=NULL WHERE task_id=?",
                [task],
            )?;
        }
        // File locations are diagnostic hints. The coordinator chooses any
        // follow-up work through the existing plan and assignment gates.
        if binding.owner_close.is_none()
            || verification.get("incomplete_observations").is_some()
            || verification["memory_pressure_reruns"].is_array()
        {
            super::verification_repair::record_diagnosis_tx(
                db,
                task,
                revision,
                verification_event,
                &verification,
            )?;
        }
        // A scenario that fails a second time owes a diagnosis before another fix is
        // chosen: the next accepted plan starts with a read-only diagnostic worker
        // (`diagnosis`). History is the whole task, so a new plan or a retry keeps it.
        let diagnosis_owed =
            super::diagnosis::record_required_tx(db, task, revision, verification_event)?;
        // The same check failing again on the same project state cannot be fixed by
        // another identical plan. Request a changed strategy (`no_progress`). A diagnosis
        // that this failure just made owed gets its own cycle first; the guard stays
        // armed for the next failure.
        if binding.owner_close.is_none()
            && diagnosis_owed.is_none()
            && super::no_progress::guard_tx(db, task, verification_event)?
        {
            return Ok(false);
        }
        // Each rung of the strategy ladder gets its own direct repairs: past them the
        // stop is a continuation that changes approach (escalated routes, the senior
        // consultant, another role), never a stop for the owner.
        let failures: i64 = db.query_row(
            // A failure that already received a targeted repair has its own budget
            // (`verification_repair::MAX_TARGETED_REPAIRS`) and is not a replan.
            "SELECT count(*) FROM runtime_events WHERE task_id=?1 AND type='VERIFICATION_FAILED'
             AND id>coalesce((SELECT max(id) FROM runtime_events WHERE task_id=?1
                 AND type IN ('AUTOMATIC_RESUMED','TASK_REOPENED')),0)
             AND id NOT IN (SELECT json_extract(payload_json,'$.verification_event')
                 FROM runtime_events WHERE task_id=?1 AND type='VERIFICATION_REPAIR_ASSIGNED')",
            [task],
            |r| r.get(0),
        )?;
        // Every failure carries its normalized identity (`failure_key`): the strategy
        // ladder's per-fingerprint rung choice and backoff (`automatic::stop_tx`) see
        // the same failure repeated across rungs; a rung's own direct repairs stay.
        // The exclusive rerun already tested the isolated command. A second
        // failure on another snapshot needs a decision before editing again.
        let recurring_pressure = verification["memory_pressure_reruns"]
            .as_array()
            .is_some_and(|pairs| {
                pairs
                    .iter()
                    .any(|pair| pair["previous_failure_event"].is_i64())
            });
        if failures <= MAX_VERIFICATION_REPAIRS as i64 && !recurring_pressure {
            domain::state_tx(db, task, TaskState::Planning, None)?;
        } else {
            domain::stop_tx(db, task, "verification_failed")?;
        }
    }
    Ok(passed)
}
pub fn submit_answer_tx(db: &Transaction<'_>, task: &str, text: &str) -> CoreResult<()> {
    if domain::task_tx(db, task)?.0 != TaskState::Planning || text.trim().is_empty() {
        return refuse("direct_answer_not_allowed");
    }
    let Some(ground) = super::reconciliation::informational_grounds(db, task)? else {
        return refuse("direct_answer_not_allowed");
    };
    db.execute(
        "UPDATE runtime_tasks SET synthesis=? WHERE task_id=?",
        (text, task),
    )?;
    event_tx(
        db,
        task,
        "ANSWER_SUBMITTED",
        json!({"text":text,"strategy":{"mode":crate::strategy::Mode::Direct.name(),"ground":ground}}),
    )?;
    domain::state_tx(db, task, TaskState::AnswerReady, None)
}
/// Older format-12 events retain the individual receipts only.
pub(super) fn unresolved_commands(failure: &Value, planned: &Value) -> Vec<Value> {
    if let Some(commands) = failure["unresolved_commands"].as_array() {
        return commands.clone();
    }
    if let Some(commands) = failure["commands"]
        .as_array()
        .or_else(|| planned.as_array())
    {
        return commands
            .iter()
            .enumerate()
            .filter(|(index, argv)| {
                let check = &failure["checks"][*index];
                check["complete"] != true
                    || check["exit_code"] != 0
                    || &check["argv"] != *argv
                    || check["revision"] != failure["revision"]
                    || check["revision_digest"] != failure["revision_digest"]
                    || check["review_event"] != failure["review_event"]
            })
            .map(|(_, argv)| argv.clone())
            .collect();
    }
    failure["checks"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|c| c["exit_code"] != 0 || c["complete"] != true)
        .map(|c| c["argv"].clone())
        .collect()
}

/// Carry open verification failures across repair plans. A replacement under
/// verification_submit may still be acknowledged through the existing owner
/// question route, but answering a retry prompt never waives an undropped check.
fn outstanding_commands(
    db: &rusqlite::Connection,
    task: &str,
    include_retained: bool,
    settled_failure: Option<i64>,
) -> CoreResult<Vec<Value>> {
    let mut stmt = db.prepare("SELECT id,type,payload_json FROM runtime_events WHERE task_id=?
        AND type IN ('VERIFICATION_FAILED','VERIFICATION_ENVIRONMENT_WAIT','VERIFICATION_REVISED','VERIFICATION_PASSED','USER_QUESTION_REQUESTED','USER_ANSWER_RECEIVED','TASK_REOPENED','OWNER_SCOPE_REDUCTION_APPLIED') ORDER BY id")?;
    let rows = stmt.query_map([task], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
        ))
    })?;
    // Only an explicitly dropped command has a removal event that an owner may resolve.
    let mut outstanding: BTreeMap<String, (Value, Option<i64>)> = BTreeMap::new();
    let mut questions = BTreeMap::new();
    for row in rows {
        let (id, kind, raw) = row?;
        let v: Value = serde_json::from_str(&raw)?;
        match kind.as_str() {
            // Explicit owner rework starts a new cycle: checks owed by the closed one do
            // not bind its first plan.
            "TASK_REOPENED" => {
                if v["origin"] == "owner_rework" {
                    outstanding.clear();
                }
            }
            "VERIFICATION_FAILED" if include_retained && Some(id) != settled_failure => {
                // Older runs may have stopped before every planned argv got a receipt.
                let planned = if v["unresolved_commands"].is_null() && v["commands"].is_null() {
                    let raw: Option<String> = db.query_row(
                        "SELECT coalesce(json_extract(payload_json,'$.plan.verification'),json_extract(payload_json,'$.verification'),'null')
                         FROM runtime_events WHERE task_id=? AND id<? AND type IN ('PLAN_ACCEPTED','VERIFICATION_REVISED')
                         ORDER BY id DESC LIMIT 1", (task,id), |r|r.get(0)).optional()?;
                    serde_json::from_str(raw.as_deref().unwrap_or("null"))?
                } else {
                    Value::Null
                };
                let mut owed = unresolved_commands(&v, &planned);
                if v["memory_pressure_reruns"].is_array() {
                    owed.extend(v["commands"].as_array().into_iter().flatten().cloned());
                }
                for argv in owed {
                    outstanding.insert(argv.to_string(), (argv, None));
                }
            }
            "VERIFICATION_ENVIRONMENT_WAIT"
                if include_retained
                    && v["technical_consultation"] == true
                    && v["owner_question"].is_null() =>
            {
                let unchecked = v["remaining_commands"].as_array().into_iter().flatten();
                for argv in std::iter::once(&v["argv"])
                    .chain(unchecked)
                    .filter(|argv| argv.is_array())
                {
                    outstanding.insert(argv.to_string(), (argv.clone(), None));
                }
            }
            super::scope_reduction::APPLIED => {
                for argv in v["retired_verification"].as_array().into_iter().flatten() {
                    outstanding.remove(&argv.to_string());
                }
            }
            "VERIFICATION_REVISED" => {
                for s in v["superseded"].as_array().into_iter().flatten() {
                    outstanding.remove(&s["argv"].to_string());
                }
                for argv in v["dropped_failed"].as_array().into_iter().flatten() {
                    outstanding.insert(argv.to_string(), (argv.clone(), Some(id)));
                }
            }
            "VERIFICATION_PASSED" => {
                for c in v["checks"].as_array().into_iter().flatten() {
                    if c["complete"] == true && c["exit_code"] == 0 {
                        outstanding.remove(&c["argv"].to_string());
                    }
                }
            }
            // Clarifying delivery input does not waive a mandatory check.
            "USER_QUESTION_REQUESTED"
                if v["scope_reduction"].is_null() && v["delivery_input"] != true =>
            {
                if let Some(question) = v["question_id"].as_str() {
                    questions.insert(question.to_owned(), id);
                }
            }
            "USER_ANSWER_RECEIVED" => {
                if let Some(asked) = v["question_id"].as_str().and_then(|q| questions.remove(q)) {
                    outstanding
                        .retain(|_, (_, removed)| !removed.is_some_and(|event| event < asked));
                }
            }
            _ => {}
        }
    }
    Ok(outstanding.into_values().map(|(argv, _)| argv).collect())
}

pub fn dropped_failures_tx(db: &Transaction<'_>, task: &str) -> CoreResult<Vec<Value>> {
    outstanding_commands(db, task, false, None)
}

/// Failed or dropped verification commands still owed, less those the owner accepted
/// as disclosed unverified limits after a loop question
/// (`automatic::owner_accepted_commands`): a repair plan may leave those out and
/// they do not hold completion, but they stay gaps of the final result
/// (`reconciliation::gaps` reads their `LOOP_BROKEN.limits`) and are never a pass.
pub(super) fn unaccepted_commands(db: &rusqlite::Connection, task: &str) -> CoreResult<Vec<Value>> {
    unaccepted_commands_for_completion(db, task, None)
}

fn unaccepted_commands_for_completion(
    db: &rusqlite::Connection,
    task: &str,
    settled_failure: Option<i64>,
) -> CoreResult<Vec<Value>> {
    let accepted = super::automatic::owner_accepted_commands(db, task)?;
    Ok(outstanding_commands(db, task, true, settled_failure)?
        .into_iter()
        .filter(|argv| !accepted.contains(argv))
        .collect())
}
/// Coordinator turns that carry the task's retained-state capsule, whose
/// constraints list every owner message the former runtime stored as a
/// `task_events` row: a turn of one of these kinds after a message delivered it.
const CAPSULE_TURNS: &str = "'PLAN_ACCEPTED','NATIVE_COORDINATOR_CONTINUED','SYNTHESIS_SUBMITTED','REPLAN_REQUEST_ACCEPTED'";
/// Owner messages and clarifications the former runtime stored as `task_events`
/// rows were never consumed by this runtime, which records owner messages as
/// `USER_STEERING` and lists those rows in every coordinator's capsule instead.
/// One that a later coordinator turn carried (`CAPSULE_TURNS`) has been delivered:
/// it is marked consumed (`runtime:recovery_capsule`), so it no longer holds
/// completion (an AI-Frontier store held a task's completion on a message from
/// 2026-10-05 through three passed verifications). One no coordinator has seen yet
/// still holds it and is named by `pending_input_tx`.
pub fn settle_delivered_legacy_input_tx(db: &Transaction<'_>, task: &str) -> CoreResult<usize> {
    Ok(db.execute(
        &format!(
            "UPDATE task_events SET consumed_by='runtime:recovery_capsule',delivered_at=coalesce(delivered_at,?2)
             WHERE task_id=?1 AND event_type IN ('user_message','coordinator_clarification')
             AND consumed_by IS NULL AND superseded=0 AND EXISTS(SELECT 1 FROM runtime_events e
                WHERE e.task_id=task_events.task_id AND e.type IN ({CAPSULE_TURNS})
                AND julianday(e.created_at)>julianday(task_events.created_at))"
        ),
        (task, crate::now()),
    )?)
}
/// What holds completion as `completion_pending_input`, each item named: open
/// questions, owner messages not yet applied or delivered, open waits and a former
/// runtime's owner message no coordinator turn has carried yet. Empty when nothing
/// does.
pub fn pending_input_tx(db: &rusqlite::Connection, task: &str) -> CoreResult<Vec<Value>> {
    let mut items = Vec::new();
    let questions = db
        .prepare("SELECT id FROM pending_questions WHERE task_id=? AND status='open'")?
        .query_map([task], |r| r.get::<_, String>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    for id in questions {
        items.push(json!({"kind":"open_question","id":id}));
    }
    let legacy = db
        .prepare(
            "SELECT id,event_type,created_at FROM task_events WHERE task_id=?
             AND event_type IN ('user_message','coordinator_clarification') AND consumed_by IS NULL AND superseded=0",
        )?
        .query_map([task], |r| {
            Ok(json!({"kind":"undelivered_message","source":"task_events","id":r.get::<_,i64>(0)?,
                "type":r.get::<_,String>(1)?,"recorded_at":r.get::<_,String>(2)?}))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    items.extend(legacy);
    for message in super::steering::pending(db, task)? {
        items.push(json!({"kind":"pending_steering","message":message}));
    }
    for message in super::steering::undelivered(db, task)? {
        items.push(json!({"kind":"undelivered_steering","message":message}));
    }
    for wait in waits::projection_tx(db, task)? {
        if ["open", "ready", "resuming"].contains(&wait["status"].as_str().unwrap_or("")) {
            items.push(json!({"kind":"open_wait","id":wait["id"],"status":wait["status"]}));
        }
    }
    Ok(items)
}

/// Rejoin the disposition to the exact failed run, its request receipts, and
/// the reciprocal receiver event. A later plan, run, or unmatched link cannot
/// use this disposition to finish.
fn settled_verification_failure(
    db: &Connection,
    task: &str,
    event: i64,
    failure: &Value,
    binding: &VerificationBinding,
) -> CoreResult<Option<Value>> {
    let rows = db.prepare(
        "SELECT type,payload_json FROM runtime_events WHERE task_id=?1 AND id>?2 AND actor='runtime'
          AND type IN ('VERIFICATION_HANDOFF_RECORDED','VERIFICATION_OWNER_CLOSE_RECORDED')
          AND json_extract(payload_json,'$.verification_event')=?2 ORDER BY id LIMIT 2",
    )?.query_map((task, event), |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
        .collect::<Result<Vec<_>, _>>()?;
    let [(kind, raw)] = rows.as_slice() else {
        return Ok(None);
    };
    let disposition: Value = serde_json::from_str(raw)?;
    let (_, revision) = domain::task_tx(db, task)?;
    if disposition["revision"] != revision || failure["revision"] != revision {
        return Ok(None);
    }
    let (plan, epoch): (String, i64) = db.query_row(
        "SELECT t.plan_json,o.epoch FROM runtime_tasks t JOIN task_owners o USING(task_id)
         WHERE task_id=?",
        [task],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let plan: Value = serde_json::from_str(&plan)?;
    let (Ok(commands), Some(checks)) = (
        verification_commands(db, task, &plan),
        failure["checks"].as_array(),
    ) else {
        return Ok(None);
    };
    if commands.len() != checks.len() {
        return Ok(None);
    }
    let mut failed = Vec::new();
    let mut seen = BTreeSet::new();
    for (argv, check) in commands.iter().zip(checks) {
        let Some(reference) = check["receipt_ref"].as_str().filter(|s| !s.is_empty()) else {
            return Ok(None);
        };
        if !seen.insert(reference)
            || check["argv"] != json!(argv)
            || check["complete"] != true
            || check["truncated"] == true
            || check["output_truncated"] == true
            || !check["exit_code"]
                .as_i64()
                .is_some_and(|code| (0..126).contains(&code))
            || !check["failure"].is_null()
            || !check["signal"].is_null()
            || check["owner_epoch"] != epoch
            || check["revision"] != revision
            || check["revision_digest"] != binding.digest
            || check["review_event"] != json!(binding.review)
            || check["owner_close_event"] != json!(binding.owner_close)
            || !crate::workspace::worktrees::receipt_matches(db, task, check, true)?
            || (check.get("checkout").is_some() && check["task"] != task)
        {
            return Ok(None);
        }
        if !retained_receipt_once(db, task, reference, check)? {
            return Ok(None);
        }
        if check["exit_code"] != 0 {
            failed.push(check);
        }
    }
    if failed.is_empty()
        || failure["unresolved_commands"]
            != json!(failed.iter().map(|c| &c["argv"]).collect::<Vec<_>>())
    {
        return Ok(None);
    }
    if kind == "VERIFICATION_OWNER_CLOSE_RECORDED" {
        let (Some(answer), Some(owner_answer)) = (
            binding.owner_close,
            disposition["owner_answer_event"].as_i64(),
        ) else {
            return Ok(None);
        };
        let retained: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM runtime_events WHERE task_id=? AND id=? AND type='ANSWER_SUBMITTED'
             AND json_extract(payload_json,'$.owner_finish_answer_event')=?)",
            (task, answer, owner_answer), |r| r.get(0),
        )?;
        return Ok((retained
            && disposition["owner_close_event"] == answer
            && super::reconciliation::owner_close_as_is(db, task, owner_answer)?)
        .then_some(disposition));
    }
    let Some(handoffs) = disposition["handoffs"].as_array() else {
        return Ok(None);
    };
    if handoffs.len() != failed.len() {
        return Ok(None);
    }
    for check in failed {
        let mut matches = handoffs.iter().filter(|h| {
            h["argv"] == check["argv"]
                && h["receipt_ref"] == check["receipt_ref"]
                && h["source_event"] == event
        });
        let Some(handoff) = matches.next() else {
            return Ok(None);
        };
        let (Some(recipient), Some(recipient_event)) = (
            handoff["recipient_task"]
                .as_str()
                .filter(|recipient| *recipient != task),
            handoff["recipient_event"].as_i64(),
        ) else {
            return Ok(None);
        };
        let retained: Option<String> = db.query_row(
            "SELECT payload_json FROM runtime_events WHERE task_id=? AND id=? AND actor='runtime'
             AND type='VERIFICATION_HANDOFF_RECEIVED'",
            (recipient, recipient_event), |r| r.get(0),
        ).optional()?;
        let Some(retained) = retained else {
            return Ok(None);
        };
        let mut retained: Value = serde_json::from_str(&retained)?;
        retained["recipient_event"] = json!(recipient_event);
        if matches.next().is_some() || retained != *handoff || retained["source_task"] != task {
            return Ok(None);
        }
    }
    Ok(Some(disposition))
}

/// Runtime alone calls this after reconciling processes and safe artifact reads.
/// A pending proposal is closed only by the independently routed review of
/// this result and these checkout bytes. The execution and its receipt remain
/// failed in the retained history.
fn replacement_accepted(
    db: &Connection,
    task: &str,
    revision: i64,
    assignment: Option<&str>,
    result: &Value,
    pending: &Value,
    digest: &str,
) -> CoreResult<bool> {
    let Some(assignment) = assignment else {
        return Ok(false);
    };
    let Some(review) = completion_review(db, task)? else {
        return Ok(false);
    };
    if review.status != "completed" || review.assignment.as_deref() == Some(assignment) {
        return Ok(false);
    }
    let Some(raw) = review.result else {
        return Ok(false);
    };
    let review: Value = serde_json::from_str(&raw)?;
    if review["verdict"] != "APPROVE"
        || review["review_independence"]["status"] != "independent"
        || review["project_digest"] != digest
    {
        return Ok(false);
    }
    let (review_event, _) = review_binding_tx(db, task)?;
    let event: String = db.query_row(
        "SELECT payload_json FROM runtime_events WHERE task_id=? AND id=?",
        (task, review_event),
        |r| r.get(0),
    )?;
    let event: Value = serde_json::from_str(&event)?;
    if event["result"] != review {
        return Ok(false);
    }
    Ok(review["replacement_decisions"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|decision| {
            decision["assignment_ref"] == assignment
                && decision["report_ref"] == result["report_ref"]
                && decision["report_digest"] == result["report_digest"]
                && decision["revision"] == revision
                && decision["project_digest"] == digest
                && decision["criterion"] == pending["criterion"]
                && decision["failed_receipt"] == pending["failed_receipt"]
                && decision["corrected_receipt"] == pending["corrected_receipt"]
                && decision["decision"] == "accepted"
        })
        .take(2)
        .count()
        == 1)
}

/// Only independently established current checkout evidence can supersede
/// previously recorded command uncertainty for completion. Never convert
/// an old command into a pass or treat an owner waiver as a fresh review.
fn verified_after_uncertainty(
    db: &Connection,
    task: &str,
    snapshot: &EvidenceSnapshot,
    count: usize,
    before: i64,
) -> CoreResult<Option<Value>> {
    if snapshot.incomplete || snapshot.cap_reached || snapshot.metadata_only {
        return Ok(None);
    }
    let Some((id, pass)) = current_reviewed_pass(db, task)? else {
        return Ok(None);
    };
    let Some(review) = pass["review_event"].as_i64() else {
        return Ok(None);
    };
    let Some(observed) = digest(snapshot)
        .ok()
        .filter(|d| pass["revision_digest"] == *d)
    else {
        return Ok(None);
    };
    let started: Option<i64> = db.query_row(
        "SELECT s.id FROM runtime_events v JOIN runtime_events r ON r.task_id=v.task_id
           JOIN runtime_nodes n ON n.task_id=r.task_id AND n.assignment_ref=json_extract(r.payload_json,'$.assignment_ref')
           JOIN runtime_events s ON s.task_id=n.task_id AND s.type='REVIEW_STARTED' AND s.actor='runtime'
             AND json_extract(s.payload_json,'$.assignment_ref')=n.assignment_ref
         WHERE v.task_id=?1 AND v.id=?2 AND v.actor='runtime' AND v.type='VERIFICATION_PASSED'
           AND r.id=?3 AND r.type='WORKER_COMPLETED' AND r.actor='runtime' AND s.id<r.id
           AND n.revision=json_extract(v.payload_json,'$.revision') AND n.stage='review'
           AND n.role='worker-code-reviewer' AND n.status='completed'
           AND json_extract(n.result_json,'$.verdict')='APPROVE'
           AND json_extract(r.payload_json,'$.result.verdict')='APPROVE'
           AND json_extract(s.payload_json,'$.binding')='checkout'
           AND json_extract(s.payload_json,'$.revision_digest')=?4
           AND NOT EXISTS(SELECT 1 FROM runtime_events later WHERE later.task_id=v.task_id
             AND later.id>v.id AND later.type IN ('VERIFICATION_FAILED','VERIFICATION_REVISED','VERIFICATION_PASSED'))
         ORDER BY s.id DESC LIMIT 1",
        (task,id,review,observed),|r|r.get(0),
    ).optional()?;
    if started != Some(before) {
        return Ok(None);
    }
    Ok(Some(json!({"review_event":review,"verification_event":id,
        "revision":pass["revision"],"historical_commands":count,"outcomes_known":false,"replayed":false})))
}

fn completion_gap(code: &'static str, detail: Value) -> CoreError {
    CoreError::CompletionGap { code, detail }
}

fn missing_completion_review(db: &Connection, task: &str) -> CoreResult<CoreError> {
    let node = completion_review(db, task)?.map(|review| {
        let result: Option<Value> = review
            .result
            .and_then(|raw| serde_json::from_str(&raw).ok());
        json!({"id":review.node,"status":review.status,
            "verdict":result.as_ref().map(|r| &r["verdict"]),
            "report":result.as_ref().map(|r| &r["report_ref"])})
    });
    Ok(completion_gap(
        "completion_review_missing",
        json!({"required":"current_review_binding","review":node}),
    ))
}

fn missing_completion_verification(
    accepted: &Value,
    binding_event: i64,
    verification_event: Option<i64>,
    decision: Option<&Value>,
) -> CoreError {
    let required = &accepted["verification"];
    let missing = decision.map_or_else(
        || required.as_array().cloned().unwrap_or_default(),
        |decision| unresolved_commands(decision, required),
    );
    completion_gap(
        "completion_verification_missing",
        json!({"binding_event":binding_event,"verification_event":verification_event,
            "required_verification":required,"missing_verification":missing}),
    )
}

/// Recheck the retained command observations on stamped passes. Comparison
/// passes rejoin their original observations separately below.
fn require_stamped_verification(
    db: &Connection,
    task: &str,
    accepted: &Value,
    event: i64,
    actor: &str,
    decision: &Value,
) -> CoreResult<()> {
    let commands = verification_commands(db, task, accepted)?;
    let checks = decision["checks"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    let mut references = BTreeSet::new();
    let mut gaps = Vec::new();
    for (index, argv) in commands.iter().enumerate() {
        let Some(check) = checks.get(index) else {
            gaps.push(json!({"command_index":index,"argv":argv,"reason":"missing_receipt"}));
            continue;
        };
        let reference = check["receipt_ref"].as_str().filter(|s| !s.is_empty());
        let bound = check["argv"] == json!(argv)
            && check["owner_epoch"] == decision["owner_epoch"]
            && check["revision"] == decision["revision"]
            && check["revision_digest"] == decision["revision_digest"]
            && check["review_event"] == decision["review_event"]
            && check["owner_close_event"] == decision["owner_close_event"];
        let passed = check["complete"] == true
            && check["exit_code"] == 0
            && check["truncated"] != true
            && check["output_truncated"] != true
            && check["signal"].is_null()
            && check["failure"].is_null();
        let reason = match reference {
            _ if !bound => Some("receipt_binding_mismatch"),
            _ if !passed => Some("receipt_does_not_pass"),
            Some(reference)
                if references.insert(reference)
                    && retained_receipt_once(db, task, reference, check)? =>
            {
                None
            }
            _ => Some("receipt_missing_or_replayed"),
        };
        if let Some(reason) = reason {
            gaps.push(
                json!({"command_index":index,"argv":argv,"reason":reason,"receipt":reference}),
            );
        }
    }
    if actor != "runtime" || commands.len() != checks.len() || !gaps.is_empty() {
        return Err(completion_gap(
            "completion_verification_missing",
            json!({"verification_event":event,"required_verification":commands,
                "expected_receipts":commands.len(),"observed_receipts":checks.len(),
                "runtime_decision":actor=="runtime","verification_gaps":gaps}),
        ));
    }
    Ok(())
}

pub fn complete_tx(
    db: &Transaction<'_>,
    task: &str,
    snapshot: &EvidenceSnapshot,
) -> CoreResult<()> {
    crate::workspace::worktrees::assignments::require_integrated(db, task)?;
    let (state, revision) = domain::task_tx(db, task)?;
    if !matches!(state, TaskState::Reconciling | TaskState::AnswerReady) {
        return refuse("completion_not_expected");
    }
    use super::effects::{self, Purpose, Verdict};
    let before = db.query_row(
        "SELECT coalesce(max(id),0) FROM runtime_events WHERE task_id=? AND actor='runtime' AND type='REVIEW_STARTED'",
        [task], |row| row.get::<_,i64>(0),
    )?;
    let history = match effects::assess(db, task, Purpose::Completion { before })? {
        Verdict::Clear => None,
        Verdict::Historical { count } if state == TaskState::Reconciling => Some(
            verified_after_uncertainty(db, task, snapshot, count, before)?
                .ok_or(CoreError::Refused("completion_effect_unsettled"))?,
        ),
        _ => return refuse("completion_effect_unsettled"),
    };
    let peer = super::peer_verification::outstanding(db, task)?;
    if !peer.is_empty() {
        return Err(completion_gap(
            "completion_dropped_failed_check",
            json!({"missing_verification":peer}),
        ));
    }
    if state == TaskState::Reconciling {
        let deferred = plan::plan_in_force(db, task)?
            .as_ref()
            .map(plan::after_verification)
            .unwrap_or_default();
        if !deferred.is_empty() {
            return Err(completion_gap(
                "completion_goal_not_met",
                json!({"deferred_outcomes":deferred}),
            ));
        }
    }
    if state == TaskState::Reconciling {
        super::outcome_readiness::require_provider_confirmation(db, task, &[])?;
    }
    if !super::sprint_planning::completion_ready(db, task)? {
        return refuse("sprint_plan_completion_required");
    }
    let source = (!snapshot.metadata_only && !snapshot.cap_reached && !snapshot.incomplete)
        .then_some(snapshot.project_digest.as_deref())
        .flatten();
    super::release_qualification::require(db, task, source)?;
    super::project_release::require(db, task, snapshot)?;
    // The original goal decides completion, not only the stage the plan reached:
    // the final result reports every goal outcome done (or, on the answer path, not
    // done by the owner's own close-as-is decision).
    let source: Option<(String, String)> = db
        .query_row(
            "SELECT type,payload_json FROM runtime_events WHERE task_id=?1 AND type IN (?2,?3)
             AND id>coalesce((SELECT max(id) FROM runtime_events WHERE task_id=?1
               AND type IN ('PLAN_ACCEPTED','TASK_REOPENED')),0) ORDER BY id DESC LIMIT 1",
            if state == TaskState::AnswerReady {
                (task, "ANSWER_SUBMITTED", "ANSWER_SUBMITTED")
            } else {
                (task, "SYNTHESIS_SUBMITTED", "SYNTHESIS_RUNTIME_COMPOSED")
            },
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let (blocker, synthesis): (Option<String>, Option<String>) = db.query_row(
        "SELECT blocker,synthesis FROM runtime_tasks WHERE task_id=?",
        [task],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    if blocker.is_some() || synthesis.as_deref().is_none_or(|s| s.trim().is_empty()) {
        return refuse("completion_synthesis_or_blocker");
    }
    if let Some((kind, source)) = source {
        if kind == "SYNTHESIS_RUNTIME_COMPOSED" {
            return refuse("coordinator_synthesis_required");
        }
        let payload: Value = serde_json::from_str(&source)?;
        if payload["text"].as_str() != synthesis.as_deref()
            || !super::reconciliation::goal_met(db, task, &payload)?
        {
            let mut detail =
                super::reconciliation::final_outcome_diagnosis(db, task, &payload["outcomes"])?;
            detail["synthesis_matches"] = json!(payload["text"].as_str() == synthesis.as_deref());
            return Err(completion_gap("completion_goal_not_met", detail));
        }
        if state == TaskState::AnswerReady {
            let unfinished = payload["outcomes"]
                .as_array()
                .filter(|_| payload["owner_closed_as_is"] == true)
                .map(Vec::as_slice)
                .unwrap_or_default();
            super::outcome_readiness::require_provider_confirmation(db, task, unfinished)?;
        }
    } else if super::plan::task_outcomes(db, task)?.is_some() {
        return Err(completion_gap(
            "completion_goal_not_met",
            super::reconciliation::final_outcome_diagnosis(db, task, &Value::Null)?,
        ));
    }
    let stopped: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM task_stopped WHERE task_id=?)",
        [task],
        |r| r.get(0),
    )?;
    if stopped {
        return refuse("completion_task_stopped");
    }
    settle_delivered_legacy_input_tx(db, task)?;
    let pending:bool=db.query_row("SELECT EXISTS(SELECT 1 FROM pending_questions WHERE task_id=? AND status='open')
        OR EXISTS(SELECT 1 FROM task_events WHERE task_id=? AND event_type IN ('user_message','coordinator_clarification') AND consumed_by IS NULL AND superseded=0)",
        (task,task),|r|r.get(0))?;
    // An owner message still waiting for the coordinator is never completed past.
    if pending
        || !super::steering::pending(db, task)?.is_empty()
        || !super::steering::undelivered(db, task)?.is_empty()
        || waits::projection_tx(db, task)?
            .iter()
            .any(|w| ["open", "ready", "resuming"].contains(&w["status"].as_str().unwrap_or("")))
    {
        return refuse("completion_pending_input");
    }
    // An owner change of a sprint member waits for its sprint impact verdict.
    if super::sprint_impact::pending(db, task)?.is_some() {
        return refuse("sprint_impact_pending");
    }
    let attempts=db.prepare("SELECT attempt_id FROM delegation_provisioning WHERE task_id=? AND role_id!='orchestrator'")?
        .query_map([task],|r|r.get::<_,Option<String>>(0))?.collect::<Result<Vec<_>,_>>()?;
    for a in attempts {
        if a.as_ref().and_then(|a| snapshot.workers.get(a))
            != Some(&ProcessObservation::ConfirmedExited)
        {
            return refuse("workers_still_live_or_unknown");
        }
    }
    let capacity:bool=db.query_row("SELECT EXISTS(SELECT 1 FROM capacity_reservations WHERE task_id=? AND kind='worker' AND state!='released')",
        [task],|r|r.get(0))?;
    if capacity {
        return refuse("workers_still_live_or_unknown");
    }
    if state == TaskState::AnswerReady && revision == 0 {
        if super::reconciliation::informational_grounds(db, task)?.is_none() {
            return refuse("completion_answer_invariant");
        }
        let answer = latest(db, task, "ANSWER_SUBMITTED")?
            .ok_or(CoreError::Refused("completion_answer_missing"))?
            .1;
        if answer["text"] != json!(synthesis) {
            return refuse("completion_answer_missing");
        }
    } else {
        let mut nodes=db.prepare("SELECT status,result_json,assignment_ref,node_id,stage FROM runtime_nodes WHERE task_id=? AND revision=? ORDER BY rowid")?
            .query_map((task,revision),|r|Ok((r.get::<_,String>(0)?,r.get::<_,Option<String>>(1)?,r.get::<_,Option<String>>(2)?,r.get::<_,String>(3)?,r.get::<_,String>(4)?)))?.collect::<Result<Vec<_>,_>>()?;
        // A plan is judged by its newest review: every earlier plan review was
        // superseded by the revision that followed it, so its node and checks no
        // longer decide completion.
        let newest_plan_review = nodes
            .iter()
            .rposition(|n| super::sprint_planning::is_plan_review(&n.3));
        let mut position = 0;
        nodes.retain(|n| {
            let keep = !super::sprint_planning::is_plan_review(&n.3)
                || Some(position) == newest_plan_review;
            position += 1;
            keep
        });
        let incomplete = nodes.iter().filter(|(status, result, _, _, _)| {
            status != "completed" || result.is_none()
        }).map(|(status, result, _, node, stage)| {
            json!({"id":node,"stage":stage,"status":status,"result_missing":result.is_none()})
        }).collect::<Vec<_>>();
        if nodes.is_empty() || !incomplete.is_empty() {
            return Err(completion_gap(
                "completion_nodes_incomplete",
                json!({"nodes":incomplete,"no_nodes":nodes.is_empty()}),
            ));
        }
        if state == TaskState::AnswerReady {
            if !super::reconciliation::direct_answer_allowed(db, task)? {
                return refuse("completion_answer_invariant");
            }
            let answer = latest(db, task, "ANSWER_SUBMITTED")?
                .ok_or(CoreError::Refused("completion_answer_missing"))?
                .1;
            if answer["text"] != json!(synthesis) {
                return refuse("completion_answer_missing");
            }
        }
        let mut reviewed_replacement = false;
        let accepted = plan::plan_in_force(db, task)?.unwrap_or(Value::Null);
        for (_, r, mut assignment, node, stage) in nodes {
            let v: Value = serde_json::from_str(&r.unwrap())?;
            // A retained report has no new worker. Re-authenticate its original
            // completion before reading the receipts of that exact assignment.
            if assignment.is_none() && stage == "execution" {
                assignment = plan::recovery_execution::original_assignment(
                    db, task, revision, &accepted, &node,
                )?;
            }
            if let Some(checks) = v["checks"].as_array() {
                let mut runs = assignment_runs(db, task, assignment.as_deref(), snapshot)?;
                super::worker_checks::accept_recorded_bindings(db, task, checks, &mut runs)?;
                let mut current = super::worker_checks::reevaluate_recorded(
                    checks,
                    &runs,
                    v["project_digest"].as_str(),
                    stage == "review",
                )?;
                if let Some(a) = assignment.as_deref() {
                    super::worker_checks::attribute_foreign(db, task, a, &mut current, &runs)?;
                }
                for (index, (check, now)) in checks.iter().zip(&current).enumerate() {
                    let check_gap = |code| {
                        completion_gap(
                            code,
                            json!({
                                "node":node,"stage":stage,"report":v["report_ref"],"check_index":index,
                                "check":check["name"],"receipt":check["tool_call_ref"],
                                "reported_outcome":check["outcome"],"current_outcome":now["outcome"]
                            }),
                        )
                    };
                    if check["replacement_review"]["status"] == "pending" {
                        let pending = &check["replacement_review"];
                        let exact = (!snapshot.metadata_only
                            && !snapshot.cap_reached
                            && !snapshot.incomplete)
                            .then(|| digest(snapshot).ok())
                            .flatten()
                            .filter(|digest| v["project_digest"] == *digest);
                        let Some(exact) = exact else {
                            return Err(check_gap("completion_unresolved_worker_check"));
                        };
                        if check["outcome"] != "failed"
                            || now["evidence_strength"] != "verified"
                            || now["replacement_review"] != *pending
                            || !exact_replacement_target(pending, &current, exact)
                            || !replacement_accepted(
                                db,
                                task,
                                revision,
                                assignment.as_deref(),
                                &v,
                                pending,
                                exact,
                            )?
                        {
                            return Err(check_gap("completion_unresolved_worker_check"));
                        }
                        reviewed_replacement = true;
                        continue;
                    }
                    if super::worker_checks::resolved(check) {
                        if !super::worker_checks::resolved(now)
                            || [
                                "closed_by",
                                "retracted_by",
                                "superseded_by",
                                "attributed_to",
                            ]
                            .iter()
                            .any(|k| check[*k] != now[*k])
                        {
                            return Err(check_gap("completion_unresolved_worker_check"));
                        }
                        continue;
                    }
                    if stage == "review"
                        && check["outcome"] == "unverified"
                        && check["diagnostic_for"].is_string()
                        && check["diagnostic_for"] == now["diagnostic_for"]
                        && now["outcome"] == "unverified"
                    {
                        continue;
                    }
                    if matches!(check["outcome"].as_str(), Some("not_run" | "unverified")) {
                        if !super::reconciliation::disclosed_gap(db, task, check)? {
                            return Err(check_gap("completion_unresolved_worker_check"));
                        }
                        continue;
                    }
                    if check["outcome"] != "passed" {
                        return Err(check_gap("completion_unresolved_worker_check"));
                    }
                    if now["outcome"] != "passed" {
                        return Err(check_gap("completion_worker_check_unverified"));
                    }
                    let reference = check["tool_call_ref"]
                        .as_str()
                        .ok_or_else(|| check_gap("completion_worker_check_unverified"))?;
                    let receipt: Option<String> = db.query_row("SELECT CASE WHEN r.operation='outside_command' THEN json_extract(r.result_json,'$.reply.structuredContent') ELSE r.result_json END FROM runtime_requests r
                        JOIN trusted_channels c ON c.channel_id=r.actor
                        JOIN delegation_provisioning p ON p.task_id=c.task_id AND p.attempt_id=c.attempt_id
                        WHERE r.task_id=? AND p.idempotency_key=? AND r.operation IN ('command_run','outside_command')
                        AND coalesce(json_extract(r.result_json,'$.tool_call_ref'),json_extract(r.result_json,'$.reply.structuredContent.tool_call_ref'))=?",
                        (task, assignment.as_deref(), reference), |r| r.get(0)).optional()?;
                    let receipt: Value = serde_json::from_str(
                        &receipt.ok_or_else(|| check_gap("completion_worker_check_unverified"))?,
                    )?;
                    // A worker's `checks[].command` is descriptive text, never proof: the
                    // cited receipt's own argv is the run. Submission accepts the check on
                    // that receipt alone, so completion never refuses a verified pass because
                    // the description differs (for example an abbreviated `python3 -c "..."`);
                    // older stores retain such text in their node results.
                    // A work-set binding was re-established above from the retained
                    // observation (`accept_recorded_bindings`); the checkout digest of
                    // such a run may be absent (the checkout changed elsewhere).
                    let work_set = now["revision_binding"]["kind"] == "work_set"
                        && now["revision_binding"] == check["revision_binding"];
                    if receipt["complete"] != true
                        || receipt["exit_code"] != super::worker_checks::expected_exit(check)
                        || !receipt["failure"].is_null()
                        || (check["evidence_strength"] == "verified"
                            && (receipt["revision_digest"] != check["revision_digest"]
                                || (!work_set
                                    && receipt["revision_digest"]
                                        .as_str()
                                        .is_none_or(|s| s.len() != 64))))
                        || serde_json::from_value::<Vec<String>>(receipt["argv"].clone())
                            .map(|a| trivial_command(&a))
                            .unwrap_or(true)
                        || (receipt["output_truncated"] == true
                            && receipt["large_output_id"].is_null())
                    {
                        return Err(check_gap("completion_worker_check_unverified"));
                    }
                    if let Some(id) = receipt["large_output_id"].as_str() {
                        let hash:Option<String>=db.query_row("SELECT source_ref FROM large_outputs WHERE task_id=? AND id=? AND truncated=0",
                            (task,id),|r|r.get(0)).optional()?;
                        if hash.is_none() || snapshot.artifacts.get(id) != hash.as_ref() {
                            return Err(check_gap("completion_worker_output_changed"));
                        }
                    }
                }
            }
            let artifact_gap = || {
                completion_gap(
                    "completion_artifact_changed_or_missing",
                    json!({
                        "node":node,"stage":stage,"report":v["report_ref"],
                        "expected_digest":v["report_digest"]
                    }),
                )
            };
            let report = v["report_ref"].as_str().ok_or_else(artifact_gap)?;
            let exists: bool = db.query_row(
                "SELECT EXISTS(SELECT 1 FROM reports WHERE task_id=? AND id=?)",
                (task, report),
                |r| r.get(0),
            )?;
            if !exists
                || snapshot.artifacts.get(report).map(String::as_str) != v["report_digest"].as_str()
                || v["report_digest"].as_str().is_none()
            {
                return Err(artifact_gap());
            }
        }
        let binding = match verification_binding_tx(db, task) {
            Err(CoreError::Refused("completion_review_missing")) => {
                return Err(missing_completion_review(db, task)?);
            }
            result => result?,
        };
        let Some(basis) = binding.owner_close.or(binding.review) else {
            return Err(missing_completion_review(db, task)?);
        };
        let expected_digest = binding.digest.as_str();
        let missing_verification =
            |event, decision| missing_completion_verification(&accepted, basis, event, decision);
        // Acknowledging a write of unknown outcome settles recovery. A pre-existing
        // review cannot certify through it. A newly reviewed result still has the
        // normal route to verification without ever treating that write as successful.
        if binding.owner_close.is_none() {
            let stale: bool = db.query_row(
                "SELECT EXISTS(SELECT 1 FROM runtime_requests q JOIN runtime_events basis
                    ON basis.task_id=q.task_id AND basis.id=?2
                 WHERE q.task_id=?1 AND q.operation='draft_write'
                    AND json_extract(q.result_json,'$.settled')=1
                    AND (json_extract(q.result_json,'$.outcome_unknown')=1 OR json_extract(q.result_json,'$.outcome')='unknown')
                    AND (coalesce(json_extract(q.result_json,'$.settled_at'),json_extract(q.result_json,'$.settledAt')) IS NULL
                        OR coalesce(json_extract(q.result_json,'$.settled_at'),json_extract(q.result_json,'$.settledAt')) >= basis.created_at))",
                (task, basis),
                |row| row.get(0),
            )?;
            if stale {
                return refuse("completion_effect_unsettled");
            }
        }
        let latest: Option<(i64, String, String, String)> = db
            .query_row(
                "SELECT id,type,actor,payload_json FROM runtime_events WHERE task_id=?
            AND (type IN ('VERIFICATION_PASSED','VERIFICATION_FAILED')
              OR type='VERIFICATION_REVISED' AND json_extract(payload_json,'$.accepted_unverified') IS NOT NULL)
            ORDER BY id DESC LIMIT 1",
                [task],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .optional()?;
        let (id, kind, actor, s) = latest.ok_or_else(|| missing_verification(None, None))?;
        let v: Value = serde_json::from_str(&s)?;
        if reviewed_replacement
            && (kind != "VERIFICATION_PASSED"
                || actor != "runtime"
                || binding.owner_close.is_some()
                || !retained_verification_pass(db, task, id, &v)?)
        {
            return Err(missing_verification(Some(id), None));
        }
        let disposition = if kind == "VERIFICATION_FAILED" && id > basis {
            settled_verification_failure(db, task, id, &v, &binding)?
        } else {
            None
        };
        let outstanding =
            unaccepted_commands_for_completion(db, task, disposition.as_ref().map(|_| id))?;
        if !outstanding.is_empty() {
            return Err(completion_gap(
                "completion_dropped_failed_check",
                json!({"missing_verification":outstanding,"verification_event":id}),
            ));
        }
        // The owner accepted every command of the plan as not verified (an explicit
        // decision, like close as is): no passed verification exists or is needed, the
        // reviewed bytes must be unchanged, and the limits are disclosed as gaps.
        if kind == "VERIFICATION_REVISED" {
            let plan: Option<String> = db.query_row(
                "SELECT plan_json FROM runtime_tasks WHERE task_id=?",
                [task],
                |r| r.get(0),
            )?;
            let none_left = plan
                .and_then(|p| serde_json::from_str::<Value>(&p).ok())
                .is_some_and(|p| p["verification"].as_array().is_some_and(|a| a.is_empty()));
            let accepted = super::automatic::owner_accepted_commands(db, task)?;
            let all_accepted = v["accepted_unverified"]
                .as_array()
                .is_some_and(|a| !a.is_empty() && a.iter().all(|argv| accepted.contains(argv)));
            if binding.owner_close.is_some()
                || !none_left
                || !all_accepted
                || id <= basis
                || v["revision"] != revision
            {
                return Err(missing_verification(Some(id), None));
            }
            require_observed_binding_tx(db, task, snapshot, expected_digest, basis, id, &v)?;
            super::repair_checks::require_prior_worker_repairs(db, task, revision, &v)?;
            return domain::apply_tx(db, task, super::transition::task::Command::Certify, None);
        }
        if id <= basis
            || v["revision"] != revision
            || v["review_event"] != json!(binding.review)
            || v["owner_close_event"] != json!(binding.owner_close)
        {
            return Err(missing_verification(Some(id), None));
        }
        if kind != "VERIFICATION_PASSED" && disposition.is_none() {
            return Err(missing_verification(Some(id), Some(&v)));
        }
        if kind == "VERIFICATION_PASSED"
            && v.get("owner_epoch").is_some()
            && v.get("retained_comparisons").is_none()
        {
            require_stamped_verification(db, task, &accepted, id, &actor, &v)?;
        }
        for check in v["checks"].as_array().into_iter().flatten() {
            if !crate::workspace::worktrees::receipt_matches(db, task, check, true)?
                || (check.get("checkout").is_some() && check["task"] != task)
            {
                return refuse("verification_checkout_mismatch");
            }
        }
        if v["revision_digest"] != expected_digest {
            let scope = if binding.owner_close.is_none() && !bound_files_tx(db, task)?.is_empty() {
                "task_files"
            } else {
                "checkout"
            };
            return Err(CoreError::CompletionRevisionDrift(json!({
                "comparison":"binding_vs_retained_verification","scope":scope,
                "expected_digest":expected_digest,"observed_digest":v["revision_digest"],
                "binding_event":basis,"verification_event":id,"inputs":null
            })));
        }
        require_observed_binding_tx(db, task, snapshot, expected_digest, basis, id, &v)?;
        require_reused_comparisons(db, task, snapshot)?;
        if kind == "VERIFICATION_PASSED"
            && (v.get("retained_comparisons").is_some()
                || v["checks"].as_array().is_some_and(|checks| {
                    checks.iter().any(|c| c["comparison_inputs"].is_object())
                }))
        {
            if v.get("retained_comparisons").is_some()
                && !retained_verification_pass(db, task, id, &v)?
            {
                return Err(missing_verification(Some(id), None));
            }
            let mut observed = v.clone();
            expand_comparisons(db, task, id, &mut observed)?;
            for (index, check) in observed["checks"]
                .as_array()
                .into_iter()
                .flatten()
                .enumerate()
            {
                if check["comparison_inputs"].is_object()
                    && !reused_comparison(check, snapshot, &[])
                {
                    return Err(CoreError::CompletionRevisionDrift(json!({
                        "comparison":"verification_comparison_inputs","scope":"check_inputs",
                        "verification_event":id,"check_index":index,
                        "inputs":drift_paths(&check["comparison_inputs"],Some(&snapshot.task_files))
                    })));
                }
            }
        }
        for (index, check) in v["checks"].as_array().into_iter().flatten().enumerate() {
            let source = &check["source_evidence"];
            if check["complete"] == true
                && check["exit_code"] == 0
                && source["kind"] == "isolated_file_copy"
                && !reused_comparison(check, snapshot, &[])
            {
                return Err(CoreError::CompletionRevisionDrift(json!({
                    "comparison":"isolated_source_vs_completion_snapshot","scope":"check_inputs",
                    "binding_event":basis,"verification_event":id,"check_index":index,
                    "inputs":drift_paths(&source["inputs"],Some(&snapshot.task_files))
                })));
            }
            if check["complete"] == true
                && check["exit_code"] == 0
                && source["kind"] == "immutable_snapshot"
                && !immutable_source_matches(snapshot, source)
            {
                let observed =
                    if snapshot.incomplete || snapshot.metadata_only || snapshot.cap_reached {
                        None
                    } else {
                        digest(snapshot).ok()
                    };
                return Err(CoreError::CompletionRevisionDrift(json!({
                    "comparison":"sealed_source_vs_completion_snapshot","scope":"checkout",
                    "expected_digest":source["source_digest"].as_str(),"observed_digest":observed,
                    "binding_event":basis,"verification_event":id,"check_index":index,"inputs":null
                })));
            }
        }
        // The repair guard considers only independently successful checks.
        let mut verified = v.clone();
        if disposition.is_some() {
            if snapshot.metadata_only || snapshot.incomplete || snapshot.cap_reached {
                return refuse("project_revision_unavailable");
            }
            verified["checks"]
                .as_array_mut()
                .expect("settlement validates checks")
                .retain(|c| c["exit_code"] == 0);
        }
        super::repair_checks::require_prior_worker_repairs(db, task, revision, &verified)?;
        if let Some(disposition) = disposition {
            super::reconciliation::record_verification_disclosure(db, task, &v, &disposition)?;
        }
    }
    if let Some(record) = history {
        event_tx(db, task, "HISTORICAL_COMMANDS_REVIEWED", record)?;
    }
    domain::apply_tx(db, task, super::transition::task::Command::Certify, None)
}

#[cfg(test)]
mod verifier_setup_permission_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn config_open_permission_refusal_is_environmental() {
        let warning = "WARNING: Error loading config file: open /fixture/.docker/config.json: permission denied";
        let line = "open /fixture/project/.env: permission denied";
        let observation = json!({
            "complete": true,
            "exit_code": 1,
            "failure": null,
            "output_truncated": false,
            "stdout": "",
            "stderr": format!("{warning}\n{line}")
        });
        assert_eq!(
            verifier_environment(&observation, false),
            Some("verification_setup_permission_denied")
        );
        assert_eq!(
            verifier_setup_permission_diagnostic(&observation),
            Some(line)
        );
    }

    #[test]
    fn a_named_test_failure_with_config_permission_text_remains_a_test_failure() {
        let observation = json!({
            "complete": true,
            "exit_code": 1,
            "failure": null,
            "output_truncated": false,
            "stdout": "test config_read_protects_owner_data ... FAILED",
            "stderr": "open /fixture/project/.env: permission denied"
        });
        assert_eq!(verifier_environment(&observation, false), None);
    }
}

#[cfg(test)]
mod isolated_file_evidence_tests {
    use super::*;

    #[test]
    fn isolated_input_requires_exact_regular_file_bytes_and_a_path_witness() {
        let argv = ["wc", "-l", "input.txt"].map(str::to_owned);
        let state = format!("file:644:{}", "a".repeat(64));
        let mut current = EvidenceSnapshot {
            task_files: BTreeMap::from([("input.txt".into(), state.clone())]),
            verification_files: BTreeMap::from([("input.txt".into(), "witness".into())]),
            ..EvidenceSnapshot::default()
        };
        let source = json!({"kind":"isolated_file_copy","inputs":{"input.txt":state},
            "cleanup_confirmed":true});
        let check =
            json!({"argv":argv,"source_evidence":source,"comparison_inputs":source["inputs"]});
        assert!(isolated_file_matches(&argv, &current, &source));
        assert!(reused_comparison(&check, &current, &[]));

        current.project_digest = Some("b".repeat(64));
        assert!(reused_comparison(&check, &current, &[]));
        current.incomplete = true;
        assert!(!reused_comparison(&check, &current, &[]));
        current.incomplete = false;
        let wrong_path = json!({"kind":"isolated_file_copy","inputs":{"other.txt":state},
            "cleanup_confirmed":true});
        assert!(!isolated_file_matches(&argv, &current, &wrong_path));
        let mut unconfirmed_copy = source.clone();
        unconfirmed_copy["cleanup_confirmed"] = json!(false);
        assert!(!isolated_file_matches(&argv, &current, &unconfirmed_copy));

        current
            .task_files
            .insert("input.txt".into(), format!("file:644:{}", "c".repeat(64)));
        assert!(!reused_comparison(&check, &current, &[]));
        current.task_files.insert("input.txt".into(), state);
        current.verification_files.clear();
        assert!(!isolated_file_matches(&argv, &current, &source));
    }
}

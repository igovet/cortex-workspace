//! Authenticated desktop drafts and trusted native execution bindings. No engine effects.
//! Wire-1 compatibility is deliberate: the retained adapter shares this receipt ledger.
use crate::{error::refuse, store::append_public_tx, CoreError, CoreResult, Store};
#[path = "workspace_control.rs"]
pub mod control;
#[path = "workspace_edits.rs"]
pub mod edits;
#[path = "workspace_worktrees.rs"]
pub mod worktrees;
use rusqlite::OptionalExtension;
use serde_json::{json, Value};

/// Bind only persisted, explicitly native runtime facts. This is a trusted host
/// hook, never model JSON authority and never an engine/session launch.
pub fn bind_native_execution(
    store: &Store,
    project: &str,
    actor: &str,
    draft: &str,
    task: &str,
    owner: &crate::ownership::OwnerEpoch,
) -> CoreResult<String> {
    store.write(|db| bind_native_execution_tx(db, store, project, actor, draft, task, owner))
}
fn bind_native_execution_tx(
    db: &rusqlite::Transaction<'_>,
    store: &Store,
    project: &str,
    actor: &str,
    draft: &str,
    task: &str,
    owner: &crate::ownership::OwnerEpoch,
) -> CoreResult<String> {
    crate::ownership::check_tx(db, task, owner)?;
    let root = store.key().checkout_root().to_string_lossy();
    let row: Option<(Option<String>, i64)> = db
        .query_row(
            "SELECT t.execution_id,t.version FROM workspace_tasks t
             JOIN workspace_projects p USING(project_id)
             WHERE t.task_id=? AND p.project_id=? AND p.project_root=? AND p.activated_by=?",
            (draft, project, root.as_ref(), actor),
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let (existing, version) = row.ok_or(CoreError::Refused("unauthorized"))?;
    let native: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM tasks t JOIN runtime_tasks r ON t.id=r.task_id
             WHERE t.id=? AND t.project_root=? AND EXISTS(SELECT 1 FROM runtime_events e
             WHERE e.task_id=t.id AND e.type IN ('TASK_CREATED','NATIVE_TASK_ADOPTED') AND json_extract(e.payload_json,'$.execution_host')='rust'))",
            (task, root.as_ref()), |r| r.get(0))?;
    if !native || draft == task {
        return refuse("native_binding_evidence_invalid");
    }
    if let Some(execution) = existing {
        let valid: bool = db.query_row(
                "SELECT EXISTS(SELECT 1 FROM workspace_executions e JOIN acp_host_sessions s ON s.session_id=e.acp_session_id
                 WHERE e.execution_id=? AND e.task_id=? AND e.runtime_task_id=? AND e.owner_epoch=?
                 AND s.task_id=e.runtime_task_id AND s.project_root=?)",
                (&execution,draft,task,owner.epoch,root.as_ref()), |r| r.get(0))?;
        return if valid {
            Ok(execution)
        } else {
            refuse("native_binding_conflict")
        };
    }
    let used: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM workspace_executions WHERE runtime_task_id=?)",
        [task],
        |r| r.get(0),
    )?;
    if used {
        return refuse("native_binding_conflict");
    }
    let execution = format!("we_{}", uuid::Uuid::new_v4().simple());
    // This is a logical display session, distinct from every real child ACP
    // session retained in delegation_provisioning. It is never sent to an engine.
    let session = format!("native_{}", uuid::Uuid::new_v4().simple());
    db.execute(
        "INSERT INTO acp_host_sessions VALUES (?,?,?,?,'{}','[]',?,NULL)",
        (
            &session,
            root.as_ref(),
            task,
            r#"{"name":"cortex-native"}"#,
            crate::now(),
        ),
    )?;
    db.execute(
        "INSERT INTO workspace_executions VALUES (?,?,?,?,?,1,?)",
        (&execution, draft, task, &session, owner.epoch, crate::now()),
    )?;
    db.execute(
        "UPDATE workspace_tasks SET execution_id=?,version=version+1 WHERE task_id=?",
        (&execution, draft),
    )?;
    db.execute(
        "UPDATE workspace_projects SET version=version+1 WHERE project_id=?",
        [project],
    )?;
    append_public_tx(db, project, &execution, "execution", 1)?;
    append_public_tx(db, project, draft, "task", version + 1)?;
    Ok(execution)
}

/// Capture the display frontier in the question's own transaction. An opening
/// sorts after this session position, even when several decisions share it.
pub(crate) fn anchor_conversation_decision_tx(
    db: &rusqlite::Connection,
    task: &str,
    payload: &mut Value,
) -> CoreResult<()> {
    let anchor: Option<(String, i64)> = db
        .query_row(
            "SELECT e.acp_session_id, 1 + max(
            coalesce((SELECT max(seq) FROM host_transcript WHERE session_id=e.acp_session_id),-1),
            coalesce((SELECT max(seq) FROM host_updates WHERE session_id=e.acp_session_id),-1))
         FROM workspace_executions e JOIN workspace_tasks t USING(task_id)
         WHERE e.runtime_task_id=? AND t.execution_id=e.execution_id",
            [task],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    if let Some((session, position)) = anchor {
        payload["workspace_conversation_anchor"] = json!({"session":session,"sequence":position});
    }
    Ok(())
}

/// Put one worker dispatch on the native Workspace history cursor. Incoming
/// ACP sessions replay host updates directly, so their sessions keep no marker.
pub(crate) fn record_worker_conversation_dispatch_tx(
    db: &rusqlite::Connection,
    task: &str,
    assignment: &str,
    attempt: &str,
    at: &str,
) -> CoreResult<()> {
    let update = json!({"sessionUpdate":"workspace_worker_dispatch","workerId":assignment,"attemptId":attempt});
    record_conversation_update_tx(db, task, &update, at)
}

/// Wake a tailing conversation after the roster has moved on. Only the exact attempt identity
/// and its terminal event enter history. The report and the delivery stay in the runtime store.
pub(crate) fn record_worker_conversation_outcome_tx(
    db: &rusqlite::Connection,
    task: &str,
    assignment: &str,
    attempt: &str,
) -> CoreResult<()> {
    let update = json!({"sessionUpdate":"workspace_worker_outcome","workerId":assignment,"attemptId":attempt});
    record_conversation_update_tx(db, task, &update, &crate::now())
}

/// One plain runtime line in the native Workspace conversation of `task`
/// (`workspace_runtime_notice`), bound to the event that records the runtime's decision.
pub fn record_runtime_notice_tx(
    db: &rusqlite::Connection,
    task: &str,
    event: i64,
    text: &str,
) -> CoreResult<()> {
    let update = json!({"sessionUpdate":"workspace_runtime_notice","noticeEventId":event.to_string(),"text":text});
    record_conversation_update_tx(db, task, &update, &crate::now())
}

pub(crate) fn record_verification_conversation_start_tx(
    db: &rusqlite::Connection,
    task: &str,
    run: &str,
    event: i64,
    at: &str,
) -> CoreResult<()> {
    let first: bool = db.query_row(
        "SELECT NOT EXISTS(SELECT 1 FROM runtime_events WHERE task_id=?1
         AND type='NATIVE_COMMAND_STARTED' AND json_extract(payload_json,'$.verificationRun')=?2
         AND json_extract(payload_json,'$.channel_id') IS NULL AND id<?3)",
        (task, run, event),
        |r| r.get(0),
    )?;
    if first {
        record_conversation_update_tx(
            db,
            task,
            &json!({"sessionUpdate":"workspace_verification_start","runId":run}),
            at,
        )?;
    }
    Ok(())
}

pub(crate) const COORDINATOR_SESSION_RECOVERED: &str = "workspace_coordinator_session_recovered";

/// Publish the display notice for an engine-confirmed loss of the coordinator's
/// previous session, after its replacement was successfully configured.
pub fn record_coordinator_session_recovered_tx(
    db: &rusqlite::Connection,
    task: &str,
    source_event: i64,
) -> CoreResult<()> {
    let text = if crate::lifecycle::domain::task_language_tx(db, task)? == "ru" {
        "Движок не нашёл предыдущую сессию координатора. Cortex открыл новую сессию и продолжает работу по сохранённому состоянию задачи."
    } else {
        "The engine could not find the coordinator’s previous session. Cortex opened a new session and is continuing from the saved task state."
    };
    record_conversation_update_tx(
        db,
        task,
        &json!({"sessionUpdate":COORDINATOR_SESSION_RECOVERED,
            "noticeEventId":source_event.to_string(),"text":text}),
        &crate::now(),
    )
}

pub(crate) fn record_conversation_update_tx(
    db: &rusqlite::Connection,
    task: &str,
    update: &Value,
    at: &str,
) -> CoreResult<()> {
    let target: Option<(String, i64)> = db
        .query_row(
            "SELECT e.acp_session_id,1+max(
                coalesce((SELECT max(seq) FROM host_transcript WHERE session_id=e.acp_session_id),-1),
                coalesce((SELECT max(seq) FROM host_updates WHERE session_id=e.acp_session_id),-1))
             FROM workspace_executions e JOIN workspace_tasks t USING(task_id)
             JOIN acp_host_sessions h ON h.session_id=e.acp_session_id
             WHERE e.runtime_task_id=?1 AND t.execution_id=e.execution_id AND h.client_info=?2",
            (task, r#"{"name":"cortex-native"}"#),
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    if let Some((session, seq)) = target {
        let body =
            crate::store::journal::store_body(db, &session, seq, "update", &update.to_string())?;
        db.execute(
            "INSERT INTO host_updates(session_id,seq,update_json,created_at) VALUES (?,?,?,?)",
            (session, seq, body, at),
        )?;
    }
    Ok(())
}

/// Capture a result made by an older installation before reopening clears
/// its displayed synthesis. New installations publish it on completion.
pub(crate) fn retain_legacy_result_before_reopen_tx(
    db: &rusqlite::Connection,
    task: &str,
) -> CoreResult<()> {
    let previous: Option<(i64, String, bool)> = db
        .query_row(
            "SELECT id, created_at, json_extract(payload_json,'$.workspace_result_history_version') IS NULL
             FROM runtime_events WHERE task_id=? AND type='TASK_STATE_CHANGED'
               AND json_extract(payload_json,'$.state')='COMPLETED'
               AND json_extract(payload_json,'$.previous') IS NOT 'COMPLETED'
             ORDER BY id DESC LIMIT 1",
            [task], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?;
    if let Some((completion, at, true)) = previous {
        record_completed_result_tx(db, task, completion, &at)?;
    }
    Ok(())
}

/// Publish the text the owner can read at completion, at its own position in
/// the native conversation. Older generations cannot supply a missing result.
pub(crate) fn record_completed_result_tx(
    db: &rusqlite::Connection,
    task: &str,
    completion: i64,
    at: &str,
) -> CoreResult<()> {
    let source: Option<(i64, String)> = db.query_row(
        "SELECT e.id,t.synthesis FROM runtime_tasks t
         JOIN workspace_executions w ON w.runtime_task_id=t.task_id
         JOIN acp_host_sessions h ON h.session_id=w.acp_session_id
         JOIN runtime_events e ON e.task_id=t.task_id
         WHERE t.task_id=?1 AND h.client_info=?2 AND t.state='COMPLETED'
           AND t.synthesis IS NOT NULL AND t.synthesis!='' AND e.actor='runtime'
           AND e.type IN ('ANSWER_SUBMITTED','SYNTHESIS_RUNTIME_COMPOSED','SYNTHESIS_SUBMITTED')
           AND json_type(e.payload_json,'$.text')='text'
           AND e.id<?3 AND e.id>(SELECT coalesce(max(id),0) FROM runtime_events
               WHERE task_id=?1 AND id<?3 AND (type IN ('PLAN_ACCEPTED','TASK_REOPENED')
                   OR (type='TASK_STATE_CHANGED' AND json_extract(payload_json,'$.state')='COMPLETED')))
         ORDER BY e.id DESC LIMIT 1",
        (task, r#"{"name":"cortex-native"}"#, completion),
        |row| Ok((row.get(0)?, row.get(1)?)),
    ).optional()?;
    if let Some((source, text)) = source {
        let version: i64 = db.query_row(
            "SELECT count(*) FROM runtime_events WHERE task_id=?1 AND type='TASK_STATE_CHANGED'
             AND id<=?2 AND json_extract(payload_json,'$.state')='COMPLETED'
             AND json_extract(payload_json,'$.previous') IS NOT 'COMPLETED'",
            (task, completion),
            |row| row.get(0),
        )?;
        let update = json!({"sessionUpdate":"workspace_result_snapshot",
            "resultSnapshot":{"sourceEventId":source.to_string(),"version":version.to_string()},
            "text":text});
        record_conversation_update_tx(db, task, &update, at)?;
    }
    Ok(())
}

/// Reconcile a previously committed Start even if route qualification/capacity changed.
pub fn replay_native_start(
    store: &Store,
    project: &str,
    actor: &str,
    command: &Value,
) -> CoreResult<Option<Value>> {
    replay_native_start_with_policy(store, project, actor, command, None)
}

pub fn replay_native_start_with_policy(
    store: &Store,
    project: &str,
    actor: &str,
    command: &Value,
    policy: Option<NativeExecutionPolicy>,
) -> CoreResult<Option<Value>> {
    let digest = start_digest(command, None, None, policy)?;
    store.read(|db| {
        let binding: Option<(String,String)> = db.query_row(
            "SELECT project_root,activated_by FROM workspace_projects WHERE project_id=?",
            [project], |r| Ok((r.get(0)?,r.get(1)?))).optional()?;
        if binding != Some((store.key().checkout_root().to_string_lossy().into_owned(),actor.into())) {
            return refuse("unauthorized");
        }
        let request = command["requestId"].as_str().ok_or(CoreError::Refused("invalid_request"))?;
        let prior: Option<(String,String)> = db.query_row(
            "SELECT digest,receipt_json FROM workspace_requests WHERE project_id=? AND actor_id=? AND request_id=?",
            (project,actor,request), |r| Ok((r.get(0)?,r.get(1)?))).optional()?;
        if prior.is_none() {
            worktrees::check_request(db, project, actor, request, &digest, true)?;
        }
        prior.map(|(old,encoded)| {
            if old != digest { return refuse("payload_conflict"); }
            Ok(serde_json::from_str(&encoded)?)
        }).transpose()
    })
}

/// Read saved bytes from the same activated project/task options as Start.
pub fn draft_attachments(
    store: &Store,
    project: &str,
    actor: &str,
    task: &str,
) -> CoreResult<Value> {
    store.read(|db| {
        let authorized: bool = db.query_row(
                "SELECT EXISTS(SELECT 1 FROM workspace_tasks t JOIN workspace_projects p USING(project_id)
                 WHERE t.task_id=? AND p.project_id=? AND p.project_root=? AND p.activated_by=?)",
                (
                    task,
                    project,
                    store.key().checkout_root().to_string_lossy().as_ref(),
                    actor,
                ),
                |r| r.get(0),
            )?;
        if !authorized { return Err(CoreError::Refused("task_not_found")); }
        let options = crate::workspace_task_options::read(db, task)?
            .ok_or(CoreError::Refused("task_not_found"))?;
        let files = options
            .get("attachments")
            .cloned()
            .unwrap_or_else(|| json!([]));
        workspace_protocol::validate("Attachments", &files)
            .map_err(|_| CoreError::Refused("native_attachments_unavailable"))?;
        Ok(files)
    })
}

/// Owner choices saved with a desktop draft (`{model, effort, mode, language}`),
/// validated with the same `CreatePayload` contract as Python `control.apply_settings`.
fn saved_settings(options: &Value) -> CoreResult<Option<Value>> {
    let Some(settings) = options.get("settings") else {
        return sprint_member_defaults(options).map(|defaults| defaults.cloned());
    };
    workspace_protocol::validate(
        "CreatePayload",
        &json!({"description":"options","settings":settings}),
    )
    .map_err(|_| CoreError::Refused("native_task_settings_invalid"))?;
    Ok(Some(settings.clone()))
}

/// Batch-created sprint members can inherit mode and language even when no
/// model was selected. Owner draft settings still use the full wire schema.
/// A member the runtime routes automatically but found no covering route for yet
/// also keeps its automatic origin and declared complexity (`sprintRoute`, the
/// `SprintRouteSettings` contract), so Start decides its route on the holds then in
/// force; the owner's explicit choices never carry it.
fn sprint_member_defaults(options: &Value) -> CoreResult<Option<&Value>> {
    let Some(settings) = options.get("sprintMemberDefaults") else {
        return Ok(None);
    };
    let route = settings.get("sprintRoute");
    // An Auto sprint hands each member `coordinator` (mode `auto`, the strategy the
    // sprint coordinator picked for it): the runtime then resolves the member's model
    // at Start, exactly as for an Auto task.
    let auto = settings.get("coordinator");
    // The sprint's pinned settings profile (`ProfileRef`) is inherited with the defaults.
    let profile = settings.get("profile");
    let fields = settings.as_object().map_or(0, |fields| fields.len());
    if fields
        != 2 + usize::from(route.is_some())
            + usize::from(auto.is_some())
            + usize::from(profile.is_some())
        || profile
            .is_some_and(|profile| workspace_protocol::validate("ProfileRef", profile).is_err())
        || route.is_some_and(|route| {
            workspace_protocol::validate("SprintRouteSettings", route).is_err()
        })
        || auto.is_some_and(|auto| {
            auto["mode"] != "auto"
                || workspace_protocol::validate("CoordinatorSettings", auto).is_err()
        })
        || !matches!(
            settings["mode"].as_str(),
            Some("development" | "guarded" | "auto")
        )
        || !matches!(settings["language"].as_str(), Some("auto" | "en" | "ru"))
    {
        return refuse("native_task_settings_invalid");
    }
    Ok(Some(settings))
}

/// Read a draft's saved settings from the same activated project/task options as
/// Start, so the host can qualify the chosen route before any admission effect.
/// A missing draft is `None`: admission reports the authoritative refusal.
pub fn draft_settings(
    store: &Store,
    project: &str,
    actor: &str,
    task: &str,
) -> CoreResult<Option<Value>> {
    store.read(|db| {
        let authorized: bool = db.query_row(
                "SELECT EXISTS(SELECT 1 FROM workspace_tasks t JOIN workspace_projects p USING(project_id)
                 WHERE t.task_id=? AND p.project_id=? AND p.project_root=? AND p.activated_by=?)",
                (
                    task,
                    project,
                    store.key().checkout_root().to_string_lossy().as_ref(),
                    actor,
                ),
                |r| r.get(0),
            )?;
        if !authorized { return Ok(None); }
        match crate::workspace_task_options::read(db, task)? {
            Some(options) => saved_settings(&options),
            None => Ok(None),
        }
    })
}

/// A registered desktop host reads the saved kind; a request never supplies
/// checkout authority or selects a filesystem path.
pub fn draft_worktree_selected(
    store: &Store,
    project: &str,
    actor: &str,
    task: &str,
) -> CoreResult<bool> {
    store.read(|db| {
        Ok(db
            .query_row(
                "SELECT json_extract(options_json,'$.checkout.kind') IS 'worktree'
         FROM workspace_task_options WHERE task_id=? AND EXISTS(
           SELECT 1 FROM workspace_tasks t JOIN workspace_projects p USING(project_id)
           WHERE t.task_id=workspace_task_options.task_id AND p.project_id=?
             AND p.project_root=? AND p.activated_by=?)",
                (task, project, store.key().checkout_root().to_str(), actor),
                |r| r.get(0),
            )
            .optional()?
            .unwrap_or(false))
    })
}

/// Trusted host option; deliberately not deserializable from commands, plans or tools.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NativeExecutionPolicy {
    AutomaticContinuation,
    /// A read-only sprint planning task (see `lifecycle::sprint_planning`).
    SprintPlanning,
    /// A project Pull resolver is held with no process until its bound handoff is admitted.
    PausedPullResolver,
}

/// A runtime-selected batch of independent sprint drafts. This authority is
/// supplied by the guarded Workspace queue and never decoded from a command.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SprintParallelStart {
    pub sprint_id: String,
    pub batch_id: String,
    pub members: Vec<String>,
    pub cohort: Option<SprintCheckoutCohort>,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SprintCheckoutCohort {
    pub id: String,
    pub members: Vec<String>,
    pub branch: String,
    pub head: String,
}

pub fn observe_sprint_checkout_base(root: &std::path::Path) -> Option<(String, String)> {
    worktrees::observe_sprint_checkout_base(root).ok()
}

fn start_digest(
    command: &Value,
    client: Option<(&str, &Value)>,
    capture: Option<&crate::input::Capture>,
    policy: Option<NativeExecutionPolicy>,
) -> CoreResult<String> {
    let mut input = match client {
        Some((session, settings)) => {
            json!({"command":command,"session":session,"settings":settings,"capture":capture.map(|c|c.fingerprint())})
        }
        None => command.clone(),
    };
    if policy == Some(NativeExecutionPolicy::AutomaticContinuation) {
        input = json!({"start":input, "policy":crate::lifecycle::automatic::POLICY});
    }
    if policy == Some(NativeExecutionPolicy::SprintPlanning) {
        input = json!({"start":input, "policy":crate::lifecycle::sprint_planning::POLICY});
    }
    if policy == Some(NativeExecutionPolicy::PausedPullResolver) {
        input = json!({"start":input,"policy":"workspace_pull_resolver"});
    }
    Ok(crate::digest(&serde_json::to_vec(&input)?))
}

/// Atomic desktop admission. Provisioning occurs only after this committed receipt.
pub fn start_native(
    store: &Store,
    project: &str,
    actor: &str,
    command: &Value,
) -> CoreResult<Value> {
    start_native_client(store, project, actor, command, None)
}

/// Trusted ingress admission. The client session and initial settings commit with
/// the same native Start receipt, before the shared host may provision a process.
pub fn start_native_client(
    store: &Store,
    project: &str,
    actor: &str,
    command: &Value,
    client: Option<(&str, &Value)>,
) -> CoreResult<Value> {
    start_native_input(store, project, actor, command, client, None)
}
pub fn start_native_input(
    store: &Store,
    project: &str,
    actor: &str,
    command: &Value,
    client: Option<(&str, &Value)>,
    capture: Option<&crate::input::Capture>,
) -> CoreResult<Value> {
    start_native_input_with_policy(store, project, actor, command, client, capture, None)
}

pub fn start_native_input_with_policy(
    store: &Store,
    project: &str,
    actor: &str,
    command: &Value,
    client: Option<(&str, &Value)>,
    capture: Option<&crate::input::Capture>,
    policy: Option<NativeExecutionPolicy>,
) -> CoreResult<Value> {
    admit_native_start(
        store, project, actor, command, client, capture, policy, None, None, None,
    )
}

pub fn start_native_sprint_member(
    store: &Store,
    project: &str,
    actor: &str,
    command: &Value,
    policy: Option<NativeExecutionPolicy>,
    parallel: &SprintParallelStart,
) -> CoreResult<Value> {
    admit_native_start(
        store,
        project,
        actor,
        command,
        None,
        None,
        policy,
        None,
        None,
        Some(parallel),
    )
}

/// The first execution of a never-started Workspace task closed from the board.
struct StartRework<'a> {
    request: &'a Value,
    capture: Option<&'a crate::input::Capture>,
    history: Value,
}

fn start_rework_digest(request: &Value) -> CoreResult<String> {
    Ok(crate::digest(&serde_json::to_vec(
        &json!({"operation":"workspace_draft_rework","request":request}),
    )?))
}

pub fn initial_rework_replay(
    store: &Store,
    project: &str,
    actor: &str,
    request: &Value,
) -> CoreResult<Option<Value>> {
    let root = store.key().checkout_root().to_string_lossy();
    store.read(|db| {
        let prior: Option<(String,String)> = db.query_row(
            "SELECT r.digest,r.receipt_json FROM workspace_requests r JOIN workspace_projects p USING(project_id)
             WHERE r.project_id=? AND p.project_root=? AND p.activated_by=? AND r.actor_id=? AND r.request_id=?",
            (project, &*root, actor, actor, request["requestId"].as_str()), |r| Ok((r.get(0)?,r.get(1)?)),
        ).optional()?;
        prior.map(|(digest,body)| {
            if digest != start_rework_digest(request)? {
                return refuse("payload_conflict");
            }
            Ok(serde_json::from_str(&body)?)
        }).transpose()
    })
}

/// Only the Workspace owner adapter supplies closed-draft evidence, after
/// checking its archive and disposition under both its Git and machine locks.
pub fn start_native_rework(
    store: &Store,
    project: &str,
    actor: &str,
    request: &Value,
    capture: Option<&crate::input::Capture>,
    history: Value,
    machine_root: Option<&std::path::Path>,
) -> CoreResult<Value> {
    let capture = capture.filter(|c| !c.blocks.is_empty());
    if request["action"] != "rework"
        || request["projectId"] != project
        || !request["executionId"].is_null()
        || !request["ownerEpoch"].is_null()
    {
        return refuse("invalid_request");
    }
    if request.get("capture") != capture.map(|c| c.fingerprint()).as_ref() {
        return refuse("invalid_input_capture");
    }
    control::checked_owner_text(request)?;
    let command = json!({"protocol":{"major":1,"minor":8},"operation":"tasks.start",
        "projectId":project,"actorId":actor,"target":request["taskId"],
        "requestId":request["requestId"],"expectedVersion":request["expectedVersion"],
        "ownerEpoch":null,"payload":{}});
    let rework = Some(StartRework {
        request,
        capture,
        history,
    });
    if let Some(machine_root) = machine_root {
        return start_worktree(store, project, actor, &command, machine_root, rework);
    }
    admit_native_start(
        store, project, actor, &command, None, None, None, None, rework, None,
    )
}

/// Provision a saved worktree draft before admitting it. Only a checkout-aware
/// desktop host may call this entry point. It must hold its logical repository
/// Git lock through the whole call. Incoming ACP uses the non-provisioning
/// entry point.
pub fn start_native_worktree(
    store: &Store,
    project: &str,
    actor: &str,
    command: &Value,
    machine_root: &std::path::Path,
) -> CoreResult<Value> {
    start_worktree(store, project, actor, command, machine_root, None)
}

/// As `start_native_worktree`, for an Automatic queue start (its execution policy is part
/// of the committed receipt's digest, as for a project-folder start).
pub fn start_native_worktree_with_policy(
    store: &Store,
    project: &str,
    actor: &str,
    command: &Value,
    machine_root: &std::path::Path,
    policy: Option<NativeExecutionPolicy>,
    isolated_sprint: bool,
) -> CoreResult<Value> {
    start_worktree_with(
        store,
        project,
        actor,
        command,
        machine_root,
        None,
        policy,
        isolated_sprint,
        None,
    )
}

/// Admit a parallel-planning member into its witnessed shared sprint checkout.
pub fn start_native_shared_sprint_member(
    store: &Store,
    project: &str,
    actor: &str,
    command: &Value,
    machine_root: &std::path::Path,
    policy: Option<NativeExecutionPolicy>,
    parallel: &SprintParallelStart,
) -> CoreResult<Value> {
    start_worktree_with(
        store,
        project,
        actor,
        command,
        machine_root,
        None,
        policy,
        false,
        Some(parallel),
    )
}

fn require_sprint_peer_stage(
    db: &rusqlite::Connection,
    project: &str,
    batch: &SprintParallelStart,
) -> CoreResult<()> {
    if batch.cohort.is_some()
        && db.query_row(
            "SELECT EXISTS(SELECT 1 FROM runtime_events ev JOIN runtime_tasks rt USING(task_id)
                 JOIN workspace_executions x ON x.runtime_task_id=rt.task_id
                 JOIN workspace_tasks d ON d.execution_id=x.execution_id AND d.task_id=x.task_id
                 WHERE d.project_id=?1 AND ev.type='SPRINT_PARALLEL_ADMITTED' AND ev.actor='runtime'
                   AND json_extract(ev.payload_json,'$.batch_id')=?2
                   AND rt.state NOT IN ('CREATED','PLANNING','PLAN_READY','EXECUTING'))",
            (project, &batch.batch_id),
            |row| row.get::<_, bool>(0),
        )?
    {
        return refuse("stale_sprint_selection");
    }
    Ok(())
}

fn parallel_start_digest(
    digest: String,
    parallel: Option<&SprintParallelStart>,
) -> CoreResult<String> {
    match parallel {
        Some(batch) => Ok(crate::digest(&serde_json::to_vec(
            &json!({"startDigest":digest,"sprintParallel":batch}),
        )?)),
        None => Ok(digest),
    }
}

fn start_worktree(
    store: &Store,
    project: &str,
    actor: &str,
    command: &Value,
    machine_root: &std::path::Path,
    rework: Option<StartRework<'_>>,
) -> CoreResult<Value> {
    start_worktree_with(
        store,
        project,
        actor,
        command,
        machine_root,
        rework,
        None,
        false,
        None,
    )
}

fn start_worktree_with(
    store: &Store,
    project: &str,
    actor: &str,
    command: &Value,
    machine_root: &std::path::Path,
    rework: Option<StartRework<'_>>,
    policy: Option<NativeExecutionPolicy>,
    isolated_sprint: bool,
    parallel: Option<&SprintParallelStart>,
) -> CoreResult<Value> {
    workspace_protocol::validate("Command", command)
        .map_err(|_| CoreError::Refused("invalid_workspace_request"))?;
    if command["operation"] != "tasks.start"
        || command["projectId"] != project
        || command["actorId"] != actor
        || command["protocol"]["major"] != 1
    {
        return refuse("unauthorized");
    }
    let request = command["requestId"]
        .as_str()
        .ok_or(CoreError::Refused("invalid_request"))?;
    let draft = command["target"]
        .as_str()
        .ok_or(CoreError::Refused("invalid_target"))?;
    let digest = match &rework {
        Some(r) => start_rework_digest(r.request)?,
        None => start_digest(command, None, None, policy)?,
    };
    let digest = parallel_start_digest(digest, parallel)?;
    let replay = store.read(|db| {
        let authorized: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM workspace_projects WHERE project_id=? AND project_root=? AND activated_by=?)",
            (project, store.key().checkout_root().to_string_lossy().as_ref(), actor),
            |row| row.get(0),
        )?;
        if !authorized {
            return refuse("unauthorized");
        }
        let prior: Option<(String, String)> = db.query_row(
            "SELECT digest,receipt_json FROM workspace_requests WHERE project_id=? AND actor_id=? AND request_id=?",
            (project, actor, request),
            |row| Ok((row.get(0)?, row.get(1)?)),
        ).optional()?;
        if let Some((old, encoded)) = prior {
            if old != digest {
                return refuse("payload_conflict");
            }
            return Ok(Some(serde_json::from_str::<Value>(&encoded)?));
        }
        if let Some(batch) = parallel {
            require_sprint_peer_stage(db, project, batch)?;
        }
        crate::deliverables::ready(store, db, project, draft)?
            .map_err(|issue| CoreError::Refused(issue.code))?;
        Ok(None)
    })?;
    if let Some(receipt) = replay {
        return Ok(json!({"receipt":receipt,"fresh":false}));
    }
    let reserve = worktrees::reserve(store, project, actor, request, draft, &digest, command)?;
    use worktrees::Reservation::*;
    let (plan, witness, provision_ms) = match reserve {
        Replay(receipt) => return Ok(json!({"receipt":receipt,"fresh":false})),
        Refused(error) => return refuse(error),
        Observed(plan, witness) => {
            if plan
                .verify_initial(store.key().checkout_root(), &witness)
                .is_err()
            {
                worktrees::mark(
                    store,
                    project,
                    actor,
                    request,
                    "uncertain",
                    "worktree_uncertain",
                )?;
                return refuse("worktree_uncertain");
            }
            (plan, witness, None)
        }
        New {
            title,
            existing_branch,
        } => {
            // Members of a sprint that shares one worktree reuse the first member's
            // checkout; the first member provisions it, named after the sprint.
            let shared = worktrees::shared_marker(store, project, draft)?;
            if existing_branch.is_some()
                && (shared.is_some() || isolated_sprint || policy.is_some())
            {
                worktrees::mark(
                    store,
                    project,
                    actor,
                    request,
                    "failed-known",
                    "worktree_branch_sprint_conflict",
                )?;
                return refuse("worktree_branch_sprint_conflict");
            }
            if policy == Some(NativeExecutionPolicy::AutomaticContinuation)
                && shared.is_none()
                && !isolated_sprint
            {
                worktrees::mark(
                    store,
                    project,
                    actor,
                    request,
                    "failed-known",
                    "worktree_git_failed",
                )?;
                return refuse("native_worktree_unavailable");
            }
            if let Some((sprint, _)) = &shared {
                if let Some((plan, witness)) =
                    worktrees::shared_binding(store, project, sprint, draft)?
                {
                    if plan.verify(store.key().checkout_root(), &witness).is_err() {
                        worktrees::mark(
                            store,
                            project,
                            actor,
                            request,
                            "failed-known",
                            "worktree_unavailable",
                        )?;
                        return refuse("worktree_unavailable");
                    }
                    worktrees::save_plan(store, project, actor, request, &plan)?;
                    worktrees::save_witness(store, project, actor, request, &witness)?;
                    let result = admit_native_start(
                        store,
                        project,
                        actor,
                        command,
                        None,
                        None,
                        policy,
                        Some((&plan, &witness, None)),
                        rework,
                        parallel,
                    );
                    if matches!(&result, Err(error) if error.code() == "stale_sprint_selection") {
                        // This admission only observed a previously bound
                        // shared worktree. No external effect needs recovery.
                        worktrees::mark(
                            store,
                            project,
                            actor,
                            request,
                            "failed-known",
                            "stale_sprint_selection",
                        )?;
                    }
                    return result;
                }
            }
            let (plan_key, plan_title) = match &shared {
                Some((sprint, title)) => (sprint.as_str(), title.as_str()),
                None => (draft, title.as_str()),
            };
            let root = store.key().checkout_root();
            let planned = match existing_branch {
                Some(branch) => worktrees::plan_existing(
                    root,
                    machine_root,
                    project,
                    plan_key,
                    plan_title,
                    &branch,
                ),
                None => worktrees::plan(root, machine_root, project, plan_key, plan_title),
            };
            let plan = match planned {
                Ok(plan) => plan,
                Err(error) => {
                    worktrees::mark(store, project, actor, request, "failed-known", error.code())?;
                    return Err(error);
                }
            };
            worktrees::save_plan(store, project, actor, request, &plan)?;
            let started = std::time::Instant::now();
            let witness = match plan.provision(store.key().checkout_root()) {
                Ok(witness) => witness,
                Err(err)
                    if matches!(
                        err.code(),
                        "worktree_branch_occupied" | "worktree_branch_unavailable"
                    ) =>
                {
                    worktrees::mark(store, project, actor, request, "failed-known", err.code())?;
                    return Err(err);
                }
                Err(_) => {
                    worktrees::mark(
                        store,
                        project,
                        actor,
                        request,
                        "uncertain",
                        "worktree_uncertain",
                    )?;
                    return refuse("worktree_uncertain");
                }
            };
            let provision_ms = u64::try_from(started.elapsed().as_millis())
                .unwrap_or(u64::MAX)
                .max(1);
            worktrees::save_witness(store, project, actor, request, &witness)?;
            (plan, witness, Some(provision_ms))
        }
    };
    admit_native_start(
        store,
        project,
        actor,
        command,
        None,
        None,
        policy,
        Some((&plan, &witness, provision_ms)),
        rework,
        parallel,
    )
}

#[allow(clippy::too_many_arguments)]
fn admit_native_start(
    store: &Store,
    project: &str,
    actor: &str,
    command: &Value,
    client: Option<(&str, &Value)>,
    capture: Option<&crate::input::Capture>,
    policy: Option<NativeExecutionPolicy>,
    worktree: Option<(&worktrees::Worktree, &worktrees::Witness, Option<u64>)>,
    rework: Option<StartRework<'_>>,
    parallel: Option<&SprintParallelStart>,
) -> CoreResult<Value> {
    workspace_protocol::validate("Command", command)
        .map_err(|_| CoreError::Refused("invalid_workspace_request"))?;
    if command["operation"] != "tasks.start"
        || command["projectId"] != project
        || command["actorId"] != actor
        || command["protocol"]["major"] != 1
    {
        return refuse("unauthorized");
    }
    let request = command["requestId"]
        .as_str()
        .ok_or(CoreError::Refused("invalid_request"))?;
    let draft = command["target"]
        .as_str()
        .ok_or(CoreError::Refused("invalid_target"))?;
    let digest = match &rework {
        Some(r) => start_rework_digest(r.request)?,
        None => start_digest(command, client, capture, policy)?,
    };
    let digest = parallel_start_digest(digest, parallel)?;
    let derived_parallel = match (parallel, worktree) {
        (Some(batch), Some((plan, witness, _)))
            if batch.cohort.is_none()
                && batch.members.first().is_some_and(|first| first == draft) =>
        {
            plan.verify(store.key().checkout_root(), witness)?;
            observe_sprint_checkout_base(&plan.path)
                .filter(|(branch, _)| branch == &plan.branch)
                .map(|(branch, head)| SprintParallelStart {
                    cohort: Some(SprintCheckoutCohort {
                        id: batch.batch_id.clone(),
                        members: batch.members.clone(),
                        branch,
                        head,
                    }),
                    ..batch.clone()
                })
        }
        _ => None,
    };
    let parallel = derived_parallel.as_ref().or(parallel);
    store.write(|db| {
        let binding: Option<(String,String)> = db.query_row(
            "SELECT project_root,activated_by FROM workspace_projects WHERE project_id=?",
            [project], |r| Ok((r.get(0)?,r.get(1)?))).optional()?;
        if binding != Some((store.key().checkout_root().to_string_lossy().into_owned(), actor.into())) {
            return refuse("unauthorized");
        }
        let prior: Option<(String,String)> = db.query_row(
            "SELECT digest,receipt_json FROM workspace_requests WHERE project_id=? AND actor_id=? AND request_id=?",
            (project,actor,request), |r| Ok((r.get(0)?,r.get(1)?))).optional()?;
        if let Some((old, encoded)) = prior {
            return if old == digest { Ok(json!({"receipt":serde_json::from_str::<Value>(&encoded)?,"fresh":false})) }
                else { refuse("payload_conflict") };
        }
        if worktree.is_none() {
            worktrees::check_request(db, project, actor, request, &digest, false)?;
        }
        let row: Option<(String,i64,Option<String>)> = db.query_row(
            "SELECT t.description,t.version,t.execution_id FROM workspace_tasks t
             JOIN workspace_task_options o USING(task_id) WHERE t.project_id=? AND t.task_id=?",
            (project,draft), |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?))).optional()?;
        let (goal,version,existing) = row.ok_or(CoreError::Refused("task_not_found"))?;
        let options = crate::workspace_task_options::read_tx(db, draft)?
            .ok_or(CoreError::Refused("task_not_found"))?;
        if command["expectedVersion"] != version.to_string() { return refuse("stale_version"); }
        if existing.is_some() { return refuse("busy"); }
        if !command["ownerEpoch"].is_null() { return refuse("stale_owner_epoch"); }
        let mut options = options;
        if options.get("deletingSprint").is_some() {return refuse("sprint_deleting");}
        let inputs = crate::deliverables::ready(store, db, project, draft)?
            .map_err(|issue| CoreError::Refused(issue.code))?;
        match (options["checkout"]["kind"].as_str(), worktree) {
            (Some("worktree"), Some((plan, _, _))) => {
                options["checkout"] = plan.projection();
                if options.get("sprintWorktree").is_some() {
                    options["checkout"]["shared"] = json!(true);
                }
                options["baseRevision"] = json!(plan.base_sha);
            }
            (None | Some("main"), None) => {
                if worktrees::has_unresolved(db, project, draft)? {
                    return refuse("worktree_uncertain");
                }
            }
            (_, Some(_)) => return refuse("worktree_binding_invalid"),
            _ => return refuse("native_worktree_unavailable"),
        }
        // Saved owner settings are honoured as in Python `_dispatch_workspace_start`;
        // the host qualified their route before admission. Incoming clients bring
        // their own session settings instead.
        let has_files = options.get("attachments").is_some_and(|v| v.as_array().is_none_or(|a| !a.is_empty()));
        if client.is_some() && (options.get("settings").is_some() || has_files) {
            return refuse("native_start_options_unavailable");
        }
        // A desktop draft's files are decoded and checked in this same transaction, so
        // the retained bodies are exactly the draft version being started.
        let draft_capture = if has_files { Some(crate::input::capture_from_wire(&options["attachments"])?) } else { None };
        let saved = if client.is_none() { saved_settings(&options)? } else { None };
        if options["checkout"]["kind"] == "main" {
            if let Some(branch) = options["checkout"]["existingBranch"].as_str() {
                worktrees::check_project_branch(store.key().checkout_root(), branch)?;
            }
        }
        if let Some(batch) = parallel {
            let selected_checkout = if worktree.is_some() {
                options["sprintWorktree"]["sprintId"] == batch.sprint_id
                    && batch.cohort.as_ref().is_none_or(|cohort| {
                        worktree.is_some_and(|(plan, _, _)| plan.branch == cohort.branch)
                    })
            } else {
                options["checkout"]["kind"].as_str().is_none_or(|kind| kind == "main")
            };
            if !selected_checkout || rework.is_some() || client.is_some()
                || !batch.members.iter().any(|member| member == draft)
                || !(2..=4).contains(&batch.members.len())
            {
                return refuse("sprint_parallel_start_invalid");
            }
            require_sprint_peer_stage(db, project, batch)?;
        }
        let task = format!("t_{}",uuid::Uuid::new_v4().simple());
        // Start does not hold the whole checkout: structured writers are
        // admitted by their effective write scope and fenced at the effect.
        // File bodies stay in private retention; the event keeps only their descriptors.
        let mut event_options = options.clone();
        if let Some(m) = event_options.as_object_mut() { m.remove("attachments"); }
        store.bind_task_checkout(db)?;
        db.execute("INSERT INTO tasks VALUES (?,?,?)", (&task,store.key().checkout_root().to_str(),crate::now()))?;
        let initial = crate::lifecycle::domain::insert_started_task_tx(db, &task, &goal)?;
        let owner = crate::ownership::acquire_tx(db,&task,actor,None)?;
        crate::lifecycle::event_tx(db,&task,"TASK_CREATED",json!({"execution_host":"rust"}))?;
        if let Some(designation) = options.get("projectReleaseQualification") {
            if options.get("releaseQualification").is_some() {
                return refuse("ambiguous_release_qualification");
            }
            let designation = serde_json::from_value(designation.clone())?;
            crate::lifecycle::project_release::bind_task_tx(db, project, &task, &designation)?;
        }
        if let Some(designation) = options.get("releaseQualification") {
            let policy = serde_json::from_value(designation.clone())?;
            crate::lifecycle::release_qualification::bind_tx(db, &task, policy)?;
        }
        if policy == Some(NativeExecutionPolicy::AutomaticContinuation) {
            crate::lifecycle::automatic::bind_tx(db, &task)?;
        }
        if policy == Some(NativeExecutionPolicy::SprintPlanning) {
            crate::lifecycle::sprint_planning::bind_tx(db, &task)?;
        }
        crate::routing::snapshot_tx(db, &task, store.key().checkout_root())?;
        crate::lifecycle::event_tx(db,&task,"TASK_STATE_CHANGED",json!({"previous":"CREATED","state":initial}))?;
        crate::lifecycle::event_tx(db,&task,"NATIVE_START_ADMITTED",json!({"draft":draft,"request":request,"goal":goal,"options":event_options}))?;
        if let Some(batch) = parallel {
            crate::lifecycle::event_tx(
                db, &task, "SPRINT_PARALLEL_ADMITTED", serde_json::to_value(batch)?,
            )?;
        }
        if !inputs.is_empty() {
            crate::lifecycle::event_tx(db, &task, "SPRINT_INPUTS_BOUND", json!({"revision":0,"inputs":inputs}))?;
        }
        if let Some((plan, witness, provision_ms)) = worktree {
            worktrees::bind_tx(db, project, actor, request, draft, version, &task, plan, witness)?;
            crate::workspace_task_options::write_tx(db, draft, &options)?;
            if let Some(ms) = provision_ms {
                crate::lifecycle::event_tx(db, &task, "NATIVE_WORKTREE_PROVISION_TIME",
                    json!({"checkout_id":plan.id,"elapsed_ms":ms}))?;
            }
        }
        let execution = bind_native_execution_tx(db,store,project,actor,draft,&task,&owner)?;
        if policy == Some(NativeExecutionPolicy::PausedPullResolver) {
            if client.is_some() || worktree.is_some() || rework.is_some() {
                return refuse("invalid_pull_resolver");
            }
            crate::lifecycle::event_tx(db, &task, "WORKSPACE_PULL_RESOLVER", json!({"request":request}))?;
            crate::lifecycle::domain::owner_pause_as_tx(db, &task, &owner, request, false, 0,
                crate::lifecycle::domain::PauseInitiator::Runtime)?;
        }
        if let Some(settings) = &saved {
            let session: String = db.query_row("SELECT acp_session_id FROM workspace_executions WHERE execution_id=?",
                [&execution], |r| r.get(0))?;
            let mode = settings["mode"].as_str().ok_or(CoreError::Refused("native_task_settings_invalid"))?;
            crate::access::switch_tx(db, &task, mode, &session, "acp_pre_task_selection")?;
            crate::lifecycle::event_tx(db,&task,"NATIVE_TASK_SETTINGS",
                json!({"settings":settings,"activation":"initial"}))?;
        }
        if let Some(capture) = &draft_capture {
            // The draft's files become the task's first source revision, committed
            // with the admission; the first engine prompt of every session carries them.
            let session: String = db.query_row("SELECT acp_session_id FROM workspace_executions WHERE execution_id=?",
                [&execution], |r| r.get(0))?;
            capture.persist(store, db, &task, &session, &goal)?;
        }
        if let Some((session, settings)) = client {
            let changed = db.execute(
                "UPDATE acp_host_sessions SET task_id=? WHERE session_id=? AND project_root=?
                 AND task_id IS NULL AND json_extract(client_info,'$.name')='cortex-rust-acp'",
                (&task,session,store.key().checkout_root().to_str()))?;
            if changed != 1 { return refuse("incoming_session_binding_conflict"); }
            let mode = crate::access::session(db, session)?;
            let explicit: bool = db.query_row("SELECT EXISTS(SELECT 1 FROM acp_session_access_defaults WHERE session_id=? AND selected_mode IS NOT NULL)",
                [session], |r|r.get(0))?;
            crate::access::switch_tx(db, &task, &mode, session,
                if explicit {"acp_pre_task_selection"} else {"runtime_session_default"})?;
            crate::lifecycle::event_tx(db,&task,"NATIVE_TASK_SETTINGS",
                json!({"settings":settings,"activation":"initial"}))?;
            let seq:i64=db.query_row("SELECT coalesce(max(seq),-1)+1 FROM (
                SELECT max(seq) AS seq FROM host_transcript WHERE session_id=? UNION ALL
                SELECT max(seq) FROM host_updates WHERE session_id=?)", (session,session),|r|r.get(0))?;
            let attachments=match capture {Some(c)=>c.persist(store,db,&task,session,&goal)?,None=>json!([])};
            let text = crate::store::journal::store_body(db, session, seq, "text", &goal)?;
            db.execute("INSERT INTO host_transcript(session_id,seq,kind,text,attachments_json,created_at) VALUES (?,?,'user_message',?,?,?)",
                (session,seq,text,attachments.to_string(),crate::now()))?;
        }
        // The owner's language is recorded at task start (task_language) for its readers.
        crate::assignment_brief::record_language_tx(db,&task)?;
        db.execute("INSERT INTO workspace_starts(execution_id,task_id,project_id,actor_id,request_id,source_origin,source_event_id,state,created_at)
            VALUES (?,?,?,?,?,?,?,'claimed',?)",
            (&execution,draft,project,actor,request,"native-desktop",format!("native:{execution}"),crate::now()))?;
        let mut reply = receipt(command,"recorded",&execution,1);
        if let Some(rework) = rework {
            let b = control::binding(db, &store.key().checkout_root().to_string_lossy(), project, actor, &execution)?;
            let event = crate::lifecycle::event_tx(db, &task, "TASK_REOPENED", json!({
                "origin":"owner_rework","previous":"NOT_STARTED","revision":0,
                "request":request,"closed":rework.history,"baseRevision":options["baseRevision"]
            }))?;
            control::owner_message_tx(store, db, &b, rework.request, rework.capture, crate::TaskState::Planning, false)?;
            reply["done"] = json!(true);
            reply["state"] = json!("PLANNING");
            reply["reworkEvent"] = json!(event.to_string());
            reply["baseRevision"] = options["baseRevision"].clone();
        }
        db.execute("INSERT INTO workspace_requests VALUES (?,?,?,?,?,?)",
            (project,actor,request,"tasks.start",digest,serde_json::to_string(&reply)?))?;
        Ok(json!({"receipt":reply,"fresh":true,"task":task,"owner":{"owner":owner.owner,"epoch":owner.epoch},"goal":goal}))
    })
}

pub struct DraftReply {
    pub receipt: Value,
    pub fresh: bool,
}
pub(crate) fn receipt(request: &Value, outcome: &str, target: &str, version: i64) -> Value {
    json!({"requestId":request["requestId"],"outcome":outcome,"target":target,
        "entityVersion":version.to_string(),"recordedAt":crate::now()})
}
/// The caller supplies transport-bound project/actor identities, never model authority.
/// Attachment-bearing creates stay on the retained adapter until native byte validation
/// and capture are qualified. Refusal happens before opening a transaction.
pub fn create_draft(
    store: &Store,
    project: &str,
    actor: &str,
    command: &Value,
) -> CoreResult<DraftReply> {
    admit_draft(
        store,
        project,
        actor,
        command,
        DraftAdmission::Ordered(None),
    )
}

/// Trusted service entry point; the marker is not a command payload field and
/// does not select an execution policy or link the task to the sprint's run.
pub fn create_sprint_planning_draft(
    store: &Store,
    project: &str,
    actor: &str,
    command: &Value,
    sprint: &str,
) -> CoreResult<DraftReply> {
    workspace_protocol::core::identity(sprint).map_err(CoreError::Refused)?;
    admit_draft(
        store,
        project,
        actor,
        command,
        DraftAdmission::Ordered(Some(sprint)),
    )
}

enum DraftAdmission<'a> {
    Ordered(Option<&'a str>),
    Prepare { id: &'a str },
    Materialize { id: &'a str, created_at: &'a str },
}

/// Validate against one committed snapshot. The executor must durably reserve
/// the request and persist the exact receipt before acknowledging a fresh entry.
pub(crate) fn prepare_owner_draft(
    store: &Store,
    project: &str,
    actor: &str,
    command: &Value,
    id: &str,
) -> CoreResult<DraftReply> {
    admit_draft(
        store,
        project,
        actor,
        command,
        DraftAdmission::Prepare { id },
    )
}

/// Both the task identity and time come from the persisted receipt. They are
/// never fields a client can set in the wire command.
pub(crate) fn materialize_owner_draft(
    store: &Store,
    project: &str,
    actor: &str,
    command: &Value,
    id: &str,
    created_at: &str,
) -> CoreResult<DraftReply> {
    chrono::DateTime::parse_from_rfc3339(created_at)
        .map_err(|_| CoreError::Refused("invalid_draft_time"))?;
    admit_draft(
        store,
        project,
        actor,
        command,
        DraftAdmission::Materialize { id, created_at },
    )
}

pub(crate) fn owner_draft_conflict(command: &Value, prior: &Value) -> Value {
    receipt(
        command,
        "payload_conflict",
        prior["target"]
            .as_str()
            .unwrap_or_else(|| command["projectId"].as_str().unwrap_or_default()),
        prior["entityVersion"]
            .as_str()
            .and_then(|s| s.parse().ok())
            .unwrap_or(0),
    )
}

fn admit_draft(
    store: &Store,
    project: &str,
    actor: &str,
    command: &Value,
    admission: DraftAdmission<'_>,
) -> CoreResult<DraftReply> {
    let planning_sprint = match admission {
        DraftAdmission::Ordered(sprint) => sprint,
        DraftAdmission::Prepare { id } | DraftAdmission::Materialize { id, .. } => {
            if !id
                .strip_prefix("wt_")
                .is_some_and(|s| s.len() == 32 && uuid::Uuid::parse_str(s).is_ok())
                || command["payload"]
                    .get("projectReleaseQualification")
                    .is_some()
                || command["payload"].get("releaseQualification").is_some()
            {
                return refuse("invalid_workspace_request");
            }
            None
        }
    };
    workspace_protocol::validate("Command", command)
        .map_err(|_| CoreError::Refused("invalid_workspace_request"))?;
    if command["protocol"]["major"] != 1
        || command["operation"] != "tasks.create"
        || command["projectId"] != project
        || command["actorId"] != actor
    {
        return refuse("unauthorized");
    }
    if command["payload"]["checkout"]
        .get("existingBranch")
        .is_some()
        && (command["protocol"]["minor"].as_u64().unwrap_or_default() < 21
            || planning_sprint.is_some())
    {
        return refuse("invalid_workspace_request");
    }
    // Draft files are retained with the draft and checked against the wire limits
    // now, so a Start can never meet a body it would have to refuse.
    if let Some(files) = command["payload"].get("attachments") {
        crate::input::capture_from_wire(files)?;
    }
    let description = command["payload"]["description"]
        .as_str()
        .ok_or(CoreError::Refused("description_required"))?;
    if description.trim().is_empty() {
        return refuse("description_required");
    }
    let draft_title = command["payload"]["draftTitle"].as_str().map(str::trim);
    if draft_title.is_some_and(str::is_empty)
        || draft_title.is_some() && command["protocol"]["minor"].as_u64().unwrap_or_default() < 17
    {
        return refuse("invalid_workspace_request");
    }
    let request = command["requestId"]
        .as_str()
        .ok_or(CoreError::Refused("invalid_request"))?;
    // serde_json's default sorted map and compact UTF-8 encoding match storage.encode.
    // Keep the digest of ordinary creates unchanged for retained receipts. A
    // planner receipt is replayable only with the same trusted sprint identity.
    let digest = crate::digest(&match planning_sprint {
        Some(sprint) => serde_json::to_vec(&(command, sprint))?,
        None => serde_json::to_vec(command)?,
    });
    let replay = |(old_digest, encoded): (String, String)| -> CoreResult<DraftReply> {
        let old: Value = serde_json::from_str(&encoded)?;
        let receipt = if old_digest == digest {
            old
        } else {
            owner_draft_conflict(command, &old)
        };
        Ok(DraftReply {
            receipt,
            fresh: false,
        })
    };
    let invalid = command["target"] != project || !command["ownerEpoch"].is_null();
    let new_receipt = |id: &str| {
        if invalid {
            receipt(
                command,
                "invalid_request",
                command["target"].as_str().unwrap_or(project),
                0,
            )
        } else {
            receipt(command, "recorded", id, 1)
        }
    };
    if let DraftAdmission::Prepare { id } = admission {
        if let Some(prior) = store.file_draft_admission(project, actor, request)? {
            return match prior {
                Some(prior) => replay(prior),
                None => Ok(DraftReply {
                    receipt: new_receipt(id),
                    fresh: true,
                }),
            };
        }
    }
    let apply = |db: &rusqlite::Transaction<'_>| {
        let binding: Option<(String, String)> = db
            .query_row(
                "SELECT project_root,activated_by FROM workspace_projects WHERE project_id=?",
                [project],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        if binding
            != Some((
                store.key().checkout_root().to_string_lossy().into_owned(),
                actor.into(),
            ))
        {
            return refuse("unauthorized");
        }
        let prior: Option<(String,String)> = db.query_row(
            "SELECT digest,receipt_json FROM workspace_requests WHERE project_id=? AND actor_id=? AND request_id=?",
            (project,actor,request), |r| Ok((r.get(0)?,r.get(1)?))).optional()?;
        if let Some(prior) = prior {
            return replay(prior);
        }
        if let Some(declared) = command["payload"].get("projectReleaseQualification") {
            if command["payload"].get("releaseQualification").is_some() {
                return refuse("ambiguous_release_qualification");
            }
            let designation = serde_json::from_value(declared.clone())?;
            crate::lifecycle::project_release::validate_designation(db, project, &designation)?;
        }
        let id = match admission {
            DraftAdmission::Ordered(_) if !invalid => {
                format!("wt_{}", uuid::Uuid::new_v4().simple())
            }
            DraftAdmission::Ordered(_) => String::new(),
            DraftAdmission::Prepare { id } | DraftAdmission::Materialize { id, .. } => {
                id.to_owned()
            }
        };
        let mut result = new_receipt(&id);
        match admission {
            DraftAdmission::Prepare { .. } => {
                return Ok(DraftReply {
                    receipt: result,
                    fresh: true,
                })
            }
            DraftAdmission::Materialize { created_at, .. } => {
                result["recordedAt"] = json!(created_at)
            }
            DraftAdmission::Ordered(_) => {}
        }
        if !invalid {
            let id = result["target"]
                .as_str()
                .ok_or(CoreError::Refused("invalid_workspace_request"))?;
            db.execute("INSERT INTO workspace_tasks(task_id,project_id,description,created_at) VALUES (?,?,?,?)",
                (id,project,description,result["recordedAt"].as_str()))?;
            let mut options = command["payload"].clone();
            options.as_object_mut().unwrap().remove("description");
            if let Some(title) = draft_title {
                options["draftTitle"] = json!(title);
            }
            if let Some(sprint) = planning_sprint {
                options["planningSprintId"] = json!(sprint);
            }
            crate::workspace_task_options::write_tx(db, id, &options)?;
            db.execute(
                "UPDATE workspace_projects SET version=version+1 WHERE project_id=?",
                [project],
            )?;
            append_public_tx(db, project, id, "task", 1)?;
        }
        db.execute(
            "INSERT INTO workspace_requests VALUES (?,?,?,?,?,?)",
            (
                project,
                actor,
                request,
                "tasks.create",
                &digest,
                serde_json::to_string(&result)?,
            ),
        )?;
        let version: i64 = db.query_row(
            "SELECT version FROM workspace_projects WHERE project_id=?",
            [project],
            |r| r.get(0),
        )?;
        append_public_tx(db, project, project, "unknown", version)?;
        Ok(DraftReply {
            receipt: result,
            fresh: true,
        })
    };
    match admission {
        DraftAdmission::Prepare { .. } => store.read_transaction(apply),
        _ => store.write(apply),
    }
}

/// One draft of a batch the service creates for a single owner action: an identity
/// the caller derives from what the draft is for, its request text and its
/// `tasks.create` options (no description, no attachments).
pub struct BatchDraft<'a> {
    pub task_id: &'a str,
    pub description: &'a str,
    pub options: &'a Value,
    /// Files the draft starts with (`Attachments` wire form), kept in its options.
    pub attachments: Option<&'a Value>,
}

/// Creates every draft of one owner action inside the caller's transaction, so the
/// caller's own record of that action commits or rolls back together with them.
/// The project binding is checked as for `create_draft`, and each draft as a
/// `tasks.create` payload, before anything is written. An identity that already
/// names a draft of this project is kept as it is (a retry of the same batch); an
/// identity held by another project refuses the whole batch. Returns how many
/// drafts were created now.
pub fn create_drafts_tx(
    db: &rusqlite::Transaction<'_>,
    root: &str,
    project: &str,
    actor: &str,
    drafts: &[BatchDraft<'_>],
) -> CoreResult<usize> {
    let binding: Option<(String, String)> = db
        .query_row(
            "SELECT project_root,activated_by FROM workspace_projects WHERE project_id=?",
            [project],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    if binding != Some((root.into(), actor.into())) {
        return refuse("unauthorized");
    }
    for draft in drafts {
        sprint_member_defaults(draft.options)?;
        let mut payload = draft.options.clone();
        let fields = payload
            .as_object_mut()
            .ok_or(CoreError::Refused("invalid_workspace_request"))?;
        if fields.contains_key("description") || fields.contains_key("attachments") {
            return refuse("invalid_workspace_request");
        }
        fields.insert("description".into(), json!(draft.description));
        // Host-side options do not form part of the wire payload.
        if let Some(fields) = payload.as_object_mut() {
            if let Some(title) = fields.remove("draftTitle") {
                if !title
                    .as_str()
                    .is_some_and(|t| !t.trim().is_empty() && t.chars().count() <= 200)
                {
                    return refuse("invalid_workspace_request");
                }
            }
            fields.remove("sprintWorktree");
            fields.remove("sprintDeliverables");
            fields.remove("sprintChatLanguage");
            fields.remove("sprintMemberDefaults");
        }
        workspace_protocol::validate("CreatePayload", &payload)
            .map_err(|_| CoreError::Refused("invalid_workspace_request"))?;
        if draft.description.trim().is_empty() || draft.task_id.is_empty() {
            return refuse("description_required");
        }
        if let Some(files) = draft.attachments {
            crate::input::capture_from_wire(files)?;
        }
    }
    let mut created = 0;
    for draft in drafts {
        let held: Option<String> = db
            .query_row(
                "SELECT project_id FROM workspace_tasks WHERE task_id=?",
                [draft.task_id],
                |r| r.get(0),
            )
            .optional()?;
        match held {
            Some(owner) if owner == project => continue,
            Some(_) => return refuse("payload_conflict"),
            None => {}
        }
        db.execute(
            "INSERT INTO workspace_tasks(task_id,project_id,description,created_at) VALUES (?,?,?,?)",
            (draft.task_id, project, draft.description, crate::now()),
        )?;
        let mut stored = draft.options.clone();
        if let Some(files) = draft
            .attachments
            .filter(|f| f.as_array().is_some_and(|a| !a.is_empty()))
        {
            stored["attachments"] = files.clone();
        }
        crate::workspace_task_options::write_tx(db, draft.task_id, &stored)?;
        append_public_tx(db, project, draft.task_id, "task", 1)?;
        created += 1;
    }
    if created > 0 {
        db.execute(
            "UPDATE workspace_projects SET version=version+1 WHERE project_id=?",
            [project],
        )?;
        let version: i64 = db.query_row(
            "SELECT version FROM workspace_projects WHERE project_id=?",
            [project],
            |r| r.get(0),
        )?;
        append_public_tx(db, project, project, "unknown", version)?;
    }
    Ok(created)
}

/// Read-only desktop report page. The report must be a published `report` edition of a runtime
/// task that a workspace execution of this project is bound to; anything else (another project's
/// store, an unbound task, a pipeline, a draft) is `not_found`. Paging and the digest and cursor
/// binding are the same bounded reader the workers' `read_report` uses.
pub fn read_report_page(
    store: &Store,
    project: &str,
    report: &str,
    cursor: Option<&str>,
    limit: usize,
) -> CoreResult<Value> {
    let row: Option<(String, String, String)> = store.read(|db| {
        Ok(db
            .query_row(
                "SELECT r.task_id,r.kind,(SELECT e.title FROM editions e WHERE e.report_id=r.id ORDER BY e.sequence DESC LIMIT 1)
                 FROM reports r
                 WHERE r.id=? AND EXISTS(SELECT 1 FROM workspace_executions x JOIN workspace_tasks t ON t.task_id=x.task_id
                   WHERE x.runtime_task_id=r.task_id AND t.project_id=?)",
                (report, project),
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?)
    })?;
    let Some((task, kind, title)) = row else {
        return refuse("not_found");
    };
    if kind != "report" {
        return refuse("not_found");
    }
    let page =
        crate::store::documents::Publisher::new(store).read_report(&task, report, cursor, limit)?;
    Ok(
        json!({"reportId":report,"title":title,"sha256":page.sha256,"markdown":page.markdown,
        "totalCharacters":page.total_characters,"partial":page.next_cursor.is_some(),
        "nextCursor":page.next_cursor}),
    )
}

#[cfg(test)]
mod profile_tests {
    use super::*;

    #[test]
    fn member_defaults_carry_a_profile_reference_and_refuse_a_malformed_one() {
        let ok = json!({"sprintMemberDefaults":{"mode":"guarded","language":"auto","profile":{"id":"profile-2","digest":"a".repeat(64)}}});
        assert!(saved_settings(&ok).unwrap().is_some());
        let unpinned = json!({"sprintMemberDefaults":{"mode":"guarded","language":"auto","profile":{"id":"profile-2"}}});
        assert!(saved_settings(&unpinned).unwrap().is_some());
        let bad = json!({"sprintMemberDefaults":{"mode":"guarded","language":"auto","profile":{"digest":"zz"}}});
        assert!(saved_settings(&bad).is_err());
        let extra = json!({"sprintMemberDefaults":{"mode":"guarded","language":"auto","other":1}});
        assert!(saved_settings(&extra).is_err());
    }
    #[test]
    fn full_task_settings_accept_a_profile_reference() {
        let settings = json!({"settings":{"model":"m","effort":"","mode":"guarded","language":"auto","profile":{"id":"profile-2"}}});
        assert!(saved_settings(&settings).unwrap().is_some());
    }
}

#[test]
fn owner_draft_snapshot_preserves_receipt_and_options_on_replay() -> CoreResult<()> {
    struct Scratch(std::path::PathBuf);
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let root = std::env::temp_dir().join(format!("owner-draft-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir(&root)?;
    let root = Scratch(root);
    let store = Store::open(
        crate::ProjectKey::new(&root.0, crate::StoreChannel::Dev)?,
        crate::OpenMode::Initialize,
    )?;
    store.write(|db| {
        db.execute(
            "INSERT INTO workspace_projects VALUES ('project',?,'owner','now',1)",
            [store.key().checkout_root().to_string_lossy().as_ref()],
        )?;
        Ok(())
    })?;
    let mut command = json!({
        "protocol":{"major":1,"minor":17},"projectId":"project","actorId":"owner",
        "requestId":"draft-snapshot","operation":"tasks.create","target":"project",
        "expectedVersion":"0","ownerEpoch":null,
        "payload":{"description":"Original","checkout":{"kind":"main"},"draftTitle":"  Title  "}
    });
    let id = format!("wt_{}", uuid::Uuid::new_v4().simple());
    let prepare = |command: &Value| prepare_owner_draft(&store, "project", "owner", command, &id);
    let mut invalid = command.clone();
    invalid["payload"]["draftTitle"] = json!("  ");
    assert!(prepare(&invalid).is_err());
    let prepared = prepare(&command)?;
    assert!(prepared.fresh);
    assert_eq!(prepared.receipt["target"], id);
    let timestamp = prepared.receipt["recordedAt"].as_str().unwrap();
    store.read(|db| {
        let count: i64 = db.query_row(
            "SELECT (SELECT count(*) FROM workspace_tasks)+(SELECT count(*) FROM workspace_requests)",
            [], |row| row.get(0),
        )?;
        assert_eq!(count, 0);
        Ok(())
    })?;
    for fresh in [true, false] {
        let saved = materialize_owner_draft(&store, "project", "owner", &command, &id, timestamp)?;
        assert_eq!(saved.fresh, fresh);
        assert_eq!(saved.receipt, prepared.receipt);
    }
    store.read(|db| {
        let created: String = db.query_row(
            "SELECT created_at FROM workspace_tasks WHERE task_id=?",
            [&id],
            |row| row.get(0),
        )?;
        assert_eq!(created, timestamp);
        let options = crate::workspace_task_options::read(db, &id)?.unwrap();
        assert_eq!(
            options,
            json!({"checkout":{"kind":"main"},"draftTitle":"Title"})
        );
        Ok(())
    })?;
    assert_eq!(prepare(&command)?.receipt, prepared.receipt);
    command["payload"]["description"] = json!("Changed");
    let conflict = prepare(&command)?;
    assert!(!conflict.fresh);
    assert_eq!(conflict.receipt["outcome"], "payload_conflict");
    assert_eq!(conflict.receipt["target"], id);
    Ok(())
}

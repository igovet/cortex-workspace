//! Read-only recovery and preflight tools: `task_get_context` (coordinator),
//! `read_capsule` (every channel) and `check_preflight` (every role that runs
//! checks). The recipient is always the authenticated channel itself; no
//! argument selects another task, role or assignment.
use cortex_core::{
    channels::{Credential, Identity},
    recovery_context, CoreError, CoreResult, Store,
};
use rusqlite::OptionalExtension;
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    sync::{Mutex, OnceLock},
};

pub(super) fn supports(name: &str) -> bool {
    matches!(
        name,
        "task_get_context"
            | "read_capsule"
            | "check_preflight"
            | "sprint_graph"
            | "sprint_task_result"
            | "peer_coordination"
    )
}

const NOTHING_NEEDED: &str = "Nothing here needs you: workers are dispatched and the runtime decides next steps. End this turn now instead of polling task_get_context again; the runtime resumes you with a fresh message when a result, question or decision needs you.";
/// Digest of each channel's last `task_get_context` reply, so an unchanged repeat
/// poll costs a compact receipt. Bounded; a lost entry only costs one full resend.
const CONTEXT_MEMORY: usize = 256;
fn last_reads() -> &'static Mutex<HashMap<String, String>> {
    static LAST: OnceLock<Mutex<HashMap<String, String>>> = OnceLock::new();
    LAST.get_or_init(|| Mutex::new(HashMap::new()))
}
fn served_tools(i: &Identity) -> Vec<Value> {
    crate::native_instructions::catalogue(&i.role, i.profile.as_deref(), i.stage.as_deref())
        .unwrap_or_default()
        .into_iter()
        .map(|t| t["name"].clone())
        .collect()
}

/// The task's current runtime context: state, original goal, validated plan,
/// node results, questions with their answers and retained constraints.
pub(super) fn task_context(
    store: &Store,
    i: &Identity,
    channel: &str,
    include_plan: bool,
    batched: bool,
) -> CoreResult<Value> {
    if i.role != "coordinator" {
        return Err(CoreError::Refused("tool_refused"));
    }
    if include_plan {
        let value = store.read(|db| current_plan(db, &i.task))?;
        return if batched {
            Ok(value)
        } else {
            crate::native_commands::defer_json(store, i, value)
        };
    }
    let mut value = store.read(|db| recovery_context::snapshot(db, &i.task))?;
    let nodes_failed = value["current_nodes"]
        .as_array()
        .is_some_and(|n| n.iter().any(|n| n["status"] == "failed"));
    let open_question = value["questions"]
        .as_array()
        .is_some_and(|q| q.iter().any(|q| q["status"] != "answered"));
    let nothing = matches!(
        value["state"].as_str(),
        Some("PLAN_READY" | "EXECUTING" | "REVIEWING")
    ) && !nodes_failed
        && !open_question;
    if nothing {
        value["hint"] = json!(NOTHING_NEEDED);
    }
    let digest = crate::native_project::digest(value.to_string().as_bytes());
    let unchanged = {
        let mut last = last_reads().lock().unwrap();
        let unchanged = last.get(channel) == Some(&digest);
        if last.len() >= CONTEXT_MEMORY && !last.contains_key(channel) {
            last.clear();
        }
        last.insert(channel.to_owned(), digest);
        unchanged
    };
    if !unchanged {
        if batched {
            return Ok(value);
        }
        return defer_keeping_outcomes(store, i, value);
    }
    let mut compact = json!({"unchanged_since_last_read":true,"state":value["state"],"revision":value["revision"]});
    merge(&mut compact, plan_outcomes(&value));
    if let Some(progress) = recovery_context::plan_progress(&value) {
        compact["plan_progress"] = progress;
    }
    if nothing {
        compact["hint"] = json!(NOTHING_NEEDED);
    }
    Ok(compact)
}

/// Read the same proposal view as live steering, including exact fields that
/// were clipped for the prompt. Explicit reads never return an unchanged hint.
pub(super) fn current_plan(db: &rusqlite::Connection, task: &str) -> CoreResult<Value> {
    let (state, revision, raw): (String, i64, Option<String>) = db.query_row(
        "SELECT state,revision,plan_json FROM runtime_tasks WHERE task_id=?",
        [task],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?;
    let mut value = json!({"state":state,"revision":revision,"plan":null});
    if let Some(raw) = raw {
        let stored = serde_json::from_str(&raw)?;
        value["plan"] = cortex_core::lifecycle::plan::steerable_plan(&stored)?;
        value["plan_digest"] = json!(crate::native_project::digest(raw.as_bytes()));
        value["locked_nodes"] = json!(cortex_core::lifecycle::plan::locked_execution_nodes(
            db, task, revision
        )?);
    }
    Ok(value)
}

/// This channel's own recovery capsule. `at_revision` bounds the captured
/// `sources` section; every other section is current durable state.
pub(super) fn capsule(
    store: &Store,
    credential: &Credential,
    i: &Identity,
    args: &Value,
    batched: bool,
) -> CoreResult<Value> {
    if i.role == "worker" && i.assignment.is_none() {
        return Err(CoreError::Refused("capsule_unavailable"));
    }
    let (mut value, review) =
        store.read(
            |db| match recovery_context::reviewer_snapshot(db, i, true)? {
                Some(review) => Ok((review, true)),
                None => Ok((
                    recovery_context::snapshot_for(db, &i.task, i.assignment.as_deref())?,
                    false,
                )),
            },
        )?;
    if i.role == "worker" && i.stage.as_deref() == Some("execution") {
        let reports = store.read(|db| {
            crate::native_results::required_report_preflight(store, db, &credential.channel_id, i)
        })?;
        value["result_preflight"] = json!({"required_reports":reports});
        // Which tests the changes so far touch, as the graph sees them: a suggestion for
        // targeted runs while working. The accepted plan controls final verification.
        if let Some(hint) = crate::native_code_intel::hint(&credential.channel_id) {
            value["test_impact_hint"] = hint;
        }
    }
    if let Some(index) = code_index(store, &credential.channel_id, &i.task)? {
        value["code_index"] = index;
    }
    if let Some(bound) = args["at_revision"].as_i64() {
        let current: i64 = store.read(|db| {
            Ok(db.query_row(
                "SELECT coalesce(max(revision),0) FROM source_revisions WHERE task_id=?",
                [&i.task],
                |r| r.get(0),
            )?)
        })?;
        if bound > current {
            return Err(CoreError::Refused("at_revision_out_of_range"));
        }
        if let Some(sources) = value["sources"].as_array_mut() {
            sources.retain(|s| s["revision"].as_i64().is_some_and(|r| r <= bound));
        }
        value["at_revision"] = json!({"revision":bound,"bounds":["sources"]});
    }
    value["recipient"] = json!({"role":i.role,"profile":i.profile,"stage":i.stage,
        "assignment":i.assignment,"attempt":i.attempt});
    value["role_and_tool_access"] = json!({"tools":served_tools(i)});
    if batched {
        Ok(value)
    } else if review {
        crate::native_commands::defer_json(store, i, value)
    } else {
        defer_keeping_outcomes(store, i, value)
    }
}

/// The runtime's code index of this channel's checkout, from its latest index record:
/// the CBM project name to query and whether the index still matches the checkout.
/// `stale` once the task's checkout changed after the index was taken. Nothing when the
/// session has no bundled code-memory server.
pub(crate) fn code_index(store: &Store, channel: &str, task: &str) -> CoreResult<Option<Value>> {
    let raw: Option<String> = store.read(|db| {
        Ok(db
            .query_row(
                "SELECT payload_json FROM runtime_events WHERE task_id=? AND type='NATIVE_CODE_INDEX'
                 AND json_extract(payload_json,'$.channel_id')=? ORDER BY id DESC LIMIT 1",
                (task, channel),
                |r| r.get(0),
            )
            .optional()?)
    })?;
    let Some(mut index) = raw.and_then(|r| serde_json::from_str::<Value>(&r).ok()) else {
        return Ok(None);
    };
    if index["state"] == "fresh" {
        if let Some(root) = index["root"].as_str().map(std::path::Path::new) {
            let covered = crate::native_code_intel::index_coverage(task, channel, root);
            let changed =
                crate::native_early_checks::shared().changes_since_index(task, root, covered);
            if changed > 0 {
                index["state"] = json!("stale");
                index["files_changed_since_index"] = json!(changed);
            }
        }
    }
    if let Some(object) = index.as_object_mut() {
        object.remove("channel_id");
        object.remove("root");
    }
    Ok(Some(index))
}

pub(super) fn review_coverage(
    db: &rusqlite::Connection,
    i: &Identity,
    root: &std::path::Path,
    cursor: Option<&str>,
) -> CoreResult<Value> {
    if i.role != "worker" || i.stage.as_deref() != Some("review") {
        return Err(CoreError::Refused("tool_refused"));
    }
    let assignment = i
        .assignment
        .as_deref()
        .ok_or(CoreError::Refused("review_assignment_not_active"))?;
    if crate::native_project::identity_root(db, i)? != root {
        return Err(CoreError::Refused("worktree_binding_invalid"));
    }
    let allowed = |path: &str| {
        crate::native_project::safe(path).is_ok()
            && path != "."
            && !crate::native_engine_policy::project_private(std::path::Path::new(path))
            && !path
                .split('/')
                .any(crate::native_engine_policy::credential_file)
            && !crate::native_engine_policy::live_store_file(&root.join(path))
    };
    let mut budget = 32 * 1024 * 1024;
    cortex_core::lifecycle::completion::review_coverage_status_tx(
        db,
        &i.task,
        assignment,
        cursor,
        allowed,
        |path| crate::native_project::review_file_version(root, path, &mut budget),
    )
}

pub(super) fn review_report_preflight(
    store: &Store,
    credential: &Credential,
    identity: &Identity,
    value: &mut Value,
) -> CoreResult<()> {
    let (unread, unavailable) =
        crate::native_results::predecessor_reading(store, credential, identity, &Value::Null)?;
    // The coverage page is assembled outside the writer lane. Recheck the
    // recipient after the report probe before exposing its private references.
    let current = store.read(|db| {
        cortex_core::channels::authenticate(db, &credential.channel_id, credential.secret(), true)
    })?;
    if current != *identity {
        return Err(CoreError::Refused("channel_identity_changed"));
    }
    value["unread_predecessor_reports"] = json!(unread);
    value["unavailable_predecessor_reports"] = json!(unavailable);
    Ok(())
}

const PROGRAM_MISSING: &str = "The check program is unavailable in its execution environment. Install the required tool in an isolated project-private tools directory (for example .venv), without sudo or system changes, or choose another executable check. Probe again before depending on it. If neither is possible, ask the owner now through ask_question (workers) or user_question_request (coordinator); do not defer the decision until the result.";

/// Availability only, through the same probe that plan and verification
/// admission use. Never runs the check and never counts as test evidence.
pub(super) async fn preflight(
    root: std::path::PathBuf,
    logical: Option<std::path::PathBuf>,
    args: &Value,
) -> CoreResult<Value> {
    let argv = args["argv"].clone();
    let (available, reason, message) =
        match crate::native_effects::checkout_preflight(root, logical, &json!([argv])).await {
            Ok(()) => (true, Value::Null, "Check program available; the check has not run."),
            Err(CoreError::Refused("verification_executable_unavailable")) => {
                (false, json!("program_missing"), PROGRAM_MISSING)
            }
            Err(CoreError::Refused("native_verification_sandbox_unavailable")) => (
                false,
                json!("probe_unavailable"),
                "The verification environment could not complete the availability probe. Restore the verification sandbox and probe again; this does not establish a missing program.",
            ),
            Err(error) => return Err(error),
        };
    Ok(json!({"available":available,"reason":reason,"message":message,"evidence":false}))
}

pub(super) fn peer_read_action(args: &Value) -> bool {
    matches!(
        args["action"].as_str(),
        Some("discover" | "context" | "inbox")
    )
}

pub(super) fn read_peer_coordination(
    db: &rusqlite::Connection,
    identity: &Identity,
    args: &Value,
) -> CoreResult<Value> {
    crate::native_documents::validate(identity, "peer_coordination", args)?;
    cortex_core::scheduler::policy::read_peer_coordination(db, identity, args)
}

pub(super) fn peer_coordination(
    store: &Store,
    credential: &cortex_core::channels::Credential,
    expected: &Identity,
    args: &Value,
) -> CoreResult<Value> {
    crate::native_documents::validate(expected, "peer_coordination", args)?;
    let value = store.write(|db| {
        let identity = cortex_core::channels::authenticate(
            db,
            &credential.channel_id,
            credential.secret(),
            true,
        )?;
        if &identity != expected {
            return Err(CoreError::Refused("channel_identity_changed"));
        }
        cortex_core::scheduler::policy::peer_coordination(
            db,
            &identity,
            &credential.channel_id,
            args,
        )
    })?;
    crate::native_commands::defer_json(store, expected, value)
}

/// A sibling's published evidence is readable only under the calling coordinator's
/// live Workspace membership. Ordinary document tools keep their original scope.
pub(super) fn sprint_read(
    store: &Store,
    credential: &cortex_core::channels::Credential,
    identity: &Identity,
    state: Option<&std::path::Path>,
    recipient: &std::path::Path,
    name: &str,
    args: &Value,
) -> CoreResult<Value> {
    use crate::machine::{sprint_graph::Scope, sprint_result};
    if identity.role != "coordinator" {
        return Err(CoreError::Refused("tool_refused"));
    }
    crate::native_documents::validate(identity, name, args)?;
    let state = state.ok_or(CoreError::Refused("sprint_membership_required"))?;
    if name == "sprint_graph" && args["include"] == "pending_descriptions" {
        let value = crate::machine::sprint_revision::pending_descriptions(
            store,
            state,
            &identity.task,
            args,
        )?;
        crate::native_documents::authenticate(store, credential, identity)?;
        return crate::native_commands::defer_json(store, identity, value);
    }
    let root = store.key().checkout_root();
    let scope = store
        .read(|db| Scope::load(db, state, root, &identity.task))?
        .ok_or(CoreError::Refused("sprint_membership_required"))?;
    let value = match name {
        "sprint_graph" => scope.graph(args)?,
        "sprint_task_result" => match (
            args["deliverable_name"].as_str(),
            args["deliverable_version"].as_str(),
        ) {
            (None, None) => sprint_result::read(store, &scope, args, recipient)?,
            (Some(name), Some(version))
                if args["report_id"].is_null() && args["cursor"].is_null() =>
            {
                let producer = args["member_id"]
                    .as_str()
                    .ok_or(CoreError::Refused("invalid_arguments"))?;
                scope.member(producer)?;
                crate::machine::sprint_deliverables::read(
                    store,
                    state,
                    &identity.task,
                    producer,
                    name,
                    version,
                )?
            }
            _ => return Err(CoreError::Refused("invalid_arguments")),
        },
        _ => return Err(CoreError::Refused("tool_refused")),
    };
    let current = store.read(|db| Scope::load(db, state, root, &identity.task))?;
    if !current
        .as_ref()
        .is_some_and(|current| scope.same_members(current))
    {
        return Err(CoreError::Refused("sprint_membership_changed"));
    }
    crate::native_documents::authenticate(store, credential, identity)?;
    if name == "sprint_task_result" && value["binding_status"] == "prospective_replan" {
        let token = value["binding_token"]
            .as_str()
            .ok_or(CoreError::Refused("deliverable_binding_missing"))?;
        store.write(|db| {
            let auth = cortex_core::channels::authenticate(
                db,
                &credential.channel_id,
                credential.secret(),
                true,
            )?;
            if &auth != identity || auth.stage.is_some() {
                return Err(CoreError::Refused("channel_identity_changed"));
            }
            let current = cortex_core::deliverables::read_for_consumer(
                store,
                db,
                &identity.task,
                args["member_id"].as_str().unwrap(),
                args["deliverable_name"].as_str().unwrap(),
                args["deliverable_version"].as_str().unwrap(),
            )?;
            if current["binding_token"] != token
                || current["binding_status"] != "prospective_replan"
            {
                return Err(CoreError::Refused("deliverable_binding_changed"));
            }
            cortex_core::lifecycle::event_tx(
                db,
                &identity.task,
                "SPRINT_INPUT_PROSPECTIVE_READ",
                json!({"binding_token":token,"channel_id":credential.channel_id}),
            )?;
            Ok(())
        })?;
    }
    crate::native_commands::defer_json(store, identity, value)
}

/// The small dedicated form of what a coordinator must carry into a revision: the
/// state, the revision and the goal outcomes of the plan in force verbatim. It stays
/// inline beside a deferred (large) context or capsule reply, so a reply that does
/// not fit a batch item or the inline budget never hides the outcomes.
pub(super) fn plan_outcomes(value: &Value) -> Value {
    let mut compact = json!({"state":value["state"],"revision":value["revision"]});
    if let Some(advice) = value.get("previous_consultation") {
        compact["previous_consultation"] = advice.clone();
    }
    if !value["plan_summary"]["outcomes"].is_null() {
        compact["plan_outcomes"] = value["plan_summary"]["outcomes"].clone();
        compact["plan_outcomes_note"] = value["plan_summary"]["outcomes_note"].clone();
    }
    if !value["plan_summary"]["required_verification"].is_null() {
        compact["required_verification"] = value["plan_summary"]["required_verification"].clone();
        compact["required_verification_note"] =
            value["plan_summary"]["required_verification_note"].clone();
    }
    compact
}
/// Keep small actionable projections inline when the capsule is deferred.
fn defer_keeping_outcomes(store: &Store, i: &Identity, value: Value) -> CoreResult<Value> {
    let mut compact = plan_outcomes(&value);
    if let Some(preflight) = value.get("result_preflight") {
        compact["result_preflight"] = preflight.clone();
    }
    if i.role == "coordinator" {
        if let Some(progress) = recovery_context::plan_progress(&value) {
            compact["plan_progress"] = progress;
        }
    }
    let mut reply = crate::native_commands::defer_json(store, i, value)?;
    if reply["deferred"] == true {
        merge(&mut reply, compact);
    }
    Ok(reply)
}
/// Copy every field of `compact` into `reply`.
pub(super) fn merge(reply: &mut Value, compact: Value) {
    if let (Some(reply), Value::Object(compact)) = (reply.as_object_mut(), compact) {
        reply.extend(compact);
    }
}

#[cfg(test)]
mod checkout_yield_gateway_tests {
    use super::*;
    use cortex_core::{
        channels::{self, Principal},
        lifecycle::{event_tx, TaskMachine},
        OpenMode, ProjectKey, StoreChannel,
    };
    use std::{os::unix::fs::DirBuilderExt, path::PathBuf};

    struct Project(PathBuf);

    #[test]
    fn current_plan_has_exact_objectives_and_locks_claimed_retries() {
        let db = rusqlite::Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE runtime_tasks(task_id,state,revision,plan_json);
             CREATE TABLE runtime_events(task_id,type,payload_json);
             CREATE TABLE runtime_nodes(task_id,revision,node_id,stage,status,assignment_ref,result_json);
             INSERT INTO runtime_tasks VALUES('t','PLANNING',1,NULL);
             INSERT INTO runtime_nodes VALUES('t',1,'retry','execution','pending',NULL,NULL),
                                             ('t',1,'later','execution','pending',NULL,NULL);
             INSERT INTO runtime_events VALUES('t','ASSIGNMENT_CREATED','{\"node\":\"retry\",\"revision\":1}');",
        ).unwrap();
        assert!(current_plan(&db, "t").unwrap()["plan"].is_null());
        let plan = json!({"tasks":[
            {"id":"retry","objective":"x".repeat(8000),"dependencies":[]},
            {"id":"later","dependencies":["retry"]}],"verification":[]});
        db.execute("UPDATE runtime_tasks SET plan_json=?", [plan.to_string()])
            .unwrap();
        let view = current_plan(&db, "t").unwrap();
        assert_eq!(view["locked_nodes"], json!(["retry"]));
        assert_eq!(view["plan"], plan);
        assert_eq!(
            view["plan_digest"],
            crate::native_project::digest(plan.to_string().as_bytes())
        );
    }

    impl Drop for Project {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn the_capsule_names_the_checkout_index_project_and_marks_it_stale_after_writes() {
        let project = Project(
            std::env::temp_dir().join(format!("capsule-index-{}", crate::identity().unwrap())),
        );
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&project.0)
            .unwrap();
        let store = Store::open(
            ProjectKey::new(&project.0, StoreChannel::Dev).unwrap(),
            OpenMode::Initialize,
        )
        .unwrap();
        TaskMachine::new(&store)
            .create("indexed", "working", "owner")
            .unwrap();
        assert!(code_index(&store, "chan", "indexed").unwrap().is_none());
        store
            .write(|db| {
                event_tx(
                    db,
                    "indexed",
                    "NATIVE_CODE_INDEX",
                    json!({"channel_id":"other",
                    "state":"unavailable","reason":"code_index_timeout","root":"/x"}),
                )?;
                event_tx(
                    db,
                    "indexed",
                    "NATIVE_CODE_INDEX",
                    json!({"channel_id":"chan",
                    "state":"fresh","project":"wt-a","root":project.0}),
                )?;
                Ok(())
            })
            .unwrap();
        let index = code_index(&store, "chan", "indexed").unwrap().unwrap();
        assert_eq!(index, json!({"state":"fresh","project":"wt-a"}));
        let target = crate::native_early_checks::Target {
            root: project.0.clone(),
            logical: None,
        };
        let early = crate::native_early_checks::shared();
        early.register("indexed", target.clone(), vec![], None);
        assert_eq!(
            code_index(&store, "chan", "indexed").unwrap().unwrap()["state"],
            "fresh"
        );
        early.note_change("indexed", ["lib.rs".to_owned()]);
        early.register("indexed", target, vec![], None);
        let index = code_index(&store, "chan", "indexed").unwrap().unwrap();
        assert_eq!(index["state"], "stale");
        assert_eq!(index["files_changed_since_index"], 1);
    }

    #[test]
    fn checkout_yield_routes_authenticate_both_coordinators_and_deliver_runtime_facts() {
        let project = Project(
            std::env::temp_dir().join(format!("peer-yield-gateway-{}", crate::identity().unwrap())),
        );
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&project.0)
            .unwrap();
        let store = Store::open(
            ProjectKey::new(&project.0, StoreChannel::Dev).unwrap(),
            OpenMode::Initialize,
        )
        .unwrap();
        let holder = TaskMachine::new(&store)
            .create("holder", "working", "owner")
            .unwrap();
        let waiter = TaskMachine::new(&store)
            .create("waiter", "blocked", "owner")
            .unwrap();
        let (waiter_channel, waiter_identity) = store.write(|db| {
            db.execute("INSERT INTO workspace_projects VALUES ('project',?,'owner','now',1)", [project.0.to_str()])?;
            db.execute("UPDATE runtime_tasks SET state='EXECUTING',revision=1", [])?;
            let bind = |task: &str| -> CoreResult<()> {
                let workspace_task = format!("workspace-{task}");
                let execution = format!("execution-{task}");
                db.execute("INSERT INTO workspace_tasks(task_id,project_id,description,execution_id,created_at)
                    VALUES (?,'project',?,?,'now')", (&workspace_task,task,&execution))?;
                db.execute("INSERT INTO workspace_executions VALUES (?,?,?,?,1,1,'now')",
                    (&execution,&workspace_task,task,format!("acp-{task}")))?;
                Ok(())
            };
            bind("holder")?;
            bind("waiter")?;
            event_tx(db,"waiter","USER_STEERING",json!({"request":"fixture-steering","delivery":"boundary","text":"Coordinate work."}))?;
            let waiter_channel = channels::issue_tx(db, "waiter", &waiter, Principal::ActiveSteering)?;
            channels::bind_session_tx(db,&waiter_channel,"waiting-coordinator")?;
            let wi = channels::authenticate(db,&waiter_channel.channel_id,waiter_channel.secret(),true)?;
            db.execute("INSERT INTO runtime_nodes VALUES
                ('holder',1,'write','worker-backend-dev','safe edit','[]','[\"src/shared.rs\"]','execution','running','worker-holding',NULL),
                ('waiter',1,'write','worker-backend-dev','safe edit','[]','[\"src/shared.rs\"]','execution','pending',NULL,NULL)", [])?;
            let worker = channels::issue_tx(db,"holder",&holder,Principal::Worker { assignment:"worker-holding" })?;
            channels::bind_session_tx(db,&worker,"worker-session")?;
            Ok((waiter_channel,wi))
        }).unwrap();
        let invalid = json!({"action":"yield_offer","target_task_id":"workspace-holder"});
        assert!(peer_coordination(&store, &waiter_channel, &waiter_identity, &invalid).is_err());
        let offer_args = json!({"action":"yield_offer","request_key":"offer","target_task_id":"workspace-holder"});
        let offer =
            peer_coordination(&store, &waiter_channel, &waiter_identity, &offer_args).unwrap();
        assert_eq!(offer["status"], "offered");
        assert_eq!(offer["paths"], json!(["src/shared.rs"]));
        assert_eq!(
            peer_coordination(&store, &waiter_channel, &waiter_identity, &offer_args).unwrap(),
            offer
        );
        let (holder_channel, holder_identity) = store
            .write(|db| {
                let through =
                    cortex_core::scheduler::policy::peer_pending_turn(db, "holder")?.unwrap();
                let channel = channels::issue_tx(
                    db,
                    "holder",
                    &holder,
                    Principal::PeerCoordination { through },
                )?;
                channels::bind_session_tx(db, &channel, "holding-peer")?;
                let identity =
                    channels::authenticate(db, &channel.channel_id, channel.secret(), true)?;
                assert_eq!(identity.stage.as_deref(), Some("peer_coordination"));
                assert!(
                    crate::native_documents::validate(&identity, "plan_submit", &json!({}))
                        .is_err()
                );
                Ok((channel, identity))
            })
            .unwrap();
        let inbox = peer_coordination(
            &store,
            &holder_channel,
            &holder_identity,
            &json!({"action":"inbox"}),
        )
        .unwrap();
        let message = &inbox["messages"][0];
        assert_eq!(message["message_id"], offer["message_id"]);
        assert_eq!(message["source_task_id"], "waiter");
        assert_eq!(message["kind"], "yield_offer");
        assert!(message["body"]
            .as_str()
            .unwrap()
            .contains("Cortex checkout-yield fact."));
        let accept =
            json!({"action":"yield_accept","request_key":"decision","offer_id":offer["offer_id"]});
        assert!(peer_coordination(&store, &waiter_channel, &waiter_identity, &accept).is_err());
        let decision =
            peer_coordination(&store, &holder_channel, &holder_identity, &accept).unwrap();
        assert_eq!(decision["status"], "accepted");
        let inbox = peer_coordination(
            &store,
            &waiter_channel,
            &waiter_identity,
            &json!({"action":"inbox"}),
        )
        .unwrap();
        assert_eq!(inbox["messages"][0]["message_id"], decision["message_id"]);
        assert_eq!(inbox["messages"][0]["source_task_id"], "holder");
        assert_eq!(inbox["messages"][0]["kind"], "yield_update");
        store
            .read(|db| {
                assert_eq!(
                    db.query_row("SELECT count(*) FROM peer_messages", [], |row| row
                        .get::<_, u32>(0))?,
                    2
                );
                assert_eq!(
                    db.query_row(
                        "SELECT count(*) FROM runtime_events WHERE type='OWNER_TASK_PAUSED'",
                        [],
                        |row| row.get::<_, u32>(0)
                    )?,
                    0
                );
                Ok(())
            })
            .unwrap();
    }
}

#[cfg(test)]
mod owner_peer_wait_tests {
    use super::*;
    use cortex_core::{
        channels::{self, Principal},
        lifecycle::{event_tx, steering, TaskMachine},
        scheduler::policy::{peer_task_wait, NativePolicy},
        OpenMode, ProjectKey, StoreChannel,
    };
    use std::os::unix::fs::DirBuilderExt;

    #[test]
    fn owner_peer_wait_is_source_bound_cycle_safe_and_restarts_without_replay() {
        for owner_paused in [false, true] {
            verify_owner_peer_wait(owner_paused);
        }
    }

    fn verify_owner_peer_wait(owner_paused: bool) {
        struct Scratch(std::path::PathBuf);
        impl Drop for Scratch {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let dir = Scratch(
            std::env::temp_dir().join(format!("owner-peer-wait-{}", crate::identity().unwrap())),
        );
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&dir.0)
            .unwrap();
        let key = ProjectKey::new(&dir.0, StoreChannel::Dev).unwrap();
        let store = Store::open(key.clone(), OpenMode::Initialize).unwrap();
        let a = TaskMachine::new(&store)
            .create("a", "waiter", "owner")
            .unwrap();
        let b = TaskMachine::new(&store)
            .create("b", "target", "owner")
            .unwrap();
        let (ca,ia,cb,ib)=store.write(|db| {
            db.execute("INSERT INTO workspace_projects VALUES ('project',?,'owner','now',1)",[dir.0.to_str()])?;
            db.execute("UPDATE runtime_tasks SET state='EXECUTING',revision=1",[])?;
            let bind=|task:&str,owner:&cortex_core::ownership::OwnerEpoch| -> CoreResult<_> {
                let draft=format!("wt-{task}"); let execution=format!("ex-{task}");
                db.execute("INSERT INTO workspace_tasks(task_id,project_id,description,execution_id,created_at)
                  VALUES (?,'project',?,?,'now')",(&draft,task,&execution))?;
                db.execute("INSERT INTO workspace_executions VALUES (?,?,?,?,1,1,'now')",
                  (&execution,&draft,task,format!("acp-{task}")))?;
                let through=event_tx(db,task,"USER_STEERING",json!({"request":"fixture-wait","delivery":"boundary","text":"Follow the owner's wait request."}))?;
                let channel=channels::issue_tx(db,task,owner,Principal::ActiveSteering)?;
                channels::bind_session_tx(db,&channel,&format!("coord-{task}"))?;
                steering::hand_active_tx(db,task,&channel.channel_id,0,through)?;
                let identity=channels::authenticate(db,&channel.channel_id,channel.secret(),true)?;
                Ok((channel,identity))
            };
            let (ca,ia)=bind("a",&a)?; let (cb,ib)=bind("b",&b)?;
            db.execute("INSERT INTO runtime_nodes VALUES ('a',1,'next','worker-backend-dev','Resume work','[]','[\"next.txt\"]','execution','pending',NULL,NULL)",[])?;
            Ok((ca,ia,cb,ib))
        }).unwrap();
        let request = json!({"action":"wait_for_task","request_key":"wait","source_request":"fixture-wait","target_task_id":"wt-b","until":"completed"});
        let mut wrong = request.clone();
        wrong["source_request"] = json!("foreign");
        assert_eq!(
            peer_coordination(&store, &ca, &ia, &wrong)
                .unwrap_err()
                .code(),
            "active_steering_source_not_handed"
        );
        let receipt = peer_coordination(&store, &ca, &ia, &request).unwrap();
        assert_eq!(receipt["status"], "waiting");
        assert_eq!(
            peer_coordination(&store, &ca, &ia, &request).unwrap(),
            receipt
        );
        let mut reciprocal = request.clone();
        reciprocal["target_task_id"] = json!("wt-a");
        assert_eq!(
            peer_coordination(&store, &cb, &ib, &reciprocal)
                .unwrap_err()
                .code(),
            "peer_task_wait_cycle"
        );
        let external = store
            .write(|db| {
                db.execute(
                    "INSERT INTO runtime_nodes VALUES ('a',1,'observation','worker-explorer',
                'Observe an unrelated operation','[]','[]','execution','running','observe',NULL)",
                    [],
                )?;
                let worker = channels::issue_tx(
                    db,
                    "a",
                    &a,
                    Principal::Worker {
                        assignment: "observe",
                    },
                )?;
                channels::bind_session_tx(db, &worker, "observe-session")?;
                let identity =
                    channels::authenticate(db, &worker.channel_id, worker.secret(), true)?;
                cortex_core::lifecycle::waits::request_external_job_tx(
                    db,
                    &identity,
                    &worker.channel_id,
                    "observe-session",
                    "status.json",
                    "external-run",
                    "observe",
                    120,
                )
            })
            .unwrap();
        let context = peer_coordination(
            &store,
            &cb,
            &ib,
            &json!({"action":"context","target_task_id":"wt-a"}),
        )
        .unwrap();
        assert_eq!(context["task_wait"]["wait_id"], receipt["wait_id"]);
        assert_eq!(
            context["external_operation_waits"],
            json!([{"wait_id":external["wait_id"],"status":"open"}])
        );
        assert!(cortex_core::scheduler::claim_ready(
            &store,
            "a",
            &a,
            "next",
            &NativePolicy::default()
        )
        .unwrap()
        .is_empty());
        drop(store);
        let store = Store::open(key, OpenMode::Initialize).unwrap();
        store.write(|db| {
            assert!(peer_task_wait::held(db,"a")?);
            db.execute("UPDATE runtime_tasks SET state='FAILED' WHERE task_id='b'",[])?;
            event_tx(db,"b","TASK_STATE_CHANGED",json!({"state":"FAILED"}))?;
            peer_task_wait::reconcile_tx(db,"a")?;
            assert!(peer_task_wait::held(db,"a")?);
            if owner_paused {
                cortex_core::lifecycle::domain::owner_pause_tx(db,"a",&a,"fixture-pause",false,0)?;
            }
            event_tx(db,"b","TASK_STATE_CHANGED",json!({"state":"COMPLETED"}))?;
            db.execute("UPDATE runtime_tasks SET state='EXECUTING' WHERE task_id='b'",[])?;
            peer_task_wait::reconcile_tx(db,"a")?;
            peer_task_wait::reconcile_tx(db,"a")?;
            assert!(!peer_task_wait::held(db,"a")?);
            let external_waits = cortex_core::lifecycle::waits::projection_tx(db,"a")?;
            assert!(external_waits.iter().any(|wait| wait["wait_id"] == external["wait_id"]
                && wait["status"] == "open" && wait["external_job_outcome"].is_null()));
            assert_eq!(db.query_row("SELECT state FROM runtime_tasks WHERE task_id='a'",[],|row| row.get::<_,String>(0))?,if owner_paused {"PAUSED"} else {"EXECUTING"});
            assert_eq!(db.query_row("SELECT count(*) FROM runtime_events WHERE task_id='a' AND type='PEER_TASK_WAIT_SATISFIED'",[],|row| row.get::<_,u32>(0))?,1);
            Ok(())
        }).unwrap();
        let claims =
            cortex_core::scheduler::claim_ready(&store, "a", &a, "next", &NativePolicy::default())
                .unwrap();
        assert_eq!(claims.len(), if owner_paused { 0 } else { 1 });
    }
}

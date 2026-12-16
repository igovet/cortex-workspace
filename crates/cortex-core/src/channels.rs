//! Native channel authority. Only the runtime issues roles, attempts and secrets.
use crate::{
    error::refuse,
    lifecycle::domain,
    ownership::{self, OwnerEpoch},
    CoreError, CoreResult, TaskState,
};
use rusqlite::{Connection, OptionalExtension, Transaction};

#[derive(Clone)]
pub struct Credential {
    pub channel_id: String,
    // Used only to group display fragments. The writer still checks the live binding.
    display_task: String,
    secret: String,
}
impl Credential {
    pub fn display_task(&self) -> &str {
        &self.display_task
    }
    pub fn secret(&self) -> &str {
        &self.secret
    }
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Identity {
    pub task: String,
    pub attempt: String,
    pub principal: String,
    pub epoch: i64,
    pub role: String,
    pub profile: Option<String>,
    pub stage: Option<String>,
    pub read_only: bool,
    pub assignment: Option<String>,
    pub session: Option<String>,
}
pub enum Principal<'a> {
    Coordinator,
    ActiveSteering,
    WorkerResults {
        revision: i64,
        after: i64,
        through: i64,
    },
    PeerCoordination {
        through: i64,
    },
    OwnerDecision {
        obstacle: &'a str,
    },
    Handoff {
        node: &'a str,
    },
    DependencyHandoff {
        wait: &'a str,
        snapshot: &'a str,
        repair: bool,
    },
    SharedConflict {
        conflict: &'a str,
    },
    TechnicalRecovery {
        request: &'a str,
        action: &'a str,
    },
    Worker {
        assignment: &'a str,
    },
}

const RECOVERY_DECISION: &str = "TECHNICAL_RECOVERY_DECISION";
pub const TECHNICAL_RECOVERY_TOOL: &str = "runtime_recovery_decide";

#[derive(Debug, serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub struct TechnicalRecoveryQuestion {
    pub text: String,
    pub description: Option<String>,
    options: Vec<TechnicalRecoveryOption>,
    recommended: Option<String>,
}

#[derive(Debug, serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
struct TechnicalRecoveryOption {
    action: String,
    label: String,
    detail: Option<String>,
}

impl TechnicalRecoveryQuestion {
    pub fn action_ids(&self) -> Vec<&str> {
        self.options
            .iter()
            .map(|option| option.action.as_str())
            .collect()
    }

    /// The action marked recommended: the author's, else a deterministic
    /// conservative one (the first of the safest known actions, which keep
    /// everything or only retry; otherwise the first option), so a question the
    /// runtime shows always carries a recommendation.
    pub fn recommended_action(&self) -> Option<&str> {
        if let Some(action) = self.recommended.as_deref() {
            return Some(action);
        }
        ["preserve_separate", "keep_both", "retry"]
            .into_iter()
            .find(|safe| self.options.iter().any(|o| o.action == *safe))
            .or_else(|| self.options.first().map(|o| o.action.as_str()))
    }

    pub fn stored_options(&self) -> Vec<serde_json::Value> {
        let recommended = self.recommended_action();
        self.options
            .iter()
            .map(|option| {
                let mut selected = serde_json::json!({"label":option.label});
                if let Some(detail) = &option.detail {
                    selected["detail"] = serde_json::json!(detail);
                }
                if recommended == Some(option.action.as_str()) {
                    selected["recommended"] = serde_json::json!(true);
                }
                selected
            })
            .collect()
    }

    /// Checks the question against the actions the active recovery request
    /// admits. The action set must match exactly; only a different order is
    /// repaired (stable, each option keeps its own label and detail, and the
    /// recommendation names an action, not a position). Every other problem
    /// has its own diagnostic naming the field.
    fn validate(&mut self, allowed: &[String]) -> CoreResult<()> {
        let blank = |text: &str| text.trim().is_empty();
        if allowed.is_empty() {
            return refuse("technical_recovery_invalid_question");
        }
        let received: Vec<String> = self.options.iter().map(|o| o.action.clone()).collect();
        if received != allowed {
            let mut seen = std::collections::BTreeSet::new();
            let problem = if !received.iter().all(|a| seen.insert(a)) {
                Some("duplicate_action")
            } else if received.iter().any(|a| !allowed.contains(a)) {
                Some("unsupported_action")
            } else if allowed.iter().any(|a| !received.contains(a)) {
                Some("missing_action")
            } else {
                None
            };
            if let Some(problem) = problem {
                return Err(CoreError::RecoveryQuestionActions {
                    problem,
                    expected: allowed.to_vec(),
                    received,
                });
            }
            self.options.sort_by_key(|option| {
                allowed
                    .iter()
                    .position(|a| *a == option.action)
                    .unwrap_or(usize::MAX)
            });
        }
        if self
            .recommended
            .as_ref()
            .is_some_and(|action| !allowed.contains(action))
        {
            return refuse("technical_recovery_question_recommended");
        }
        if blank(&self.text) || self.text.contains(['\n', '\r']) {
            return refuse("technical_recovery_question_text");
        }
        if self.options.iter().any(|option| {
            blank(&option.label) || option.detail.as_deref().is_some_and(blank)
        }) {
            return refuse("technical_recovery_question_option_text");
        }
        let mut labels = std::collections::BTreeSet::new();
        if self
            .options
            .iter()
            .any(|option| !labels.insert(option.label.trim()))
        {
            return refuse("technical_recovery_question_duplicate_labels");
        }
        if let Some(description) = &self.description {
            crate::lifecycle::waits::question_description(
                &serde_json::json!({"description":description}),
                &self.text,
            )?;
        }
        Ok(())
    }

    fn contains_literal(&self, literal: &str) -> bool {
        self.text.contains(literal)
            || self
                .description
                .as_ref()
                .is_some_and(|text| text.contains(literal))
            || self.options.iter().any(|option| {
                option.label.contains(literal)
                    || option
                        .detail
                        .as_ref()
                        .is_some_and(|detail| detail.contains(literal))
            })
    }
}

pub fn technical_recovery_question(
    db: &Connection,
    task: &str,
    request: &str,
) -> CoreResult<Option<TechnicalRecoveryQuestion>> {
    let raw: Option<Option<String>> = db.query_row(
        "SELECT json_extract(payload_json,'$.question') FROM runtime_events
         WHERE task_id=?1 AND type=?2 AND actor='runtime'
          AND json_extract(payload_json,'$.request')=?3 AND json_extract(payload_json,'$.decision')='ask_owner'
         ORDER BY id DESC LIMIT 1",
        (task, RECOVERY_DECISION, request), |row| row.get(0),
    ).optional()?;
    Ok(raw
        .flatten()
        .map(|raw| serde_json::from_str(&raw))
        .transpose()?)
}

fn technical_question_actions(
    db: &Connection,
    task: &str,
    request: &str,
) -> CoreResult<Vec<String>> {
    let actions = if request.starts_with("stop:") {
        crate::lifecycle::automatic::consultation_question_actions(db, task, request)?
    } else if request.starts_with("owner-routing:") {
        return crate::lifecycle::question_routing::actions(db, task, request);
    } else {
        Vec::new()
    };
    Ok(actions.into_iter().map(str::to_owned).collect())
}

fn check_recovery_admission(
    db: &Connection,
    task: &str,
    request: &str,
    action: &str,
) -> CoreResult<bool> {
    if request.starts_with("owner-routing:") {
        return crate::lifecycle::question_routing::admitted(db, task, request, action);
    }
    match action {
        "retry" | "ask_owner" if request.starts_with("stop:") => {
            crate::lifecycle::automatic::consultation_admitted(db, task, request)
        }
        "keep_both" | "preserve_separate" | "ask_owner" if request.starts_with("checkout:") => {
            crate::workspace::worktrees::assignments::consultation::admitted(
                db, task, request, action,
            )
        }
        _ => Ok(false),
    }
}

pub fn technical_recovery_decision(
    db: &Connection,
    task: &str,
    request: &str,
) -> CoreResult<Option<String>> {
    Ok(technical_recovery_result(db, task, request)?.map(|(decision, _)| decision))
}

pub(crate) fn technical_recovery_result(
    db: &Connection,
    task: &str,
    request: &str,
) -> CoreResult<Option<(String, String)>> {
    Ok(db.query_row(
        "SELECT json_extract(payload_json,'$.decision'),json_extract(payload_json,'$.reason') FROM runtime_events
         WHERE task_id=?1 AND type=?2 AND json_extract(payload_json,'$.request')=?3 ORDER BY id DESC LIMIT 1",
        (task, RECOVERY_DECISION, request), |row| Ok((row.get(0)?, row.get(1)?)),
    ).optional()?)
}

pub(crate) fn technical_recovery_strategy(
    db: &Connection,
    task: &str,
    request: &str,
) -> CoreResult<Option<String>> {
    Ok(db
        .query_row(
            "SELECT json_extract(payload_json,'$.strategy') FROM runtime_events WHERE task_id=?1
         AND type=?2 AND json_extract(payload_json,'$.request')=?3 ORDER BY id DESC LIMIT 1",
            (task, RECOVERY_DECISION, request),
            |row| row.get(0),
        )
        .optional()?
        .flatten())
}

pub fn record_technical_recovery_tx(
    db: &Transaction<'_>,
    identity: &Identity,
    channel: &str,
    arguments: &serde_json::Value,
) -> CoreResult<serde_json::Value> {
    if identity.role != "coordinator" || identity.stage.as_deref() != Some("technical_recovery") {
        return refuse("technical_recovery_not_current");
    }
    let task = &identity.task;
    let (_, revision) = domain::task_tx(db, task)?;
    let (request, action): (String, String) = db.query_row(
        "SELECT json_extract(payload_json,'$.request'),json_extract(payload_json,'$.action') FROM runtime_events
         WHERE task_id=?1 AND type='TECHNICAL_RECOVERY_CHANNEL' AND json_extract(payload_json,'$.channel_id')=?2
           AND json_extract(payload_json,'$.revision')=?3",
        (task, channel, revision), |row| Ok((row.get(0)?, row.get(1)?)),
    ).optional()?.ok_or(CoreError::Refused("technical_recovery_not_current"))?;
    crate::lifecycle::request_tx(
        db,
        task,
        "technical-recovery",
        &request,
        TECHNICAL_RECOVERY_TOOL,
        arguments,
        || {
            if !check_recovery_admission(db, task, &request, &action)? {
                return refuse("technical_recovery_not_current");
            }
            let decision = arguments["decision"]
                .as_str()
                .ok_or(CoreError::Refused("technical_recovery_invalid_decision"))?;
            let reason = arguments["reason"]
                .as_str()
                .filter(|value| !value.trim().is_empty())
                .ok_or(CoreError::Refused("technical_recovery_invalid_decision"))?;
            if decision != "ask_owner" && decision != action {
                return refuse("technical_recovery_invalid_decision");
            }
            // What to do with a worktree, copy or transfer is the runtime's decision:
            // the coordinator never asks the owner about a checkout.
            if decision == "ask_owner" && request.starts_with("checkout:") {
                return refuse(crate::lifecycle::owner_gate::PROCESS_MATTER);
            }
            if decision == "ask_owner"
                && request.starts_with("stop:")
                && crate::lifecycle::automatic::owed(db, task)?.is_some_and(|o| {
                    crate::lifecycle::automatic::consultation_is_coordinator_recovery(&o.evidence)
                })
            {
                return refuse(crate::lifecycle::owner_gate::PROCESS_MATTER);
            }
            let recovery = if request.starts_with("stop:") {
                crate::lifecycle::automatic::owed(db, task)?
            } else {
                None
            };
            let choice = recovery
                .as_ref()
                .is_some_and(|o| o.evidence["strategy_owner"] == "coordinator");
            if choice && decision == "ask_owner" {
                return refuse(crate::lifecycle::owner_gate::PROCESS_MATTER);
            }
            let strategy = arguments["strategy"].as_str();
            if choice && decision == "retry" {
                let available = recovery
                    .as_ref()
                    .and_then(|o| o.evidence["available_recovery_strategies"].as_array())
                    .ok_or(CoreError::Refused("automatic_evidence_missing"))?;
                if !strategy.is_some_and(|strategy| available.iter().any(|value| value == strategy))
                {
                    return refuse("technical_recovery_strategy_not_offered");
                }
            } else if arguments.get("strategy").is_some() {
                return refuse("technical_recovery_strategy_not_offered");
            }
            let question_required = request.starts_with("stop:")
                && crate::lifecycle::automatic::owner_decision_required(db, task, &request)?;
            if decision == "retry" && question_required {
                return refuse("technical_recovery_owner_decision_required");
            }
            let question = if decision == "ask_owner" {
                let mut question: TechnicalRecoveryQuestion =
                    serde_json::from_value(arguments["question"].clone())
                        .map_err(|_| CoreError::Refused("technical_recovery_question_required"))?;
                question.validate(&technical_question_actions(db, task, &request)?)?;
                if question_required && question.recommended.is_none() {
                    return refuse("technical_recovery_question_recommended");
                }
                if request.starts_with("owner-routing:")
                    && crate::lifecycle::question_routing::required_literals(db, task, &request)?
                        .iter()
                        .any(|literal| !question.contains_literal(literal))
                {
                    return refuse("technical_recovery_question_facts_required");
                }
                Some(question)
            } else {
                if arguments.get("question").is_some() {
                    return refuse("technical_recovery_invalid_decision");
                }
                None
            };
            if request.starts_with("owner-routing:") {
                crate::lifecycle::question_routing::validate_delivery_decision(
                    db, task, &request, reason, question.as_ref(),
                )?;
            }
            crate::lifecycle::event_tx(
                db,
                task,
                RECOVERY_DECISION,
                serde_json::json!({"request":request,"decision":decision,"reason":reason,"channel_id":channel,"revision":revision,"question":question,"strategy":strategy}),
            )?;
            Ok(serde_json::json!({"decision":decision,"recorded":true}))
        },
    )
}
/// Worker assignments must already be claimed by the scheduler. Never replay a
/// launch with an existing provisioning intent, even if its process is unknown.
pub fn issue_tx(
    db: &Transaction<'_>,
    task: &str,
    owner: &OwnerEpoch,
    who: Principal<'_>,
) -> CoreResult<Credential> {
    ownership::check_tx(db, task, owner)?;
    let (state, revision) = domain::task_tx(db, task)?;
    let steering = matches!(who, Principal::ActiveSteering);
    let mut worker_results = None;
    let peer = match who {
        Principal::PeerCoordination { through } => Some(through),
        _ => None,
    };
    let decision = match who {
        Principal::OwnerDecision { obstacle } => Some(obstacle),
        _ => None,
    };
    let handoff = match who {
        Principal::Handoff { node } => Some(node),
        _ => None,
    };
    let dependency = match who {
        Principal::DependencyHandoff {
            wait,
            snapshot,
            repair,
        } => Some((wait, snapshot, repair)),
        _ => None,
    };
    let conflict = match who {
        Principal::SharedConflict { conflict } => Some(conflict),
        _ => None,
    };
    let (role, profile, assignment) = match who {
        Principal::Coordinator => {
            if !matches!(state, TaskState::Planning | TaskState::Reconciling) {
                return refuse("coordinator_not_expected");
            }
            ("coordinator", "orchestrator".to_owned(), None)
        }
        Principal::ActiveSteering => {
            if state != TaskState::Executing
                || crate::lifecycle::steering::pending(db, task)?.is_empty()
            {
                return refuse("coordinator_not_expected");
            }
            ("coordinator", "orchestrator".to_owned(), None)
        }
        Principal::WorkerResults { revision, after, through } => {
            let Some(events) = crate::lifecycle::worker_results::current_events(db, task, revision, after, through)? else {
                return refuse("worker_results_not_current");
            };
            worker_results = Some((revision, after, through, events));
            ("coordinator", "orchestrator".to_owned(), None)
        }
        Principal::PeerCoordination { through } => {
            if state != TaskState::Executing
                || crate::scheduler::policy::peer_pending_turn(db, task)? != Some(through)
                || !crate::lifecycle::steering::pending(db, task)?.is_empty()
            {
                return refuse("peer_coordination_not_current");
            }
            ("coordinator", "orchestrator".to_owned(), None)
        }
        Principal::OwnerDecision { obstacle } => {
            let trigger = crate::lifecycle::obstacles::decision_trigger(db, task, Some(obstacle))?;
            if trigger.is_none_or(|trigger| trigger.started) {
                return refuse("owner_decision_not_current");
            }
            ("coordinator", "orchestrator".to_owned(), None)
        }
        Principal::Handoff { node } => {
            let Some(trigger) = crate::lifecycle::obstacles::handoff_trigger(db, task)?
                .filter(|trigger| trigger.node == node)
            else {
                return refuse("handoff_not_current");
            };
            if !crate::lifecycle::obstacles::handoff_effects_settled(db, task, &trigger.assignment)?
            {
                return refuse("handoff_effect_unsettled");
            }
            ("coordinator", "orchestrator".to_owned(), None)
        }
        Principal::DependencyHandoff {
            wait,
            snapshot,
            repair,
        } => {
            if crate::lifecycle::waits::dependency::pending(db, task)?.is_none_or(|pending| {
                pending["wait_id"] != wait || (pending["repair"] == true) != repair
            }) || crate::lifecycle::waits::dependency::decision_snapshot(db, task, revision)?
                != snapshot
            {
                return refuse("dependency_handoff_not_expected");
            }
            ("coordinator", "orchestrator".to_owned(), None)
        }
        Principal::SharedConflict { conflict } => {
            if crate::lifecycle::shared_conflict::pending(db, task)?
                .is_none_or(|pending| pending["conflict_id"] != conflict)
            {
                return refuse("shared_conflict_not_current");
            }
            ("coordinator", "orchestrator".to_owned(), None)
        }
        Principal::TechnicalRecovery { request, action } => {
            let issued: bool = db.query_row(
                "SELECT EXISTS(SELECT 1 FROM runtime_events WHERE task_id=?1 AND type='TECHNICAL_RECOVERY_CHANNEL'
                 AND json_extract(payload_json,'$.request')=?2)", (task, request), |row| row.get(0))?;
            if issued || !check_recovery_admission(db, task, request, action)? {
                return refuse("technical_recovery_not_current");
            }
            ("coordinator", "orchestrator".to_owned(), None)
        }
        Principal::Worker { assignment } => {
            let row: Option<(String, String)> = db.query_row(
                "SELECT role,stage FROM runtime_nodes WHERE task_id=? AND revision=? AND assignment_ref=? AND status='running' AND result_json IS NULL",
                (task, revision, assignment), |r| Ok((r.get(0)?, r.get(1)?))).optional()?;
            let (profile, stage) = row.ok_or(CoreError::Refused("stale_assignment"))?;
            if !matches!(
                (state, stage.as_str()),
                (TaskState::Executing, "execution" | "outcome_review")
                    | (TaskState::Reviewing, "review")
            ) {
                return refuse("stale_assignment");
            }
            ("worker", profile, Some(assignment))
        }
    };
    let existing: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM delegation_provisioning WHERE task_id=? AND
        ((? IS NOT NULL AND idempotency_key=?) OR (?='coordinator' AND role_id='orchestrator'
        AND (EXISTS(SELECT 1 FROM capacity_reservations r WHERE r.attempt_id=delegation_provisioning.attempt_id AND r.state!='released')
        OR EXISTS(SELECT 1 FROM trusted_channels c WHERE c.channel_id=delegation_provisioning.channel_id AND c.revoked_at IS NULL)))))",
        (task, assignment, assignment, role), |r| r.get(0))?;
    if existing {
        return refuse("session_already_provisioned");
    }
    let channel_id = format!("ch_{}", &uuid::Uuid::new_v4().simple().to_string()[..12]);
    let secret = format!(
        "{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    );
    let attempt = format!("xa_{}", uuid::Uuid::new_v4().simple());
    let principal = format!("native_{}", uuid::Uuid::new_v4().simple());
    let provisioning = assignment
        .map(str::to_owned)
        .unwrap_or_else(|| format!("native:{channel_id}"));
    db.execute("INSERT INTO trusted_channels(channel_id,secret_hash,task_id,principal_thread_id,role,assignment_id,attempt_id,owner_epoch,issued_at)
        VALUES (?,?,?,?,?,?,?,?,?)",
        (&channel_id, crate::digest(secret.as_bytes()), task, &principal, role, assignment, &attempt, owner.epoch, crate::now()))?;
    db.execute("INSERT INTO delegation_provisioning(idempotency_key,task_id,attempt_id,role_id,step,status,channel_id,owner_epoch,created_at,updated_at)
        VALUES (?,?,?,?,'starting','starting',?,?,?,?)",
        (provisioning, task, attempt, profile, &channel_id, owner.epoch, crate::now(), crate::now()))?;
    if steering {
        crate::lifecycle::event_tx(
            db,
            task,
            "NATIVE_ACTIVE_STEER_CHANNEL",
            serde_json::json!({"channel_id":channel_id,"revision":revision}),
        )?;
    }
    if let Some((revision, after, through, events)) = worker_results {
        crate::lifecycle::event_tx(
            db, task, crate::lifecycle::worker_results::CHANNEL_EVENT,
            serde_json::json!({"channel_id":channel_id,"revision":revision,"after":after,"through":through,"events":events}),
        )?;
    }
    if let Some(through) = peer {
        crate::lifecycle::event_tx(
            db,
            task,
            "PEER_COORDINATOR_STARTED",
            serde_json::json!({"channel_id":channel_id,"revision":revision,"through":through}),
        )?;
    }
    if let Some(obstacle) = decision {
        crate::lifecycle::event_tx(
            db,
            task,
            "OWNER_DECISION_COORDINATOR_STARTED",
            serde_json::json!({"channel_id":channel_id,"obstacle":obstacle,"revision":revision}),
        )?;
    }
    if let Some(node) = handoff {
        let assignment: Option<String> = db.query_row(
            "SELECT assignment_ref FROM runtime_nodes WHERE task_id=? AND revision=? AND node_id=?",
            (task, revision, node), |r| r.get(0)).optional()?;
        crate::lifecycle::event_tx(
            db,
            task,
            "HANDOFF_COORDINATOR_STARTED",
            serde_json::json!({"channel_id":channel_id,"node":node,"assignment_ref":assignment,"revision":revision}),
        )?;
    }
    if let Some((wait, snapshot, repair)) = dependency {
        crate::lifecycle::event_tx(
            db,
            task,
            "DEPENDENCY_COORDINATOR_STARTED",
            serde_json::json!({"channel_id":channel_id,"wait_id":wait,"revision":revision,"decision_snapshot":snapshot,"repair":repair}),
        )?;
    }
    if let Some(conflict) = conflict {
        crate::lifecycle::event_tx(
            db,
            task,
            "SHARED_CONFLICT_COORDINATOR_STARTED",
            serde_json::json!({"channel_id":channel_id,"conflict_id":conflict,"revision":revision}),
        )?;
    }
    if let Principal::TechnicalRecovery { request, action } = who {
        crate::lifecycle::event_tx(
            db,
            task,
            "TECHNICAL_RECOVERY_CHANNEL",
            serde_json::json!({"channel_id":channel_id,"request":request,"action":action,"revision":revision}),
        )?;
    }
    Ok(Credential {
        channel_id,
        secret,
        display_task: task.to_owned(),
    })
}
fn equal(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0u8, |n, (a, b)| n | (a ^ b)) == 0
}
/// The non-ready check permits supervision during handshake, never MCP tools.
/// Internal runtime actor for the existing supervised host-command route.
/// Its credential is consumed by the service and never sent to an engine.
pub fn issue_outcome_provider_tx(
    db: &Transaction<'_>,
    task: &str,
    owner: &OwnerEpoch,
    outcome: &str,
) -> CoreResult<Credential> {
    ownership::check_tx(db, task, owner)?;
    if crate::lifecycle::outcome_readiness::provider_in_flight(db, task, Some(outcome))? {
        return refuse("outcome_action_in_flight");
    }
    if !matches!(
        domain::task_tx(db, task)?.0,
        TaskState::Executing | TaskState::Reconciling
    ) {
        return refuse("outcome_action_not_expected");
    }
    let channel_id = format!("ch_{}", uuid::Uuid::new_v4().simple());
    let secret = uuid::Uuid::new_v4().simple().to_string();
    let attempt = format!("provider_{}", uuid::Uuid::new_v4().simple());
    db.execute("INSERT INTO trusted_channels(channel_id,secret_hash,task_id,principal_thread_id,role,attempt_id,owner_epoch,issued_at)
        VALUES (?,?,?,?,'outcome-provider',?,?,?)",
        (&channel_id,crate::digest(secret.as_bytes()),task,&attempt,&attempt,owner.epoch,crate::now()))?;
    db.execute("INSERT INTO delegation_provisioning(idempotency_key,task_id,attempt_id,role_id,step,status,channel_id,owner_epoch,created_at,updated_at)
        VALUES (?,?,?,'outcome-provider','ready','ready',?,?,?,?)",
        (&attempt,task,&attempt,&channel_id,owner.epoch,crate::now(),crate::now()))?;
    crate::lifecycle::event_tx(
        db,
        task,
        "OUTCOME_PROVIDER_STARTED",
        serde_json::json!({
            "outcome":outcome,"channel_id":channel_id,
        }),
    )?;
    Ok(Credential {
        channel_id,
        secret,
        display_task: task.to_owned(),
    })
}

pub fn authenticate(
    db: &Connection,
    channel: &str,
    secret: &str,
    ready: bool,
) -> CoreResult<Identity> {
    let row: Option<(String, Identity, String, String, String)> = db.query_row(
        "SELECT c.secret_hash,c.task_id,c.attempt_id,c.principal_thread_id,c.owner_epoch,c.role,
        CASE WHEN c.role='worker' THEN p.role_id END,
        CASE WHEN c.role='coordinator' AND EXISTS(SELECT 1 FROM runtime_events e WHERE e.task_id=c.task_id
                 AND e.type IN ('NATIVE_ACTIVE_STEER_CHANNEL','WORKER_RESULTS_CHANNEL')
                 AND json_extract(e.payload_json,'$.channel_id')=c.channel_id
                 AND (e.type='NATIVE_ACTIVE_STEER_CHANNEL' OR json_extract(e.payload_json,'$.revision')=t.revision))
             THEN 'active_steering'
             WHEN c.role='coordinator' AND EXISTS(SELECT 1 FROM runtime_events e WHERE e.task_id=c.task_id
                 AND e.type='PEER_COORDINATOR_STARTED' AND json_extract(e.payload_json,'$.channel_id')=c.channel_id
                 AND json_extract(e.payload_json,'$.revision')=t.revision)
             THEN 'peer_coordination'
             WHEN c.role='coordinator' AND EXISTS(SELECT 1 FROM runtime_events e WHERE e.task_id=c.task_id
                 AND e.type='OWNER_DECISION_COORDINATOR_STARTED' AND json_extract(e.payload_json,'$.channel_id')=c.channel_id)
             THEN 'owner_decision'
             WHEN c.role='coordinator' AND EXISTS(SELECT 1 FROM runtime_events e WHERE e.task_id=c.task_id
                 AND e.type='HANDOFF_COORDINATOR_STARTED' AND json_extract(e.payload_json,'$.channel_id')=c.channel_id)
             THEN 'handoff'
             WHEN c.role='coordinator' AND EXISTS(SELECT 1 FROM runtime_events e WHERE e.task_id=c.task_id
                 AND e.type='DEPENDENCY_COORDINATOR_STARTED' AND json_extract(e.payload_json,'$.channel_id')=c.channel_id
                 AND json_extract(e.payload_json,'$.revision')=t.revision)
             THEN 'dependency_handoff'
             WHEN c.role='coordinator' AND EXISTS(SELECT 1 FROM runtime_events e WHERE e.task_id=c.task_id
                 AND e.type='SHARED_CONFLICT_COORDINATOR_STARTED' AND json_extract(e.payload_json,'$.channel_id')=c.channel_id
                 AND json_extract(e.payload_json,'$.revision')=t.revision)
             THEN 'shared_conflict'
             WHEN c.role='coordinator' AND EXISTS(SELECT 1 FROM runtime_events e WHERE e.task_id=c.task_id
                 AND e.type='TECHNICAL_RECOVERY_CHANNEL' AND json_extract(e.payload_json,'$.channel_id')=c.channel_id
                 AND json_extract(e.payload_json,'$.revision')=t.revision)
             THEN 'technical_recovery' WHEN n.stage='outcome_review' THEN 'review' ELSE n.stage END,
        CASE WHEN c.role='worker' THEN p.idempotency_key END,p.engine_session_ref,p.step,p.status,t.state,
        EXISTS(SELECT 1 FROM runtime_events e, json_each(e.payload_json,'$.plan.tasks') j
          WHERE e.id=(SELECT max(p.id) FROM runtime_events p WHERE p.task_id=n.task_id
            AND p.type IN ('PLAN_ACCEPTED','PLAN_AMENDED') AND json_extract(p.payload_json,'$.revision')=n.revision)
            AND json_extract(j.value,'$.id')=n.node_id AND json_extract(j.value,'$.read_only')=1)
        OR EXISTS(SELECT 1 FROM runtime_events e WHERE e.task_id=n.task_id AND e.type='SHARED_CONFLICT_ASSIGNED'
            AND json_extract(e.payload_json,'$.revision')=n.revision AND json_extract(e.payload_json,'$.node')=n.node_id)
        OR EXISTS(SELECT 1 FROM runtime_events e WHERE e.task_id=n.task_id AND e.type='REVIEW_EVIDENCE_RETURNED'
            AND e.actor='runtime' AND json_extract(e.payload_json,'$.revision')=n.revision
            AND json_extract(e.payload_json,'$.node')=n.node_id)
        FROM trusted_channels c JOIN task_owners o ON o.task_id=c.task_id AND o.epoch=c.owner_epoch
        JOIN runtime_tasks t ON t.task_id=c.task_id
        JOIN delegation_provisioning p ON p.task_id=c.task_id AND p.channel_id=c.channel_id
            AND p.attempt_id=c.attempt_id AND p.owner_epoch=c.owner_epoch
        LEFT JOIN runtime_nodes n ON n.task_id=c.task_id AND n.assignment_ref=p.idempotency_key
        WHERE c.channel_id=? AND c.revoked_at IS NULL AND (c.expires_at IS NULL OR c.expires_at>?)
        AND NOT EXISTS(SELECT 1 FROM task_stopped WHERE task_id=c.task_id)
        AND NOT EXISTS(SELECT 1 FROM runtime_events e WHERE e.task_id=c.task_id
            AND e.type='WORKER_RESULTS_CHANNEL' AND json_extract(e.payload_json,'$.channel_id')=c.channel_id
            AND (json_extract(e.payload_json,'$.revision') IS NOT t.revision OR t.state<>'EXECUTING'))
        AND (c.role='coordinator' AND p.role_id='orchestrator' OR
            c.role='outcome-provider' AND p.role_id='outcome-provider' OR
            c.role='worker' AND n.status='running' AND n.result_json IS NULL AND n.revision=t.revision
            AND c.assignment_id=n.assignment_ref AND p.role_id=n.role)",
        (channel, crate::now()), |r| Ok((r.get(0)?, Identity {
            task:r.get(1)?,attempt:r.get(2)?,principal:r.get(3)?,epoch:r.get(4)?,role:r.get(5)?,
            profile:r.get(6)?,stage:r.get(7)?,assignment:r.get(8)?,session:r.get(9)?, read_only:r.get(13)?,
        },r.get(10)?,r.get(11)?,r.get(12)?))).optional()?;
    let (hash, identity, step, status, state) =
        row.ok_or(CoreError::Refused("channel_authority_refused"))?;
    if !equal(&hash, &crate::digest(secret.as_bytes())) || hash.len() != 64 {
        return refuse("channel_authority_refused");
    }
    let state: TaskState = state.parse().map_err(CoreError::Refused)?;
    let permitted = if identity.stage.as_deref() == Some("technical_recovery") {
        if matches!(state, TaskState::Recovering | TaskState::Executing) {
            true
        } else if matches!(
            state,
            TaskState::Planning | TaskState::Reconciling | TaskState::WaitingUser
        ) {
            // These phases allow a scoped decision only while its exact request is live.
            let scope: Option<(String, String)> = db.query_row(
                "SELECT json_extract(payload_json,'$.request'),json_extract(payload_json,'$.action')
                 FROM runtime_events WHERE task_id=?1 AND actor='runtime' AND type='TECHNICAL_RECOVERY_CHANNEL'
                   AND json_extract(payload_json,'$.channel_id')=?2
                   AND (json_extract(payload_json,'$.request') LIKE 'checkout:%'
                        OR json_extract(payload_json,'$.request') LIKE 'owner-routing:%')",
                (&identity.task, channel), |row| Ok((row.get(0)?,row.get(1)?)),
            ).optional()?;
            match scope {
                Some((request, action)) => {
                    check_recovery_admission(db, &identity.task, &request, &action)?
                }
                None => false,
            }
        } else {
            false
        }
    } else if matches!(
        identity.stage.as_deref(),
        Some("handoff" | "peer_coordination" | "dependency_handoff" | "shared_conflict")
    ) {
        state == TaskState::Executing
    } else if identity.stage.as_deref() == Some(crate::lifecycle::obstacles::DECISION_STAGE) {
        matches!(state, TaskState::Executing | TaskState::Reviewing)
    } else if identity.stage.as_deref() == Some(crate::lifecycle::steering::ACTIVE_STAGE) {
        state == TaskState::Executing
    } else if identity.role == "outcome-provider" {
        matches!(
            state,
            TaskState::Executing
                | TaskState::Reviewing
                | TaskState::Verifying
                | TaskState::Reconciling
        )
    } else if identity.role == "coordinator" {
        matches!(
            state,
            TaskState::Planning
                | TaskState::Reconciling
                | TaskState::WaitingUser
                | TaskState::PlanReady
                | TaskState::AnswerReady
        )
    } else {
        matches!(
            (state, identity.stage.as_deref()),
            (TaskState::Executing, Some("execution")) | (TaskState::Reviewing, Some("review"))
        ) || state == TaskState::Executing
            && identity.stage.as_deref() == Some("review")
            && identity
                .assignment
                .as_deref()
                .map(|assignment| {
                    crate::lifecycle::outcome_review::scoped_assignment(
                        db,
                        &identity.task,
                        assignment,
                    )
                })
                .transpose()?
                .unwrap_or(false)
    };
    if !permitted
        || !matches!(
            (step.as_str(), status.as_str()),
            ("starting", "starting") | ("ready", "ready")
        )
        || ready
            && (step != "ready"
                || (identity.role != "outcome-provider"
                    && identity.session.as_deref().is_none_or(str::is_empty)))
    {
        return refuse("channel_authority_refused");
    }
    Ok(identity)
}
pub fn bind_session_tx(
    db: &Transaction<'_>,
    credential: &Credential,
    session: &str,
) -> CoreResult<()> {
    authenticate(db, &credential.channel_id, credential.secret(), false)?;
    if session.is_empty() || session.chars().count() > 512 {
        return refuse("invalid_session");
    }
    if db.execute("UPDATE delegation_provisioning SET engine_session_ref=?,step='ready',status='ready',updated_at=?
        WHERE channel_id=? AND engine_session_ref IS NULL AND step='starting' AND status='starting'",
        (session,crate::now(),&credential.channel_id))? != 1 { return refuse("session_already_bound"); }
    Ok(())
}
pub fn revoke_tx(db: &Transaction<'_>, channel: &str) -> CoreResult<()> {
    db.execute(
        "UPDATE trusted_channels SET revoked_at=? WHERE channel_id=? AND revoked_at IS NULL",
        (crate::now(), channel),
    )?;
    Ok(())
}

#[cfg(test)]
mod recommendation_tests {
    use super::TechnicalRecoveryQuestion;
    use serde_json::json;

    fn question(actions: &[&str], recommended: Option<&str>) -> TechnicalRecoveryQuestion {
        let options: Vec<_> = actions
            .iter()
            .map(|a| json!({"action":a,"label":format!("Do {a}")}))
            .collect();
        serde_json::from_value(json!({"text":"Q?","options":options,"recommended":recommended}))
            .unwrap()
    }
    fn marked(q: &TechnicalRecoveryQuestion) -> Vec<bool> {
        q.stored_options()
            .iter()
            .map(|o| o["recommended"] == true)
            .collect()
    }

    #[test]
    fn an_unrecommended_runtime_question_gets_a_deterministic_safe_recommendation() {
        assert_eq!(
            marked(&question(&["ask_owner", "retry"], None)),
            [false, true]
        );
        assert_eq!(
            marked(&question(
                &["keep_both", "preserve_separate", "ask_owner"],
                None
            )),
            [false, true, false]
        );
        assert_eq!(marked(&question(&["x", "y"], None)), [true, false]);
        // The author's own choice is kept.
        assert_eq!(
            marked(&question(&["retry", "ask_owner"], Some("ask_owner"))),
            [false, true]
        );
    }

    fn labelled(actions: &[&str]) -> TechnicalRecoveryQuestion {
        let options: Vec<_> = actions
            .iter()
            .map(
                |a| json!({"action":a,"label":format!("Label {a}"),"detail":format!("Detail {a}")}),
            )
            .collect();
        serde_json::from_value(json!({"text":"Q?","options":options,"recommended":actions[0]}))
            .unwrap()
    }
    fn allowed(actions: &[&str]) -> Vec<String> {
        actions.iter().map(|a| a.to_string()).collect()
    }

    #[test]
    fn reversed_actions_are_reordered_with_their_labels_and_details() {
        let mut q = labelled(&["ask_owner", "retry"]);
        q.validate(&allowed(&["retry", "ask_owner"])).unwrap();
        assert_eq!(q.action_ids(), ["retry", "ask_owner"]);
        let stored = q.stored_options();
        assert_eq!(stored[0]["label"], "Label retry");
        assert_eq!(stored[0]["detail"], "Detail retry");
        assert_eq!(stored[1]["label"], "Label ask_owner");
        // The author's recommendation follows its action, not its position.
        assert_eq!(stored[1]["recommended"], true);
        assert!(stored[0].get("recommended").is_none());
    }

    #[test]
    fn action_set_mismatches_name_the_field_and_the_expected_ids() {
        use crate::CoreError;
        for (given, problem) in [
            (&["retry", "bogus"][..], "unsupported_action"),
            (&["retry", "retry"][..], "duplicate_action"),
            (&["retry"][..], "missing_action"),
        ] {
            let mut q = labelled(given);
            match q.validate(&allowed(&["retry", "ask_owner"])).unwrap_err() {
                CoreError::RecoveryQuestionActions {
                    problem: p,
                    expected,
                    received,
                } => {
                    assert_eq!(p, problem);
                    assert_eq!(expected, ["retry", "ask_owner"]);
                    assert_eq!(received, given);
                }
                other => panic!("{other:?}"),
            }
        }
    }

    #[test]
    fn text_and_label_problems_keep_their_own_codes() {
        let ids = allowed(&["retry", "ask_owner"]);
        let mut q = labelled(&["retry", "ask_owner"]);
        q.text = "two\nlines".into();
        assert_eq!(
            q.validate(&ids).unwrap_err().code(),
            "technical_recovery_question_text"
        );
        let mut q = labelled(&["retry", "ask_owner"]);
        q.options[0].label = "  ".into();
        assert_eq!(
            q.validate(&ids).unwrap_err().code(),
            "technical_recovery_question_option_text"
        );
        let mut q = labelled(&["retry", "ask_owner"]);
        q.options[1].label = q.options[0].label.clone();
        assert_eq!(
            q.validate(&ids).unwrap_err().code(),
            "technical_recovery_question_duplicate_labels"
        );
        let mut q = labelled(&["retry", "ask_owner"]);
        q.recommended = Some("other".into());
        assert_eq!(
            q.validate(&ids).unwrap_err().code(),
            "technical_recovery_question_recommended"
        );
    }
}

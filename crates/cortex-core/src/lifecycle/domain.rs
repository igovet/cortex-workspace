//! Native lifecycle side effects. All functions use the caller's writer transaction.
//! Python oracle: orchestration/state.py:327-422,1579-1588,2152-2192;
//! orchestration/task_pause.py:18-81; orchestration/policy.py:142-163.
use super::{
    event_tx, request_tx,
    transition::task::{decide, Command},
    waits, MAX_AUTONOMOUS_COORDINATOR_RETURNS, MAX_COORDINATOR_RETURNS,
};
use crate::{
    error::refuse,
    ownership::{self, OwnerEpoch},
    CoreError, CoreResult, TaskState,
};
use rusqlite::{Connection, OptionalExtension, Transaction};
use serde_json::{json, Value};
use std::collections::{BTreeSet, HashMap, HashSet};

/// Both native entry points create the task and bind its owner and journal
/// in the same transaction. Only the transition policy chooses its phase.
pub fn insert_started_task_tx(
    db: &Transaction<'_>,
    task: &str,
    goal: &str,
) -> CoreResult<TaskState> {
    let initial = decide(TaskState::Created, Command::Start)
        .ok_or(CoreError::Refused("invalid_state_transition"))?;
    db.execute(
        "INSERT INTO runtime_tasks(task_id,state,goal,created_at,updated_at) VALUES (?,?,?,?,?)",
        (task, initial.as_str(), goal, crate::now(), crate::now()),
    )?;
    Ok(initial)
}

pub fn task_tx(db: &Connection, task: &str) -> CoreResult<(TaskState, i64)> {
    let row: Option<(String, i64)> = db
        .query_row(
            "SELECT state,revision FROM runtime_tasks WHERE task_id=?",
            [task],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let (state, revision) = row.ok_or(CoreError::Refused("unknown_task"))?;
    Ok((state.parse().map_err(CoreError::Refused)?, revision))
}
pub(crate) fn state_tx(
    db: &Transaction<'_>,
    task: &str,
    target: TaskState,
    blocker: Option<&str>,
) -> CoreResult<()> {
    apply_tx(db, task, Command::Advance(target), blocker)
}

/// Re-read the phase inside the writer transaction. The caller owns all
/// command-specific evidence and any associated effects in this transaction.
pub(crate) fn apply_tx(
    db: &Transaction<'_>,
    task: &str,
    command: Command,
    blocker: Option<&str>,
) -> CoreResult<()> {
    let (source, revision) = task_tx(db, task)?;
    let target = decide(source, command).ok_or(CoreError::Refused("invalid_state_transition"))?;
    // Reopen has its own durable boundary. Preserve the existing journal
    // contract and clear synthesis in the same write.
    if matches!(command, Command::Reopen { .. }) {
        if source != target {
            db.execute(
                "UPDATE runtime_tasks SET state=?,synthesis=NULL,blocker=NULL,updated_at=? WHERE task_id=?",
                (target.as_str(), crate::now(), task),
            )?;
            event_tx(
                db,
                task,
                "TASK_REOPENED",
                json!({"previous":source,"revision":revision}),
            )?;
        }
        return Ok(());
    }
    // Classified before anything of the transition is written, from the evidence the
    // task holds at this moment.
    let failure_class = (target == TaskState::Failed)
        .then(|| terminal_failure_class(db, task, revision, blocker))
        .flatten();
    if target.terminal() {
        super::obstacles::close_terminal_tx(db, task, target)?;
    }
    db.execute(
        "UPDATE runtime_tasks SET state=?,blocker=?,updated_at=? WHERE task_id=?",
        (target.as_str(), blocker, crate::now(), task),
    )?;
    let mut payload = json!({"previous":source,"state":target,"blocker":blocker});
    if let Some(class) = failure_class {
        payload["failure_class"] = json!(class);
    }
    event_tx(db, task, "TASK_STATE_CHANGED", payload)?;
    Ok(())
}

/// The infrastructure class of a task's failed end, when the blocker it ends with is a
/// stop the model did not cause ([`super::automatic::infrastructure_stop`], judged on
/// the task's own retained evidence). The terminal event carries it as
/// `failure_class`, the same field every other infrastructure failure event carries,
/// so a reader (the local routing history) can tell a lost engine or sandbox from a
/// route that was not capable. Anything that is not a validated infrastructure class
/// stays unclassified: a capability failure.
fn terminal_failure_class(
    db: &Connection,
    task: &str,
    revision: i64,
    blocker: Option<&str>,
) -> Option<&'static str> {
    let blocker = blocker.map(str::trim).filter(|b| !b.is_empty())?;
    super::automatic::infrastructure_stop(db, task, revision, blocker)
        .ok()
        .flatten()
        .filter(|class| super::loop_guard::infrastructure_class(class))
}
pub(crate) fn revoke_tx(
    db: &Transaction<'_>,
    task: &str,
    assignment: Option<&str>,
) -> CoreResult<()> {
    db.execute("UPDATE trusted_channels SET revoked_at=? WHERE task_id=? AND role='worker' AND revoked_at IS NULL
        AND (? IS NULL OR attempt_id IN (SELECT attempt_id FROM delegation_provisioning WHERE task_id=? AND idempotency_key=?))",
        (crate::now(),task,assignment,task,assignment))?;
    Ok(())
}
/// Service restart is not a process wait or permission to replay effects.
/// Keep questions, waits and nodes intact; only the execution's recovery state changes.
pub fn native_recovery_required_tx(
    db: &Transaction<'_>,
    task: &str,
    reason: &str,
) -> CoreResult<()> {
    let state = task_tx(db, task)?.0;
    if state.terminal() {
        return Ok(());
    }
    // An unresolved outcome-unknown barrier is evidence, not a reason that a later
    // refusal may overwrite. Only an explicit owner Retry clears it.
    let current: Option<String> = db.query_row(
        "SELECT blocker FROM runtime_tasks WHERE task_id=?",
        [task],
        |r| r.get(0),
    )?;
    let reason = match current.as_deref() {
        Some(existing) if existing.ends_with("outcome_unknown") => existing.to_owned(),
        _ => reason.to_owned(),
    };
    apply_tx(db, task, Command::Barrier, Some(&reason))
}

/// Recovery held the task for the outcome-unknown barrier `settled`, and the runtime
/// has since settled exactly that evidence itself (for example a legacy command
/// start whose receipt completed). That barrier no longer stands: the hold now names
/// `reason`, what the task's current facts still show. It never clears a hold, never
/// drives the task, and leaves any other barrier and every terminal task unchanged.
pub fn native_barrier_settled_tx(
    db: &Transaction<'_>,
    task: &str,
    settled: &str,
    reason: &str,
) -> CoreResult<bool> {
    let state = task_tx(db, task)?.0;
    let current: Option<String> = db.query_row(
        "SELECT blocker FROM runtime_tasks WHERE task_id=?",
        [task],
        |r| r.get(0),
    )?;
    if state.terminal() || current.as_deref() != Some(settled) || reason.trim().is_empty() {
        return Ok(false);
    }
    apply_tx(db, task, Command::Barrier, Some(reason))?;
    Ok(true)
}

/// Engine assignment identity and work-graph attempt identity are distinct.
/// Resolve the explicit delegation event binding, never guess one from the other.
/// Python: recovery/worker_reconciliation.py:49-84.
pub(crate) fn graph_attempt_tx(
    db: &Transaction<'_>,
    task: &str,
    assignment: &str,
    status: &str,
    reason: Option<&str>,
) -> CoreResult<()> {
    let s: Option<String> = db
        .query_row(
            "SELECT payload_json FROM task_events WHERE task_id=? AND assignment_ref=?
        AND event_type='delegation_requested' ORDER BY id DESC LIMIT 1",
            (task, assignment),
            |r| r.get(0),
        )
        .optional()?;
    if let Some(s) = s {
        let v: Value = serde_json::from_str(&s)?;
        if let Some(attempt) = v["work_attempt_ref"].as_str().filter(|s| !s.is_empty()) {
            let changed=db.execute("UPDATE work_assignment_attempts SET status=?,failure_reason=? WHERE task_id=? AND attempt_id=? AND status IN ('planned','running')",
                (status,reason,task,attempt))?;
            if changed > 0 {
                db.execute("UPDATE work_assignments SET status=? WHERE task_id=? AND assignment_id=(
                    SELECT assignment_id FROM work_assignment_attempts WHERE task_id=? AND attempt_id=?)",
                    (status,task,task,attempt))?;
                event_tx(
                    db,
                    task,
                    "ASSIGNMENT_STATE_CHANGED",
                    json!({"attempt_id":attempt,"status":status,"failure_reason":reason}),
                )?;
            }
        }
    }
    Ok(())
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CancellationCause {
    TaskStoppedForQuestion,
    TaskCancelled(String),
    Interrupted,
    OwnerRework,
    Replanning,
    ReturnedToCoordinator,
    AutomaticStop,
    OwnerResolvedWithoutCertification,
}

impl CancellationCause {
    pub fn as_str(&self) -> &str {
        match self {
            Self::TaskStoppedForQuestion => "task_stopped_for_question",
            Self::TaskCancelled(reason) => reason.as_str(),
            Self::Interrupted => "interrupted",
            Self::OwnerRework => "owner_rework",
            Self::Replanning => "replanning",
            Self::ReturnedToCoordinator => "returned_to_coordinator",
            Self::AutomaticStop => "automatic_stop",
            Self::OwnerResolvedWithoutCertification => "owner_resolved_without_certification",
        }
    }
}

/// Record all affected nodes, including unassigned pending work. A coordinator
/// handoff supersedes only the plan that returned. Task-wide stops reach every revision.
pub fn cancel_nodes_tx(
    db: &Transaction<'_>,
    task: &str,
    cause: CancellationCause,
) -> CoreResult<Vec<String>> {
    let reason = cause.as_str();
    let revision = if cause == CancellationCause::ReturnedToCoordinator {
        Some(task_tx(db, task)?.1)
    } else {
        None
    };
    let impacted = db.prepare(
        "SELECT revision,node_id,assignment_ref,status FROM runtime_nodes WHERE task_id=?1
         AND (?2 IS NULL OR revision=?2) AND status IN ('pending','running') ORDER BY revision,node_id",
    )?.query_map((task, revision), |r| Ok((
        r.get::<_,i64>(0)?,r.get::<_,String>(1)?,r.get::<_,Option<String>>(2)?,r.get::<_,String>(3)?
    )))?.collect::<Result<Vec<_>,_>>()?;
    let refs: Vec<String> = impacted
        .iter()
        .filter_map(|(_, _, a, _)| a.clone())
        .collect();
    db.execute(
        "UPDATE runtime_nodes SET status='cancelled' WHERE task_id=?1
         AND (?2 IS NULL OR revision=?2) AND status IN ('pending','running')",
        (task, revision),
    )?;
    for assignment in &refs {
        graph_attempt_tx(db, task, assignment, "failed", Some(reason))?;
    }
    if !impacted.is_empty() {
        let nodes = impacted.iter().map(|(revision,node,assignment,status)| json!({
            "revision":revision,"node_id":node,"assignment_ref":assignment,"reason":reason,"previous_status":status
        })).collect::<Vec<_>>();
        event_tx(
            db,
            task,
            "LIVE_ASSIGNMENTS_CANCELLED",
            json!({"assignment_refs":refs,"nodes":nodes,"reason":reason}),
        )?;
    }
    Ok(refs)
}

/// The language the owner chose for this task's messages: the task settings' `en`/`ru`, and
/// for `auto` (or no setting) the language of the original owner request.
pub fn task_language_tx(db: &Connection, task: &str) -> CoreResult<&'static str> {
    let chosen: Option<String> = db
        .query_row(
            "SELECT json_extract(payload_json,'$.settings.language') FROM runtime_events
             WHERE task_id=? AND type='NATIVE_TASK_SETTINGS' ORDER BY id DESC LIMIT 1",
            [task],
            |r| r.get(0),
        )
        .optional()?
        .flatten();
    match chosen.as_deref() {
        Some("ru") => return Ok("ru"),
        Some("en") => return Ok("en"),
        _ => {}
    }
    let admission: Option<(String, Option<String>)> = db
        .query_row(
            "SELECT coalesce(json_extract(payload_json,'$.goal'),''),
                    json_extract(payload_json,'$.options.sprintChatLanguage') FROM runtime_events
             WHERE task_id=? AND type='NATIVE_START_ADMITTED' ORDER BY id LIMIT 1",
            [task],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    // Older rows may have a retained effective language but no native admission.
    if admission.is_none() {
        let retained: Option<String> = db
            .query_row(
                "SELECT language FROM task_language WHERE task_id=?",
                [task],
                |r| r.get(0),
            )
            .optional()?;
        match retained.as_deref() {
            Some("ru") => return Ok("ru"),
            Some("en") => return Ok("en"),
            _ => {}
        }
    }
    let (goal, sprint_language) = admission.unwrap_or_default();
    match sprint_language.as_deref() {
        Some("ru") => return Ok("ru"),
        Some("en") => return Ok("en"),
        _ => {}
    }
    let goal = goal.as_str();
    if goal.starts_with(super::sprint_planning::PROMPT_PREFIX)
        && super::sprint_planning::enabled(db, task)?
    {
        if let Some(language) = super::sprint_planning::prompt_language(goal) {
            return Ok(language);
        }
    }
    Ok(infer_language(goal))
}

pub fn infer_language(goal: &str) -> &'static str {
    let cyrillic =
        goal.chars()
            .filter(|c| c.is_alphabetic())
            .take(400)
            .fold((0, 0), |(ru, all), c| {
                (
                    ru + usize::from(('\u{400}'..='\u{4ff}').contains(&c)),
                    all + 1,
                )
            });
    if cyrillic.1 > 0 && cyrillic.0 * 2 >= cyrillic.1 {
        "ru"
    } else {
        "en"
    }
}
/// Plain-language form of runtime blockers whose raw code would otherwise reach
/// an owner question, in the task's language. An unknown blocker is named as an
/// internal stop with its code in parentheses, never as the bare code.
pub(crate) fn owner_readable_blocker(blocker: &str, ru: bool) -> String {
    let (en, ruw) = match blocker {
        "worker_stopped_by_coordinator" => (
            "the coordinator stopped a worker so the plan can change",
            "координатор остановил воркера, чтобы изменить план",
        ),
        "worker_stopped_by_owner" => (
            "a worker was stopped and the remaining planned work depends on it or has nothing left to run",
            "воркер был остановлен, а оставшаяся запланированная работа зависит от него или выполнять больше нечего",
        ),
        "native_session_start_failed" => ("a worker session could not start", "не удалось запустить сессию воркера"),
        "coordinator_session_start_failed" => ("the coordinator session could not start", "не удалось запустить сессию координатора"),
        "worker_failed" | "worker_failure_not_retryable" => ("a worker failed", "воркер завершился с ошибкой"),
        "worker_refusal" => ("automatic attempts for a blocked worker step stopped", "автоматические попытки заблокированного шага остановлены"),
        "worker_retry_limit" => ("a worker kept failing after the allowed retries", "воркер продолжал падать после всех разрешённых повторов"),
        "verification_failed" => ("the runtime verification failed", "проверка результата не прошла"),
        "verification_no_progress" => (
            "the same runtime verification kept failing on an unchanged project",
            "одна и та же проверка результата продолжала падать при неизменном проекте",
        ),
        "review_blocked" => ("the independent review blocked the result", "независимое ревью заблокировало результат"),
        "review_cycle_limit" => ("the review cycle limit was reached", "достигнут предел циклов ревью"),
        "review_no_progress" => (
            "fixes and review stopped making progress",
            "исправления и ревью перестали давать результат",
        ),
        "review_incomplete" => (
            "the independent review could not cover the whole change",
            "независимое ревью не смогло охватить всё изменение",
        ),
        "goal_not_met" | "completion_goal_not_met" => (
            "the approved work does not yet deliver everything the task asked for",
            "одобренная работа пока не выполняет всё, что требовала задача",
        ),
        "verification_review_revision_changed" => (
            "the files changed after the review",
            "файлы изменились после ревью",
        ),
        "verification_revision_unavailable" | "review_revision_unavailable" => (
            "the state of the project files could not be read",
            "не удалось прочитать состояние файлов проекта",
        ),
        "project_revision_unavailable" => (
            "the project's Git repository could not be read",
            "не удалось прочитать Git-репозиторий проекта",
        ),
        b if b.starts_with("project_unobservable_") => (
            "the project files could not be observed completely",
            "не удалось полностью прочитать файлы проекта",
        ),
        "native_progress_limit" => ("the task reached its limit of steps", "задача достигла предела шагов"),
        "coordinator_no_progress_limit" => ("the coordinator stopped making progress", "координатор перестал продвигаться"),
        "native_turn_degenerate" => (
            "the model produced unusable output twice in a row",
            "модель дважды подряд выдала непригодный ответ",
        ),
        "sprint_output_required" => (
            "the current revision lacks a confirmed required sprint output",
            "в текущей ревизии не подтверждён обязательный артефакт спринта",
        ),
        "no_runnable_nodes" => ("no planned step can run", "ни один запланированный шаг не может выполниться"),
        "scheduler_capacity_timeout" => ("no capacity became free for the next step in time", "для следующего шага вовремя не освободилась мощность"),
        // What held the step is stated from recorded facts by `stop_notice`, never guessed here.
        "native_continuation_unavailable" => ("no planned step could be started", "не удалось запустить ни один запланированный шаг"),
        "native_turn_outcome_unknown" => (
            "the coordinator's turn was interrupted and whether some of its actions finished is unknown",
            "ход координатора был прерван, и неизвестно, завершились ли некоторые его действия",
        ),
        "assignment_worktree_conflict" => (
            "the separate worktree changes could not be integrated",
            "не удалось перенести изменения из отдельного рабочего дерева Git",
        ),
        b if b.starts_with("assignment_worktree_") => (
            "an operation in the separate worktree could not be confirmed",
            "не удалось подтвердить операцию в отдельном рабочем дереве Git",
        ),
        "lost_worker_action_outcome_unknown" => (
            "a worker's turn ended without an accepted result, and whether some of its actions finished is not known",
            "ход воркера закончился без принятого результата, и неизвестно, завершились ли некоторые его действия",
        ),
        b if b.starts_with("lost_worker_") => ("a worker process was lost", "процесс воркера был потерян"),
        b if b.starts_with("completion_") => ("the work could not be confirmed as complete", "не удалось подтвердить, что работа завершена"),
        _ => ("", ""),
    };
    match (en.is_empty(), ru) {
        (false, false) => en.to_owned(),
        (false, true) => ruw.to_owned(),
        (true, false) => format!("an internal stop ({blocker})"),
        (true, true) => format!("внутренняя остановка ({blocker})"),
    }
}
/// The first line of the runtime stop question: what stopped the task.
pub fn stop_headline(blocker: &str, ru: bool) -> String {
    if ru {
        format!(
            "Задача остановлена: {}.",
            owner_readable_blocker(blocker, true)
        )
    } else {
        format!(
            "The task stopped: {}.",
            owner_readable_blocker(blocker, false)
        )
    }
}
/// The runtime stop question's fixed option labels: always English, whatever the task
/// language. `STOP_OPTIONS_RU` is the legacy wording of questions already open in older
/// stores; answers are matched against both (see `waits::answer_tx`).
pub const STOP_OPTIONS_EN: [&str; 2] = [
    "Continue: let the coordinator decide how to proceed",
    "Finish: close the task as is, without certifying unfinished work",
];
pub const STOP_OPTIONS_RU: [&str; 2] = [
    "Продолжить: координатор решит, как действовать дальше",
    "Завершить: закрыть задачу как есть, без подтверждения незавершённой работы",
];
/// A cancelled node of the current revision that the owner stopped after the latest
/// return to the coordinator. Runtime cancellations (returns, stops) never count.
pub fn owner_stop_unhandled_tx(db: &Transaction<'_>, task: &str) -> CoreResult<bool> {
    let (_, revision) = task_tx(db, task)?;
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM runtime_events e JOIN runtime_nodes n
            ON n.task_id=e.task_id AND n.assignment_ref=json_extract(e.payload_json,'$.assignment_ref')
         WHERE e.task_id=? AND e.type='WORKER_STOPPED_BY_OWNER' AND n.revision=? AND n.status='cancelled'
         AND e.id>coalesce((SELECT max(id) FROM runtime_events WHERE task_id=? AND type='RETURNED_TO_COORDINATOR'),0))",
        (task, revision, task),
        |r| r.get(0),
    )?)
}
/// A coordinator stop requests a fresh plan at the next safe boundary, rather
/// than making the cancelled node claimable in place or dropping its history.
pub fn coordinator_stop_pending(db: &Connection, task: &str) -> CoreResult<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM runtime_events e JOIN runtime_tasks t USING(task_id)
         WHERE e.task_id=? AND e.type='WORKER_STOPPED_BY_COORDINATOR'
           AND json_extract(e.payload_json,'$.revision')=t.revision
           AND e.id>coalesce((SELECT max(id) FROM runtime_events
               WHERE task_id=e.task_id AND type='RETURNED_TO_COORDINATOR'),0))",
        [task],
        |r| r.get(0),
    )?)
}

/// Command cancellation is not confirmed just because its wait was cancelled.
pub fn coordinator_stop_commands_settled(
    db: &Connection,
    task: &str,
    channel: &str,
) -> CoreResult<bool> {
    super::effects::channel_commands_known(db, task, channel)
}

/// Hand the owner stop to the coordinator only after independent work drains.
/// A held checkpoint or external watch still belongs to the current revision.
pub fn owner_stopped_work_is_idle_tx(db: &Transaction<'_>, task: &str) -> CoreResult<bool> {
    let (state, revision) = task_tx(db, task)?;
    if state != TaskState::Executing || !owner_stop_unhandled_tx(db, task)? {
        return Ok(false);
    }
    let graph = crate::scheduler::ready_graph(db, task, revision, "execution")?;
    if graph.held_ready
        || graph
            .nodes
            .iter()
            .any(|n| matches!(n.status.as_str(), "running" | "failed"))
    {
        return Ok(false);
    }
    for node in graph.ready {
        if !crate::scheduler::retry::exhausted(db, task, revision, &node)? {
            return Ok(false);
        }
    }
    Ok(true)
}
/// Stop is not successful completion. The automatic policy decides whether to
/// continue, cool down or record an owner question ([`super::automatic`]). A task
/// already waiting on a question or wait keeps it.
pub fn stop_tx(db: &Transaction<'_>, task: &str, blocker: &str) -> CoreResult<TaskState> {
    let (source, _) = task_tx(db, task)?;
    if source.terminal() || source == TaskState::Paused {
        return refuse("task_not_stoppable");
    }
    if blocker.trim().is_empty() {
        return refuse("blocker_required");
    }
    super::automatic::stop_tx(db, task, blocker)
}
/// The runtime stop question an earlier version recorded (`runtime_stop`), for tests
/// of how a store that still holds one renders and answers it. The runtime itself no
/// longer asks it.
#[cfg(test)]
pub(crate) fn legacy_stop_question_tx(
    db: &Transaction<'_>,
    task: &str,
    blocker: &str,
) -> CoreResult<TaskState> {
    let (_, revision) = task_tx(db, task)?;
    let ru = task_language_tx(db, task)? == "ru";
    let notice = super::stop_notice::explain_tx(db, task, blocker, ru)?;
    waits::cancel_tx(db, task, None, "task_stopped_for_question", "cancelled")?;
    cancel_nodes_tx(db, task, CancellationCause::TaskStoppedForQuestion)?;
    revoke_tx(db, task, None)?;
    let supersedes = db
        .prepare(
            "SELECT id FROM pending_questions WHERE task_id=? AND status='open' ORDER BY rowid",
        )?
        .query_map([task], |r| r.get::<_, String>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    db.execute("UPDATE pending_questions SET status='superseded',answered_at=? WHERE task_id=? AND status='open'",
        (crate::now(),task))?;
    let id = format!("pq_{}", uuid::Uuid::new_v4().simple());
    let options = json!(STOP_OPTIONS_EN);
    db.execute(
        "INSERT INTO pending_questions(id,task_id,dedup_key,text,options_json,status,created_at)
        VALUES (?,?,?,?,?,'open',?)",
        (
            &id,
            task,
            format!("runtime:stop:{id}"),
            &notice.text,
            options.to_string(),
            crate::now(),
        ),
    )?;
    let mut payload = json!({"question_id":id,"question":notice.text,"options":options,
        "resume_state":"RECOVERING","blocker":blocker,"revision":revision,"runtime_stop":true,"supersedes":supersedes,"asked_by":"runtime"});
    if let (Some(p), Value::Object(n)) = (payload.as_object_mut(), notice.payload()) {
        p.extend(n);
    }
    crate::workspace::anchor_conversation_decision_tx(db, task, &mut payload)?;
    db.execute(
        "INSERT INTO runtime_events(task_id,type,actor,payload_json,created_at)
         VALUES (?,'USER_QUESTION_REQUESTED','runtime',?,?)",
        (task, payload.to_string(), crate::now()),
    )?;
    state_tx(db, task, TaskState::WaitingUser, Some(blocker))?;
    Ok(TaskState::WaitingUser)
}
pub fn cancel_task_tx(db: &Transaction<'_>, task: &str, reason: &str) -> CoreResult<()> {
    let (state, _) = task_tx(db, task)?;
    if state.terminal() {
        return Ok(());
    }
    waits::cancel_tx(db, task, None, reason, "cancelled")?;
    cancel_nodes_tx(db, task, CancellationCause::TaskCancelled(reason.to_owned()))?;
    revoke_tx(db, task, None)?;
    db.execute("UPDATE pending_questions SET status='cancelled',answered_at=? WHERE task_id=? AND status='open'",
        (crate::now(),task))?;
    apply_tx(db, task, Command::Cancel, Some(reason))
}
/// Turn cancellation does not erase an explicit owner PAUSED hold.
pub fn interrupt_tx(db: &Transaction<'_>, task: &str) -> CoreResult<()> {
    let (state, _) = task_tx(db, task)?;
    if state.terminal() || state == TaskState::Paused {
        return Ok(());
    }
    waits::cancel_tx(db, task, None, "interrupted", "cancelled")?;
    cancel_nodes_tx(db, task, CancellationCause::Interrupted)?;
    revoke_tx(db, task, None)?;
    event_tx(db, task, "TURN_INTERRUPTED", json!({}))?;
    apply_tx(db, task, Command::Interrupt, None)
}
/// Python `policy.apply_steering`: an owner message to a COMPLETED or FAILED task
/// reopens it for a fresh plan. Old nodes and results stay in their revision; the
/// unsettled result text and blocker are cleared. A task the owner already closed
/// stays closed. Other states are unchanged.
pub fn reopen_tx(db: &Transaction<'_>, task: &str) -> CoreResult<bool> {
    let (state, _) = task_tx(db, task)?;
    if decide(state, Command::Reopen { closed: false }) == Some(state) {
        return Ok(false);
    }
    let closed: bool = db.query_row(
        "SELECT coalesce((SELECT max(id) FROM runtime_events WHERE task_id=?1 AND type='OWNER_TASK_RESOLVED'),0)
            > coalesce((SELECT max(id) FROM runtime_events WHERE task_id=?1 AND type='TASK_REOPENED'),0)",
        [task],
        |r| r.get(0),
    )?;
    let command = Command::Reopen { closed };
    if decide(state, command).is_none() {
        return refuse("task_not_resumable");
    }
    if state == TaskState::Completed {
        crate::workspace::retain_legacy_result_before_reopen_tx(db, task)?;
    }
    apply_tx(db, task, command, None)?;
    Ok(true)
}
/// Explicit owner rework is the only transition that clears a closed task's hold.
pub(crate) fn owner_rework_tx(
    db: &Transaction<'_>,
    task: &str,
    mut payload: Value,
) -> CoreResult<i64> {
    let (state, revision) = task_tx(db, task)?;
    if state == TaskState::Completed {
        crate::workspace::retain_legacy_result_before_reopen_tx(db, task)?;
    }
    let synthesis: Option<String> = db.query_row(
        "SELECT synthesis FROM runtime_tasks WHERE task_id=?",
        [task],
        |r| r.get(0),
    )?;
    waits::cancel_tx(db, task, None, "owner_rework", "cancelled")?;
    cancel_nodes_tx(db, task, CancellationCause::OwnerRework)?;
    db.execute("UPDATE pending_questions SET status='superseded',answered_at=? WHERE task_id=? AND status='open'",
        (crate::now(),task))?;
    db.execute(
        "UPDATE trusted_channels SET revoked_at=? WHERE task_id=? AND revoked_at IS NULL",
        (crate::now(), task),
    )?;
    db.execute("DELETE FROM task_stopped WHERE task_id=?", [task])?;
    db.execute(
        "UPDATE task_orchestration SET wait_reason=NULL WHERE task_id=?",
        [task],
    )?;
    db.execute(
        "UPDATE runtime_tasks SET synthesis=NULL WHERE task_id=?",
        [task],
    )?;
    payload["closed"]["synthesis"] = json!(synthesis);
    apply_tx(db, task, Command::Rework, None)?;
    payload["origin"] = json!("owner_rework");
    payload["previous"] = json!(state);
    payload["revision"] = json!(revision);
    event_tx(db, task, "TASK_REOPENED", payload)
}
/// Direct answers cannot bypass the explicit request for another planning cycle.
pub(crate) fn owner_rework_needs_plan(db: &rusqlite::Connection, task: &str) -> CoreResult<bool> {
    let Some(rework) = crate::workspace::control::owner_rework_event(db, task)? else {
        return Ok(false);
    };
    Ok(!db.query_row(
        "SELECT EXISTS(SELECT 1 FROM runtime_events WHERE task_id=? AND id>? AND type='PLAN_ACCEPTED')",
        (task, rework), |row| row.get::<_, bool>(0),
    )?)
}

/// A worker stop cancels only that worker's waits; its capacity is NOT released.
pub fn stop_assignment_tx(
    db: &Transaction<'_>,
    task: &str,
    assignment: &str,
    reason: &str,
) -> CoreResult<()> {
    stop_assignment_with_origin_tx(db, task, assignment, reason, None)
}

/// Admission has already checked the exact active steering source and worker.
pub(super) fn stop_assignment_with_origin_tx(
    db: &Transaction<'_>,
    task: &str,
    assignment: &str,
    reason: &str,
    coordinator: Option<Value>,
) -> CoreResult<()> {
    let found: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM runtime_nodes WHERE task_id=? AND assignment_ref=?)",
        (task, assignment),
        |r| r.get(0),
    )?;
    if !found {
        return refuse("unknown_assignment");
    }
    waits::cancel_tx(db, task, Some(assignment), reason, "cancelled")?;
    revoke_tx(db, task, Some(assignment))?;
    let changed=db.execute("UPDATE runtime_nodes SET status='cancelled' WHERE task_id=? AND assignment_ref=? AND status IN ('pending','running')",
        (task,assignment))?;
    graph_attempt_tx(db, task, assignment, "failed", Some(reason))?;
    if changed > 0 {
        event_tx(
            db,
            task,
            "LIVE_ASSIGNMENTS_CANCELLED",
            json!({"assignment_refs":[assignment],"reason":reason}),
        )?;
        if let Some(mut diagnostic) = coordinator {
            diagnostic["assignment_ref"] = json!(assignment);
            diagnostic["reason"] = json!(reason);
            diagnostic["accepted"] = json!(false);
            event_tx(db, task, "WORKER_STOPPED_BY_COORDINATOR", diagnostic)?;
        } else {
            event_tx(
                db,
                task,
                "WORKER_STOPPED_BY_OWNER",
                json!({"assignment_ref":assignment,"reason":reason}),
            )?;
        }
    }
    db.execute("INSERT OR IGNORE INTO task_events(task_id,event_type,assignment_ref,dedup_key,payload_json,origin,created_at)
        VALUES (?,'assignment_cancel_requested',?,?,?,'runtime',?)",
        (task,assignment,format!("stop:{assignment}"),json!({"reason":reason}).to_string(),crate::now()))?;
    Ok(())
}
pub fn pause_saved_tx(db: &Connection, task: &str) -> CoreResult<Option<Value>> {
    let row:Option<String>=db.query_row("SELECT payload_json FROM runtime_events WHERE task_id=? AND type='OWNER_TASK_PAUSED' ORDER BY id DESC LIMIT 1",
        [task],|r|r.get(0)).optional()?;
    row.map(|s| Ok(serde_json::from_str(&s)?)).transpose()
}
/// Owner adapter uses the displayed workspace task version. Unbound Core callers
/// use the task's event cursor, obtained with this same function.
pub fn pause_version_tx(db: &Transaction<'_>, task: &str) -> CoreResult<i64> {
    let v: Option<i64> = db
        .query_row(
            "SELECT t.version FROM workspace_tasks t JOIN workspace_executions e USING(task_id)
        WHERE e.runtime_task_id=?",
            [task],
            |r| r.get(0),
        )
        .optional()?;
    Ok(match v {
        Some(v) => v,
        None => db.query_row(
            "SELECT coalesce(max(id),0) FROM runtime_events WHERE task_id=?",
            [task],
            |r| r.get(0),
        )?,
    })
}
/// Who caused a pause or resume. Every runtime event is written with the actor
/// `runtime`, so the initiator is recorded in the event payload: an owner pause must
/// stay distinguishable from one the runtime recorded around a service stop.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PauseInitiator {
    /// The owner paused or resumed through Workspace or the incoming ACP client.
    Owner,
    /// The runtime created the task paused (for example a pull resolver).
    Runtime,
    /// A service stop or package upgrade recorded the pause around its stop.
    ServiceStop,
}
impl PauseInitiator {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Owner => "owner",
            Self::Runtime => "runtime",
            Self::ServiceStop => "service_stop",
        }
    }
    /// Pauses recorded by stop/upgrade tooling carry a `service-stop:` or
    /// `owner-upgrade-pause` request key; every other keyed pause is the owner's.
    pub fn for_key(key: &str) -> Self {
        if key.starts_with("service-stop:") || key.starts_with("owner-upgrade-pause") {
            Self::ServiceStop
        } else {
            Self::Owner
        }
    }
}
/// Called only by the authenticated owner adapter, not model dispatch.
/// An urgent pause ignores stale displayed content; resume requires its exact version.
pub fn owner_pause_tx(
    db: &Transaction<'_>,
    task: &str,
    owner: &OwnerEpoch,
    key: &str,
    resume: bool,
    expected_version: i64,
) -> CoreResult<Value> {
    owner_pause_as_tx(
        db,
        task,
        owner,
        key,
        resume,
        expected_version,
        PauseInitiator::for_key(key),
    )
}
pub fn owner_pause_as_tx(
    db: &Transaction<'_>,
    task: &str,
    owner: &OwnerEpoch,
    key: &str,
    resume: bool,
    expected_version: i64,
    initiator: PauseInitiator,
) -> CoreResult<Value> {
    ownership::check_tx(db, task, owner)?;
    request_tx(
        db,
        task,
        &owner.owner,
        key,
        "owner_pause",
        &json!({"resume":resume,"version":expected_version,"epoch":owner.epoch}),
        || {
            let bound_epoch: Option<i64> = db
                .query_row(
                    "SELECT owner_epoch FROM workspace_executions WHERE runtime_task_id=?",
                    [task],
                    |r| r.get(0),
                )
                .optional()?
                .flatten();
            if bound_epoch.is_some_and(|epoch| epoch != owner.epoch) {
                return refuse("stale_epoch");
            }
            let (before, _) = task_tx(db, task)?;
            if before.terminal() {
                return refuse("task_not_resumable");
            }
            if resume && pause_version_tx(db, task)? != expected_version {
                return refuse("stale_version");
            }
            if resume && before == TaskState::Recovering {
                if let Some(event) = super::automatic::owner_cap(db, task)? {
                    super::automatic::require_known_effects(db, task)?;
                    // Keep the original hold until the host qualifies a route
                    // and actually admits the fresh planning turn.
                    return Ok(json!({"state":before,"outcome":"recorded","stopEvent":event}));
                }
            }
            let (command, blocker) = if resume {
                let saved =
                    pause_saved_tx(db, task)?.ok_or(CoreError::Refused("task_not_paused"))?;
                if before != TaskState::Paused {
                    return refuse("task_not_paused");
                }
                let target = saved["resumeState"]
                    .as_str()
                    .ok_or(CoreError::Refused("invalid_pause_record"))?
                    .parse()
                    .map_err(CoreError::Refused)?;
                // A barrier recorded while paused (restart with unknown outcomes) is
                // never erased by Resume: the task returns as RECOVERING, retryable.
                let held: Option<String> = db.query_row(
                    "SELECT blocker FROM runtime_tasks WHERE task_id=?",
                    [task],
                    |r| r.get(0),
                )?;
                let held = held.filter(|b| b.ends_with("outcome_unknown"));
                // Only an unfinished node's exact attempt can hold Resume.
                // Retire old deliveries while retaining recorded command exits
                // for replacement workers.
                let delivery_unknown = waits::active_delivery_unknown_tx(db, task)?;
                waits::recover_deliveries_tx(db, task)?;
                let barrier = match (held, delivery_unknown) {
                    (Some(b), _) => Some(b),
                    (None, true) => Some("native_answer_delivery_outcome_unknown".to_owned()),
                    (None, false) => None,
                };
                let command = Command::Resume {
                    saved: target,
                    unknown: barrier.is_some(),
                };
                let target =
                    decide(before, command).ok_or(CoreError::Refused("invalid_pause_record"))?;
                // Resuming the runtime's own pause starts every loop window afresh
                // (`loop_guard::window_start`): the owner chose to continue.
                event_tx(
                    db,
                    task,
                    "OWNER_TASK_RESUMED",
                    json!({"state":target,"questionIds":saved["questionIds"],"barrier":barrier,
                        "initiator":initiator.as_str(),"runtime_pause":saved["runtimePause"]}),
                )?;
                (
                    command,
                    barrier.or_else(|| saved["blocker"].as_str().map(str::to_owned)),
                )
            } else {
                if before == TaskState::Paused {
                    return refuse("already_paused");
                }
                let blocker = pause_record_tx(db, task, before, initiator, None)?;
                (Command::Pause, blocker)
            };
            let target =
                decide(before, command).ok_or(CoreError::Refused("invalid_pause_record"))?;
            apply_tx(db, task, command, blocker.as_deref())?;
            // A decision that ended without progress before the pause is asked about
            // now instead of being restarted into the same loop.
            if resume && target == TaskState::Executing {
                super::stall::on_resume_tx(db, task)?;
            }
            // A barrier for an effect with an unknown outcome is not an owner hold: the
            // resumed task continues with that uncertainty recorded for its coordinator.
            if resume
                && target == TaskState::Recovering
                && blocker
                    .as_deref()
                    .is_some_and(|b| b.ends_with("outcome_unknown"))
                && super::automatic::continue_unsettled_tx(db, task, blocker.as_deref().unwrap())?
            {
                return Ok(
                    json!({"state":TaskState::Recovering,"outcome":"recorded","continued":true}),
                );
            }
            Ok(json!({"state":target,"outcome":"recorded"}))
        },
    )
}
/// Record a pause of `task` from state `before` (not PAUSED): open waits are kept for
/// Resume (`owner_paused`, `continuation_required`, their channels revoked), and
/// `OWNER_TASK_PAUSED` saves the state, blocker, open questions and waits that Resume
/// restores. `runtime_pause` names the runtime's own pause report
/// (`runtime_pause::EVENT`) when the runtime paused the task itself. Returns the
/// blocker the paused task keeps; the caller moves the task to PAUSED with it.
pub(crate) fn pause_record_tx(
    db: &Transaction<'_>,
    task: &str,
    before: TaskState,
    initiator: PauseInitiator,
    runtime_pause: Option<i64>,
) -> CoreResult<Option<String>> {
    let questions = db
        .prepare("SELECT id FROM pending_questions WHERE task_id=? AND status='open'")?
        .query_map([task], |r| r.get::<_, String>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    let mut ids = Vec::new();
    for mut w in waits::projection_tx(db, task)? {
        if ["open", "ready"].contains(&w["status"].as_str().unwrap_or(""))
            && waits::valid_tx(db, &w)?
        {
            w["owner_paused"] = json!(true);
            w["continuation_required"] = json!(true);
            waits::change_tx(db, &mut w)?;
            db.execute(
                "UPDATE trusted_channels SET revoked_at=? WHERE channel_id=? AND revoked_at IS NULL",
                (crate::now(), w["channel_id"].as_str()),
            )?;
            ids.push(w["wait_id"].clone());
        }
    }
    // Resume continues from exactly where the task was paused. Running turns end at
    // Pause; their nodes stay `running` and are continued by the lost-worker retry /
    // coordinator recovery of the driver.
    let blocker: Option<String> = db.query_row(
        "SELECT blocker FROM runtime_tasks WHERE task_id=?",
        [task],
        |r| r.get(0),
    )?;
    let mut saved = json!({"previous":before,"resumeState":before,
        "blocker":blocker,"questionIds":questions,"waitIds":ids,
        "initiator":initiator.as_str()});
    if let Some(report) = runtime_pause {
        saved["runtimePause"] = json!(report);
    }
    event_tx(db, task, "OWNER_TASK_PAUSED", saved)?;
    Ok(blocker)
}
/// The owner answered the runtime's own stop question (resume RECOVERING) and
/// nothing has run since. Python hands that answer to a new coordinator turn
/// (workspace_api._answer -> dispatch_answer); the stopped native driver is gone,
/// so the host must relaunch it or the task stays in RECOVERING forever.
pub fn stop_continuation_owed_tx(db: &Transaction<'_>, task: &str) -> CoreResult<bool> {
    let row: Option<(String, Option<String>)> = db
        .query_row(
            "SELECT state,blocker FROM runtime_tasks WHERE task_id=?",
            [task],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let Some((state, blocker)) = row else {
        return Ok(false);
    };
    if state != TaskState::Recovering.as_str() || blocker.is_some_and(|b| !b.is_empty()) {
        return Ok(false);
    }
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM runtime_events c WHERE c.task_id=? AND c.type='TASK_STATE_CHANGED'
            AND c.id=(SELECT max(id) FROM runtime_events WHERE task_id=c.task_id AND type='TASK_STATE_CHANGED')
            AND json_extract(c.payload_json,'$.previous')='WAITING_USER'
            AND json_extract(c.payload_json,'$.state')='RECOVERING'
            AND c.id>(SELECT coalesce(max(q.id),0) FROM runtime_events q WHERE q.task_id=c.task_id
                AND q.type='USER_QUESTION_REQUESTED' AND json_extract(q.payload_json,'$.runtime_stop')=1)
            AND EXISTS(SELECT 1 FROM runtime_events q WHERE q.task_id=c.task_id AND q.id<c.id
                AND q.type='USER_QUESTION_REQUESTED' AND json_extract(q.payload_json,'$.runtime_stop')=1)
            AND NOT EXISTS(SELECT 1 FROM runtime_events s WHERE s.task_id=c.task_id AND s.id>c.id
                AND s.type IN ('TURN_INTERRUPTED','NATIVE_COORDINATOR_CONTINUED')))",
        [task],
        |r| r.get(0),
    )?)
}
/// Explicit desktop continuation after this host observed every owned process exit.
/// Old nodes/results remain in their revision; the coordinator must submit a fresh plan.
pub fn native_continue_tx(db: &Transaction<'_>, task: &str) -> CoreResult<()> {
    let state = task_tx(db, task)?.0;
    if state.terminal() || state == TaskState::Paused {
        return refuse("task_not_resumable");
    }
    let unsettled: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM delegation_provisioning WHERE task_id=? AND status!='terminated')
         OR EXISTS(SELECT 1 FROM capacity_reservations WHERE task_id=? AND state!='released')",
        (task,task), |r| r.get(0))?;
    if unsettled {
        return refuse("lost_worker_termination_unconfirmed");
    }
    let cap = super::automatic::owner_cap(db, task)?;
    if cap.is_some() {
        super::automatic::require_known_effects(db, task)?;
    }
    interrupt_tx(db, task)?;
    db.execute("UPDATE pending_questions SET status=\'superseded\',answered_at=? WHERE task_id=? AND status=\'open\'", (crate::now(),task))?;
    settle_recovery_tx(db, task, TaskState::Planning)?;
    if let Some(event) = cap {
        event_tx(
            db,
            task,
            "AUTOMATIC_CAP_RENEWED",
            json!({"stop_event":event}),
        )?;
    }
    Ok(())
}
/// Pending captures survive restart; settled assignments are never cancelled twice.
pub fn recovery_cancellations_tx(
    db: &Transaction<'_>,
    task: &str,
) -> CoreResult<(i64, Vec<String>)> {
    let after: i64 = db.query_row(
        "SELECT coalesce((SELECT json_extract(payload_json,'$.through') FROM runtime_events
        WHERE task_id=? AND type='LIVE_CANCELLATIONS_SETTLED' ORDER BY id DESC LIMIT 1),0)",
        [task],
        |r| r.get(0),
    )?;
    let rows=db.prepare("SELECT id,payload_json FROM runtime_events WHERE task_id=? AND type='LIVE_ASSIGNMENTS_CANCELLED' AND id>? ORDER BY id")?
        .query_map((task,after),|r|Ok((r.get::<_,i64>(0)?,r.get::<_,String>(1)?)))?.collect::<Result<Vec<_>,_>>()?;
    let mut through = after;
    let mut refs = BTreeSet::new();
    for (id, payload) in rows {
        through = id;
        let v: Value = serde_json::from_str(&payload)?;
        for r in v["assignment_refs"]
            .as_array()
            .ok_or(CoreError::Refused("invalid_cancellation_capture"))?
        {
            refs.insert(
                r.as_str()
                    .ok_or(CoreError::Refused("invalid_cancellation_capture"))?
                    .to_owned(),
            );
        }
    }
    let unrecorded=db.prepare("SELECT n.assignment_ref FROM runtime_nodes n WHERE n.task_id=? AND n.status='cancelled'
        AND n.assignment_ref IS NOT NULL AND NOT EXISTS(SELECT 1 FROM task_events e WHERE e.task_id=n.task_id
            AND e.assignment_ref=n.assignment_ref AND e.event_type='assignment_cancelled') ORDER BY n.revision,n.node_id")?
        .query_map([task],|r|r.get::<_,String>(0))?.collect::<Result<Vec<_>,_>>()?;
    let unrecorded = unrecorded
        .into_iter()
        .filter(|r| !refs.contains(r))
        .collect::<Vec<_>>();
    if !unrecorded.is_empty() {
        through = event_tx(
            db,
            task,
            "LIVE_ASSIGNMENTS_CANCELLED",
            json!({"assignment_refs":unrecorded,"reason":"unrecorded"}),
        )?;
        refs.extend(unrecorded);
    }
    Ok((through, refs.into_iter().collect()))
}
/// Effects have already been reconciled outside SQLite. Released reservations are
/// evidence of confirmed absence; unknown/alive retains the capture and its scope.
pub fn settle_recovery_tx(db: &Transaction<'_>, task: &str, target: TaskState) -> CoreResult<()> {
    if task_tx(db, task)?.0 != TaskState::Recovering
        || !super::allowed(TaskState::Recovering, target)
    {
        return refuse("recovery_not_expected");
    }
    let (through, refs) = recovery_cancellations_tx(db, task)?;
    for assignment in &refs {
        let unconfirmed:bool=db.query_row("SELECT EXISTS(SELECT 1 FROM delegation_provisioning p
            WHERE p.task_id=? AND p.idempotency_key=? AND (NOT EXISTS(SELECT 1 FROM capacity_reservations r WHERE r.attempt_id=p.attempt_id)
            OR EXISTS(SELECT 1 FROM capacity_reservations r WHERE r.attempt_id=p.attempt_id AND r.state!='released')))",
            (task,assignment),|r|r.get(0))?;
        if unconfirmed {
            return refuse("lost_worker_termination_unconfirmed");
        }
        let mut channels = db.prepare(
            "SELECT json_extract(payload_json,'$.worker_channel') FROM runtime_events
            WHERE task_id=? AND type='WORKER_STOPPED_BY_COORDINATOR'
              AND json_extract(payload_json,'$.assignment_ref')=?",
        )?;
        for channel in channels.query_map((task, assignment), |r| r.get::<_, String>(0))? {
            if !coordinator_stop_commands_settled(db, task, &channel?)? {
                return refuse("lost_worker_action_outcome_unknown");
            }
        }
        revoke_tx(db, task, Some(assignment))?;
        db.execute("INSERT OR IGNORE INTO task_events(task_id,event_type,assignment_ref,dedup_key,payload_json,origin,created_at)
            VALUES (?,'assignment_cancelled',?,?,'{}','runtime',?)",(task,assignment,format!("recovery:{assignment}"),crate::now()))?;
    }
    if through > 0 {
        event_tx(
            db,
            task,
            "LIVE_CANCELLATIONS_SETTLED",
            json!({"through":through,"assignment_refs":refs}),
        )?;
    }
    state_tx(db, task, target, None)
}
/// Model proposals are channel-authorized before calling. This changes the plan,
/// never filesystem access. Python: orchestration/policy.py:178-222.
pub fn propose_replan_tx(
    db: &Transaction<'_>,
    task: &str,
    actor: &str,
    key: &str,
    operation: &str,
    proposal: &Value,
) -> CoreResult<Value> {
    if !["replan_request", "scope_request", "escalation_request"].contains(&operation) {
        return refuse("invalid_replan_operation");
    }
    request_tx(db, task, actor, key, operation, proposal, || {
        let (state, revision) = task_tx(db, task)?;
        if state.terminal() || state == TaskState::Paused {
            return refuse("task_not_resumable");
        }
        let consultation_identity = if operation == "escalation_request" {
            Some(super::plan::validate_consultation_request(
                db, task, revision, proposal,
            )?)
        } else {
            None
        };
        if super::automatic::held(db, task)? {
            return refuse("automatic_continuation_pending");
        }
        // A coordinator may submit a fresh replan directly after each accepted
        // plan, bypassing `return_to_coordinator_tx`'s return budget. Keep one
        // unresolved handoff from becoming unbounded revision churn. Only a
        // real result/check for the handoff node, owner input or a new binding
        // can advance this narrow budget.
        let mut replan_limit = None;
        if operation == "replan_request" {
            if state == TaskState::Planning {
                let latest_replan: i64 = db.query_row(
                    "SELECT coalesce(max(id),0) FROM runtime_events WHERE task_id=? AND type='REPLAN_REQUEST_ACCEPTED'",
                    [task], |r| r.get(0),
                )?;
                let latest_plan_or_owner: i64 = db.query_row(
                    "SELECT coalesce(max(id),0) FROM runtime_events WHERE task_id=?
                     AND type IN ('PLAN_ACCEPTED','USER_ANSWER_RECEIVED','WORKER_USER_ANSWER_RECEIVED','USER_STEERING','TASK_REOPENED')",
                    [task], |r| r.get(0),
                )?;
                let latest_continuation: i64 = db.query_row(
                    "SELECT coalesce(max(id),0) FROM runtime_events WHERE task_id=? AND type='NATIVE_COORDINATOR_CONTINUED'",
                    [task], |r| r.get(0),
                )?;
                // Only a confirmed runtime continuation makes the next request
                // redundant. Legacy/core fixtures may record accepted replans
                // directly while exercising the handoff budget; those remain
                // eligible and are bounded by replan_forward_progress below.
                if latest_replan > latest_plan_or_owner && latest_continuation > latest_replan {
                    return refuse("replan_already_pending");
                }
            }
            if let Some((_, _, forward_progress)) = replan_forward_progress(db, task)? {
                // A channel-verified, different recovery diagnosis is a new
                // planning input, not completion credit or an owner answer.
                let planning_input: i64 = db.query_row(
                "SELECT coalesce(max(e.id),0) FROM runtime_events e WHERE e.task_id=?
             AND (e.type IN ('USER_ANSWER_RECEIVED','WORKER_USER_ANSWER_RECEIVED','USER_STEERING','TASK_REOPENED')
               OR (e.type='OWNER_TASK_RESUMED' AND json_extract(e.payload_json,'$.runtime_pause') IS NOT NULL)
               OR (e.type='AUTOMATIC_RESUMED'
                 AND json_type(e.payload_json,'$.evidence.recovery_diagnosis')='object'
                 AND json_type(e.payload_json,'$.evidence.consultation_guidance')='text'))",
                    [task],
                    |r| r.get(0),
                )?;
                let repeats = replan_handoff_count(db, task, planning_input)?;
                if !forward_progress && repeats >= 3 {
                    replan_limit = Some(repeats + 1);
                }
            }
        }
        if operation == "scope_request" {
            let paths = proposal["scope"]
                .as_array()
                .ok_or(CoreError::Refused("invalid_scope"))?;
            if paths.is_empty()
                || paths.iter().any(|p| {
                    p.as_str().is_none_or(|s| {
                        s.is_empty()
                            || s.chars().count() > 512
                            || s.starts_with('/')
                            || s.contains(['\\', '\0'])
                            // Cortex private state and Git control paths may be named; each
                            // write there is still decided by the runtime.
                            || s.split('/').any(|s| s == "..")
                    })
                })
            {
                return refuse("invalid_scope");
            }
            // The owner's write denials in force (lifted ones excluded).
            let denials = super::steering::denials(db, task)?;
            if paths.iter().any(|p| {
                denials
                    .iter()
                    .any(|d| crate::scheduler::policy::overlaps(p.as_str().unwrap(), d))
            }) {
                return refuse("scope_conflicts_with_user_policy");
            }
        }
        let consulted = consultation_identity.is_some();
        let checkpoint = if matches!(state, TaskState::Executing | TaskState::Reviewing) {
            waits::dependency::parallel_worker_checkpoint(
                db, task, revision, actor, operation, proposal,
            )?
        } else {
            None
        };
        let receipt = if let Some(mut receipt) = checkpoint {
            if receipt["decision"] == "dependency_handoff" {
                return Ok(receipt);
            }
            if let Some(observed) = replan_limit {
                // The guard owns this turn, but it must not enter Recovering
                // while unrelated workers still have live result channels.
                receipt["accepted"] = json!(false);
                receipt["decision"] = json!(super::automatic::TECHNICAL_CONSULTATION);
                receipt["message"] = json!("End this turn. Cortex will review the repeated handoff after independent work settles.");
                event_tx(
                    db,
                    task,
                    "DEFERRED_REPLAN_LIMIT",
                    json!({
                        "revision":revision,"observed":observed,"decision":receipt
                    }),
                )?;
                return Ok(receipt);
            }
            receipt
        } else {
            // A worker requesting its own handoff ends its turn. A planning
            // request cannot stand in for stopping any other live assignment.
            if db.query_row(
                "SELECT EXISTS(SELECT 1 FROM runtime_nodes n
                 WHERE n.task_id=?1 AND n.revision=?2 AND n.status='running'
                   AND NOT EXISTS(SELECT 1 FROM trusted_channels c
                     WHERE c.task_id=n.task_id AND c.channel_id=?3 AND c.role='worker'
                       AND c.assignment_id=n.assignment_ref AND c.revoked_at IS NULL))",
                (task, revision, actor),
                |r| r.get::<_, bool>(0),
            )? {
                return refuse("active_plan_node_already_claimed");
            }
            if matches!(state, TaskState::Executing | TaskState::Reviewing)
                && super::stall::obstacle_pending(db, task)?
            {
                return refuse("owner_question_required");
            }
            if let Some(observed) = replan_limit {
                return super::automatic::replan_limit_question_tx(db, task, revision, observed);
            }
            begin_replan_tx(db, task)?;
            json!({"accepted":true,"state":"RECOVERING","decision":if consulted{"senior_consultation"}else{"replan"},"scope_granted":false})
        };
        let mut recorded = json!({"operation":operation,"proposal":proposal,"revision":revision,"decision":receipt});
        if operation == "replan_request" {
            if let Some((handoff_id, node, forward_progress)) = replan_forward_progress(db, task)? {
                recorded["handoff_id"] = json!(handoff_id);
                recorded["handoff_node"] = json!(node);
                recorded["forward_progress"] = json!(forward_progress);
            }
        }
        if let Some(identity) = consultation_identity {
            recorded["consultation_identity"] = identity;
        }
        event_tx(db, task, "REPLAN_REQUEST_ACCEPTED", recorded)?;
        Ok(receipt)
    })
}

fn begin_replan_tx(db: &Transaction<'_>, task: &str) -> CoreResult<()> {
    waits::cancel_tx(db, task, None, "replanning", "cancelled")?;
    cancel_nodes_tx(db, task, CancellationCause::Replanning)?;
    revoke_tx(db, task, None)?;
    state_tx(db, task, TaskState::Recovering, None)
}

/// Finish the accepted handoff once independent work has drained. The original
/// request event remains the sole source of any validated consultation.
pub fn resume_deferred_replan_tx(db: &Transaction<'_>, task: &str) -> CoreResult<bool> {
    let (state, revision) = task_tx(db, task)?;
    if !matches!(state, TaskState::Executing | TaskState::Reviewing) {
        return Ok(false);
    }
    let parked = waits::dependency::parked_waits(db, task, revision)?;
    if !parked.iter().any(|w| w["decision"] == "deferred_replan") {
        return Ok(false);
    }
    let Some(dependencies) = waits::dependency::settled_handoff(db, task, revision, &parked)?
    else {
        return Ok(false);
    };
    let mut sources = Vec::new();
    let mut limit = None;
    for wait in &parked {
        if wait["decision"] != "deferred_replan" {
            continue;
        }
        let (source,observed) = db.query_row(
            "SELECT id,json_extract(payload_json,'$.observed') FROM runtime_events WHERE task_id=?
           AND type IN ('REPLAN_REQUEST_ACCEPTED','DEFERRED_REPLAN_LIMIT')
           AND json_extract(payload_json,'$.revision')=?
           AND json_extract(payload_json,'$.decision.wait_id')=? ORDER BY id DESC LIMIT 1",
            (task, revision, waits::field(wait, "wait_id")?),
            |r| Ok((r.get::<_,i64>(0)?,r.get::<_,Option<i64>>(1)?)),
        ).optional()?.ok_or(CoreError::Refused("invalid_worker_wait"))?;
        sources.push(source);
        limit = limit.max(observed);
    }
    if let Some(observed) = limit {
        super::automatic::replan_limit_question_tx(db, task, revision, observed)?;
    } else {
        begin_replan_tx(db, task)?;
    }
    event_tx(
        db,
        task,
        "DEFERRED_REPLAN_STARTED",
        json!({"revision":revision,"request_events":sources,"dependencies":dependencies}),
    )?;
    Ok(true)
}

/// Count unresolved failed-handoff identities in the current owner-input
/// window. Older accepted replan events did not retain `handoff_id`; recover
/// those only when a preceding failed handoff can be identified. Modern
/// replans without a failed handoff are not charged to this guard.
fn replan_handoff_count(db: &Connection, task: &str, after: i64) -> CoreResult<i64> {
    let mut latest: HashMap<String, bool> = HashMap::new();
    let failed_assignments: HashSet<String> = {
        let mut stmt = db.prepare(
            "SELECT assignment_ref FROM runtime_nodes WHERE task_id=?
             AND status='failed' AND assignment_ref IS NOT NULL",
        )?;
        let rows = stmt.query_map([task], |row| row.get(0))?;
        rows.collect::<rusqlite::Result<HashSet<_>>>()?
    };
    let returns: Vec<(i64, Option<String>)> = {
        let mut stmt = db.prepare(
            "SELECT id,json_extract(payload_json,'$.handoff.assignment_ref')
             FROM runtime_events WHERE task_id=? AND type='RETURNED_TO_COORDINATOR'
             ORDER BY id",
        )?;
        let rows = stmt.query_map([task], |row| Ok((row.get(0)?, row.get(1)?)))?;
        rows.collect::<rusqlite::Result<_>>()?
    };
    let mut stmt = db.prepare(
        "SELECT id,payload_json FROM runtime_events WHERE task_id=?
         AND type='REPLAN_REQUEST_ACCEPTED' AND id>? ORDER BY id",
    )?;
    let events = stmt.query_map((task, after), |row| {
        Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
    })?;
    for event in events {
        let (event_id, raw) = event?;
        let payload: Value = serde_json::from_str(&raw).unwrap_or(Value::Null);
        if payload["operation"] != "replan_request" {
            continue;
        }
        let identity = if let Some(handoff) = payload["handoff_id"].as_i64() {
            Some(format!("handoff:{handoff}"))
        } else {
            // The newest preceding return is authoritative. Do not walk back
            // to an older failed handoff across a newer nonfailed return.
            let index = returns.partition_point(|(return_id, _)| *return_id < event_id);
            index.checked_sub(1).and_then(|i| {
                let (return_id, assignment) = &returns[i];
                assignment
                    .as_deref()
                    .filter(|a| failed_assignments.contains(*a))?;
                Some(format!("handoff:{return_id}"))
            })
        };
        if let Some(identity) = identity {
            latest.insert(
                identity,
                payload["forward_progress"].as_bool().unwrap_or(false),
            );
        }
    }
    Ok(latest.values().filter(|progress| !**progress).count() as i64)
}

/// Whether the latest coordinator handoff has made forward progress on the
/// blocked node. A completed/check-passed event for another node does not reset
/// this narrow budget; a real result for the blocked node does.
fn replan_forward_progress(db: &Connection, task: &str) -> CoreResult<Option<(i64, String, bool)>> {
    let handoff: Option<(i64, Option<String>)> = db
        .query_row(
            "SELECT e.id,json_extract(e.payload_json,'$.handoff.assignment_ref')
             FROM runtime_events e WHERE e.task_id=? AND e.type='RETURNED_TO_COORDINATOR'
             ORDER BY e.id DESC LIMIT 1",
            [task],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let Some((handoff_id, Some(assignment))) = handoff else {
        return Ok(None);
    };
    let node: Option<(String, String)> = db
        .query_row(
            "SELECT node_id,status FROM runtime_nodes WHERE task_id=? AND assignment_ref=?",
            (task, assignment),
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let Some((node, status)) = node else {
        return Ok(None);
    };
    // Only an actually failed node is an eligible handoff. A cancelled or merely
    // assigned node is not evidence that a repeated replan made no progress.
    if status != "failed" {
        return Ok(None);
    }
    Ok(Some((
        handoff_id,
        node.clone(),
        db.query_row(
            "SELECT EXISTS(SELECT 1 FROM runtime_events WHERE task_id=? AND type='TASK_PROGRESS'
           AND id>? AND json_extract(payload_json,'$.node')=?)",
            (task, handoff_id, node),
            |r| r.get(0),
        )?,
    )))
}

/// Bounds per plan/user guidance and across plans. A new plan alone cannot reset
/// the autonomous budget (state.py:2152-2192).
pub fn return_to_coordinator_tx(
    db: &Transaction<'_>,
    task: &str,
    reason: &str,
) -> CoreResult<bool> {
    return_to_coordinator_for_tx(db, task, reason, None, Value::Null)
}

/// [`return_to_coordinator_tx`] for one named execution node: the handoff describes
/// that node (not the newest failed one) and `extra` fields join the recorded
/// `RETURNED_TO_COORDINATOR` payload, so the replanning coordinator sees why.
pub fn return_to_coordinator_for_tx(
    db: &Transaction<'_>,
    task: &str,
    reason: &str,
    node: Option<&str>,
    extra: Value,
) -> CoreResult<bool> {
    // The node identifies the cause, never a partial recovery scope. A named
    // worker failure waits for its siblings before spending a return slot.
    if let Some(id) = node {
        let (state, revision) = task_tx(db, task)?;
        if state != TaskState::Executing
            || !db.query_row(
                "SELECT EXISTS(SELECT 1 FROM runtime_nodes WHERE task_id=? AND revision=?
                 AND node_id=? AND stage='execution' AND status='failed')",
                (task, revision, id),
                |r| r.get::<_, bool>(0),
            )?
            || !super::stall::handoff_ready(db, task, revision, &BTreeSet::from([id.to_owned()]))?
        {
            return Ok(false);
        }
    }
    coordinator_return_tx(db, task, reason, node, extra, None)
}

pub(super) fn return_after_verified_delivery_tx(
    db: &Transaction<'_>,
    task: &str,
    delivery: super::review::VerifiedDelivery,
) -> CoreResult<bool> {
    coordinator_return_tx(db, task, "goal_not_met", None, Value::Null, Some(delivery))
}

/// Only after dependency::settled_handoff has validated every current root
/// and all independent work in the same writer transaction.
pub(super) fn return_dependencies_tx(
    db: &Transaction<'_>,
    task: &str,
    dependencies: &[Value],
) -> CoreResult<bool> {
    let first = dependencies
        .first()
        .ok_or(CoreError::Refused("invalid_worker_wait"))?;
    let node = first["node"]
        .as_str()
        .ok_or(CoreError::Refused("invalid_worker_wait"))?;
    coordinator_return_tx(
        db,
        task,
        waits::dependency::REPLAN_REASON,
        Some(node),
        json!({"dependency":first,"dependencies":dependencies}),
        None,
    )
}

fn coordinator_return_tx(
    db: &Transaction<'_>,
    task: &str,
    reason: &str,
    node: Option<&str>,
    extra: Value,
    delivery: Option<super::review::VerifiedDelivery>,
) -> CoreResult<bool> {
    let (state, revision) = task_tx(db, task)?;
    if state.terminal() || state == TaskState::Paused {
        return refuse("task_not_resumable");
    }
    // An owner interruption is not an autonomous repair. Deliver its exact
    // ending once even if earlier repairs exhausted the automatic budget.
    let paused = reason == "owner_paused"
        && extra["worker_ending"]["failure_class"] == "owner_paused"
        && extra["worker_ending"]["attempt_id"].is_string();
    if paused && db.query_row(
        "SELECT EXISTS(SELECT 1 FROM runtime_events WHERE task_id=? AND type='RETURNED_TO_COORDINATOR'
         AND json_extract(payload_json,'$.worker_ending.attempt_id')=?)",
        (task, extra["worker_ending"]["attempt_id"].as_str()), |r| r.get::<_, bool>(0),
    )? {
        return Ok(false);
    }
    let returned:i64=db.query_row("SELECT count(*) FROM runtime_events WHERE task_id=? AND type='RETURNED_TO_COORDINATOR'
        AND json_extract(payload_json,'$.worker_ending.failure_class') IS NOT 'owner_paused'
        AND id>coalesce((SELECT max(e.id) FROM runtime_events e WHERE e.task_id=? AND (e.type IN ('PLAN_ACCEPTED','USER_ANSWER_RECEIVED','USER_STEERING')
            OR (e.type='OWNER_TASK_RESUMED' AND json_extract(e.payload_json,'$.runtime_pause') IS NOT NULL))),0)",
        (task,task),|r|r.get(0))?;
    // Review grants at most one separate progress handoff per owner window.
    // Keep every ordinary slot available and charge both paths to the plan cap.
    let autonomous:i64=db.query_row("SELECT count(*) FROM runtime_events WHERE task_id=? AND type='RETURNED_TO_COORDINATOR'
        AND json_extract(payload_json,'$.worker_ending.failure_class') IS NOT 'owner_paused'
        AND json_type(payload_json,'$.verified_delivery') IS NOT 'object'
        AND id>coalesce((SELECT max(e.id) FROM runtime_events e WHERE e.task_id=? AND (e.type IN ('USER_STEERING','USER_ANSWER_RECEIVED','WORKER_USER_ANSWER_RECEIVED')
            OR (e.type='OWNER_TASK_RESUMED' AND json_extract(e.payload_json,'$.runtime_pause') IS NOT NULL))),0)",
        (task,task),|r|r.get(0))?;
    if !paused && (returned >= MAX_COORDINATOR_RETURNS as i64
        || (delivery.is_none() && autonomous >= MAX_AUTONOMOUS_COORDINATOR_RETURNS as i64))
    {
        // A refusal is not an ordinary failure that can take another
        // automatic strategy or model rung when the handoff budget is spent.
        if reason == "worker_refusal" {
            waits::cancel_tx(db, task, None, reason, "cancelled")?;
            cancel_nodes_tx(db, task, CancellationCause::TaskCancelled(reason.to_owned()))?;
            revoke_tx(db, task, None)?;
            state_tx(db, task, TaskState::Failed, Some(reason))?;
            return Ok(true);
        }
        return Ok(false);
    }
    // Preserve the failed specialist's handoff at the routing boundary.  The
    // coordinator must receive more than the generic `worker_failed` reason:
    // role, objective, last report and the worker's exact blocker are already
    // durable facts on the node and let it choose a repair, consultation, or
    // owner question without blindly dispatching the same specialist again.
    let assignment = extra["worker_ending"]["assignment_ref"].as_str();
    let stage = if assignment.is_some() && state == TaskState::Reviewing {
        "review"
    } else {
        "execution"
    };
    let handoff: Option<Value> = db
        .query_row(
            "SELECT role,objective,assignment_ref,result_json,status
             FROM runtime_nodes
             WHERE task_id=? AND revision=? AND stage=?4 AND (?3 IS NULL OR node_id=?3)
               AND (?5 IS NULL OR assignment_ref=?5)
             ORDER BY CASE status WHEN 'failed' THEN 0 WHEN 'cancelled' THEN 1 ELSE 2 END,
                      rowid DESC LIMIT 1",
            rusqlite::params![task, revision, node, stage, assignment],
            |r| {
                let role: String = r.get(0)?;
                let objective: String = r.get(1)?;
                let assignment: Option<String> = r.get(2)?;
                let raw: Option<String> = r.get(3)?;
                let status: String = r.get(4)?;
                let result: Value = raw
                    .as_deref()
                    .and_then(|s| serde_json::from_str(s).ok())
                    .unwrap_or(Value::Null);
                Ok(json!({
                    "role": role,
                    "objective": objective,
                    "assignment_ref": assignment,
                    "status": status,
                    "report_ref": result["report_ref"],
                    "summary": result["summary"],
                    "blocker": result.get("blocker").cloned()
                        .or_else(|| result.get("error").cloned())
                        .or_else(|| result.get("reason").cloned()),
                }))
            },
        )
        .optional()?;
    let mut payload = json!({"reason":reason});
    if let Some(handoff) = handoff {
        payload["handoff"] = handoff;
    }
    if let Some(node) = node {
        payload["handoff"]["node"] = json!(node);
    }
    if let Value::Object(extra) = extra {
        for (key, value) in extra {
            if key == "verified_delivery" {
                return refuse("reserved_coordinator_return_field");
            }
            payload[key] = value;
        }
    }
    if let Some(delivery) = delivery {
        payload["verified_delivery"] = delivery.into_value();
    }
    event_tx(db, task, "RETURNED_TO_COORDINATOR", payload)?;
    waits::cancel_tx(db, task, None, "returned_to_coordinator", "cancelled")?;
    cancel_nodes_tx(db, task, CancellationCause::ReturnedToCoordinator)?;
    revoke_tx(db, task, None)?;
    state_tx(db, task, TaskState::Recovering, None)?;
    Ok(true)
}

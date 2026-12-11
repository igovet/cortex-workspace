//! Assignment checkout obstacles are decided by the runtime.
//!
//! A copy whose transfer conflicts or cannot apply is kept separately, untouched, and the
//! task continues in the project folder; the required checks catch anything missing
//! ([`decide_tx`]). Only the exact keep-both pair of an ignored output, which the runtime
//! proves, is confirmed in a scoped turn of the task coordinator. The owner is never asked
//! what to do with a worktree, copy or transfer.
use super::*;

/// Event recording a checkout disposition the runtime decided itself, with its reason.
pub(crate) const RUNTIME_DECIDED: &str = "CHECKOUT_DISPOSITION_DECIDED_BY_RUNTIME";
/// `ASSIGNMENT_WORKTREE_RETIRED` reason of a copy the runtime kept separately.
pub(crate) const RUNTIME_RETAINED: &str = "runtime_retained_checkout";
const RUNTIME_PRESERVED: &str = "runtime_preserved";

const REQUESTED: &str = "ASSIGNMENT_WORKTREE_CONSULTATION_REQUESTED";
const STARTED: &str = "ASSIGNMENT_WORKTREE_CONSULTATION_STARTED";
const SETTLED: &str = "ASSIGNMENT_WORKTREE_CONSULTATION_SETTLED";
const AUTOMATIC: &str = "ASSIGNMENT_WORKTREE_IGNORED_OUTPUT_KEEP_BOTH_AUTO";

#[derive(Deserialize, Serialize, PartialEq, Eq)]
struct Subject {
    assignment_ref: String,
    checkout_id: String,
    current_revision: i64,
    current_plan_event: i64,
    blocker_event: i64,
    path: String,
    pair: Value,
    reason: String,
    required: bool,
    #[serde(default)]
    optional_custody: Option<Value>,
    retained_inputs: Value,
}

fn subject(
    db: &Connection,
    task: &str,
    assignment: &str,
    reason: &str,
) -> CoreResult<Option<Subject>> {
    let Some(retained) = observed(db, task, assignment)? else {
        return Ok(None);
    };
    let required = required_on(db, task, Some(assignment))?;
    let (blocker_event, facts) = refusal_evidence(db, task, &retained.binding, reason, i64::MAX)?
        .unwrap_or((0, Value::Null));
    let path = facts["path"].as_str().unwrap_or_default();
    let pair = &facts["keep_both"];
    let pair = if required && exact_pair(db, task, &retained, path, pair)? {
        pair.clone()
    } else {
        Value::Null
    };
    let optional_custody = if !required {
        optional_custody(db, task, &retained, reason)?
    } else {
        None
    };
    let binding = retained.binding;
    Ok(Some(Subject {
        assignment_ref: binding.assignment_ref,
        checkout_id: binding.checkout_id,
        current_revision: binding.current_revision,
        current_plan_event: binding.current_plan_event,
        blocker_event,
        path: path.to_owned(),
        pair,
        required,
        optional_custody,
        reason: reason.to_owned(),
        retained_inputs: json!({"source_head":binding.source_head,"plan_digest":binding.plan_digest,
                              "witness_digest":binding.witness_digest,"blocker":facts}),
    }))
}

fn optional_custody(
    db: &Connection,
    task: &str,
    retained: &Retained,
    reason: &str,
) -> CoreResult<Option<Value>> {
    if !matches!(
        reason,
        "assignment_worktree_unintegrated" | "assignment_worktree_cancelled_changes"
    ) {
        return Ok(None);
    }
    let assignment = &retained.binding.assignment_ref;
    let input: Option<(String, String)> = db.query_row(&format!(
        "SELECT w.plan_json,n.scope_json FROM assignment_worktrees w
         JOIN runtime_nodes n ON n.task_id=w.task_id AND n.revision=w.revision
            AND n.node_id=w.node_id AND {}
         WHERE w.task_id=?1 AND w.assignment_ref=?2 AND w.state='bound'
            AND n.stage='execution' AND n.status='cancelled' AND n.result_json IS NULL
            AND NOT EXISTS(SELECT 1 FROM pending_questions q JOIN runtime_events e ON e.task_id=q.task_id
              AND e.actor='runtime' AND e.type='USER_QUESTION_REQUESTED'
              AND json_extract(e.payload_json,'$.question_id')=q.id
              WHERE q.task_id=w.task_id AND q.assignment_ref=w.assignment_ref AND q.status='open'
                AND json_extract(e.payload_json,'$.required_retry')=1)
            AND NOT EXISTS(SELECT 1 FROM delegation_provisioning p JOIN runtime_events started
              ON started.task_id=p.task_id AND started.type='NATIVE_COMMAND_STARTED'
              AND json_extract(started.payload_json,'$.channel_id')=p.channel_id
              WHERE p.task_id=w.task_id AND p.idempotency_key=w.assignment_ref
                AND NOT EXISTS(SELECT 1 FROM runtime_events done WHERE done.task_id=started.task_id
                  AND done.actor='runtime' AND done.id>started.id
                  AND done.type IN ('NATIVE_COMMAND_FINISHED','NATIVE_COMMAND_RECOVERED')
                  AND coalesce(json_extract(done.payload_json,'$.receipt.tool_call_ref'),
                    json_extract(done.payload_json,'$.ref'))=json_extract(started.payload_json,'$.ref')))",
        super::super::recovery::MATCH_NODE),
        (task,assignment), |row|Ok((row.get(0)?,row.get(1)?)),
    ).optional()?;
    let Some((source, scope)) = input else {
        return Ok(None);
    };
    let source: Worktree = serde_json::from_str(&source)?;
    let Some(baseline) = source.ordinary_baseline.as_ref() else {
        return Ok(None);
    };
    let scope = policy::effective_scope_tx(db, task, Some(assignment), &scope)?;
    let delta = match super::super::baseline_delta(db, task, &source, &scope, baseline) {
        Ok(delta) => delta,
        Err(CoreError::Refused(_)) => return Ok(None),
        Err(error) => return Err(error),
    };
    Ok(Some(
        json!({"ordinary":true,"changed_path_count":delta.len(),
        "changed_paths":delta.keys().take(16).collect::<Vec<_>>(),
        "delta_sha256":crate::digest(&serde_json::to_vec(&delta)?)}),
    ))
}

fn exact_pair(
    db: &Connection,
    task: &str,
    retained: &Retained,
    path: &str,
    pair: &Value,
) -> CoreResult<bool> {
    if path.is_empty() || !pair.is_object() || pair["source"] == pair["target"] {
        return Ok(false);
    }
    let project: String =
        db.query_row("SELECT project_root FROM tasks WHERE id=?", [task], |row| {
            row.get(0)
        })?;
    let root = if pair["target_root_sha256"] == crate::digest(project.as_bytes()) {
        project
    } else {
        policy::root_tx(db, task)?
    };
    if pair["target_root_sha256"] != crate::digest(root.as_bytes()) {
        return Ok(false);
    }
    let matches = |root: &Path, version: &Value| {
        ordinary::ignored_version(root, path)
            .ok()
            .flatten()
            .is_some_and(|observed| json!(observed) == *version)
    };
    Ok(matches(&retained.path, &pair["source"]) && matches(Path::new(&root), &pair["target"]))
}

impl Subject {
    fn action(&self) -> &'static str {
        if self.pair.is_object() {
            "keep_both"
        } else if self.optional_custody.is_some() {
            "preserve_separate"
        } else {
            "ask_owner"
        }
    }
    fn fingerprint(&self) -> CoreResult<String> {
        // Runtime event identities and owner epochs do not make identical bytes new evidence.
        let mut basis = json!([
            self.assignment_ref,
            self.checkout_id,
            self.current_revision,
            self.current_plan_event,
            self.path,
            self.required,
            self.reason,
            self.retained_inputs,
            self.pair
        ]);
        if let Some(custody) = &self.optional_custody {
            basis
                .as_array_mut()
                .expect("checkout basis array")
                .push(custody.clone());
        }
        Ok(crate::digest(&serde_json::to_vec(&basis)?))
    }
}

fn previous(db: &Connection, task: &str, basis: &str) -> CoreResult<Option<(i64, bool)>> {
    Ok(db.query_row(
        "SELECT e.id,EXISTS(SELECT 1 FROM runtime_events done WHERE done.task_id=e.task_id
             AND done.actor='runtime' AND done.type=?1 AND json_extract(done.payload_json,'$.request_event')=e.id
             AND json_extract(done.payload_json,'$.outcome')='ask_owner'
             AND json_type(done.payload_json,'$.question_id')='text')
         FROM runtime_events e WHERE e.task_id=?2 AND e.actor='runtime' AND e.type=?3
          AND json_extract(e.payload_json,'$.basis')=?4
          AND NOT EXISTS(SELECT 1 FROM runtime_events obsolete WHERE obsolete.task_id=e.task_id
             AND obsolete.actor='runtime' AND obsolete.type=?1
             AND json_extract(obsolete.payload_json,'$.request_event')=e.id
             AND json_extract(obsolete.payload_json,'$.outcome')='basis_changed')
          AND NOT EXISTS(SELECT 1 FROM runtime_events later WHERE later.task_id=e.task_id
             AND later.actor='runtime' AND later.type=?3 AND later.id>e.id
             AND json_extract(later.payload_json,'$.subject.assignment_ref')=
                 json_extract(e.payload_json,'$.subject.assignment_ref')
             AND json_extract(later.payload_json,'$.subject.reason')=
                 json_extract(e.payload_json,'$.subject.reason')
             AND json_extract(later.payload_json,'$.basis')<>?4)
         ORDER BY e.id DESC LIMIT 1",
        (SETTLED,task,REQUESTED,basis), |row|Ok((row.get(0)?,row.get(1)?)),
    ).optional()?)
}

pub(in super::super) fn request(
    db: &Transaction<'_>,
    task: &str,
    assignment: &str,
    reason: &str,
) -> CoreResult<bool> {
    let Some(subject) = subject(db, task, assignment, reason)? else {
        return Ok(false);
    };
    let basis = subject.fingerprint()?;
    if let Some((request, settled)) = previous(db, task, &basis)? {
        if !settled {
            return Ok(true);
        }
        let previous_owner_question: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM runtime_events settled
             JOIN pending_questions q ON q.task_id=settled.task_id
               AND q.id=json_extract(settled.payload_json,'$.question_id') AND q.status='open'
             JOIN runtime_events asked ON asked.task_id=q.task_id AND asked.type='USER_QUESTION_REQUESTED'
               AND json_extract(asked.payload_json,'$.question_id')=q.id
             JOIN task_owners current ON current.task_id=q.task_id
             WHERE settled.task_id=?1 AND settled.type=?2
               AND json_extract(settled.payload_json,'$.request_event')=?3
               AND json_extract(asked.payload_json,'$.required_retry')=0
               AND json_extract(asked.payload_json,'$.assignment_checkout_disposition.owner_epoch')<current.epoch)",
            (task, SETTLED, request), |row| row.get(0),
        )?;
        if !previous_owner_question {
            return Ok(false);
        }
    }
    event_tx(
        db,
        task,
        REQUESTED,
        json!({"subject":subject,"basis":basis}),
    )?;
    Ok(true)
}

/// Decide a checkout obstacle without the owner. The exact keep-both pair of an ignored
/// output is confirmed by the coordinator's scoped turn ([`request`]); every other
/// obstacle (a conflicting or unappliable transfer, an unintegrated or unobservable
/// change) keeps the copy separately and untouched, and the task continues.
/// Returns false, changing nothing, when the copy is not observed as settled.
pub(in super::super) fn decide_tx(
    db: &Transaction<'_>,
    task: &str,
    assignment: &str,
    reason: &str,
) -> CoreResult<bool> {
    let Some(subject) = subject(db, task, assignment, reason)? else {
        return Ok(false);
    };
    if subject.action() == "keep_both" {
        return request(db, task, assignment, reason);
    }
    runtime_preserve(db, task, &subject, None)?;
    Ok(true)
}

/// Keep the copy separately for the runtime and record why.
fn runtime_preserve(
    db: &Transaction<'_>,
    task: &str,
    subject: &Subject,
    consultation: Option<i64>,
) -> CoreResult<()> {
    let retained = observed(db, task, &subject.assignment_ref)?
        .ok_or(CoreError::Refused("assignment_worktree_disposition_stale"))?;
    let decided = event_tx(
        db,
        task,
        RUNTIME_DECIDED,
        json!({
            "assignment_ref":subject.assignment_ref,"checkout_id":subject.checkout_id,
            "revision":retained.binding.revision,"current_revision":subject.current_revision,
            "decision":"preserve_separate","blocker":subject.reason,"path":subject.path,
            "retained_path":retained.path,"consultation_event":consultation,
            "why":"The transfer of this copy could not be applied to the project folder. The runtime keeps the copy separately and untouched and continues the task in the project folder; the required checks catch anything missing.",
        }),
    )?;
    retire_preserved(
        db,
        task,
        &subject.assignment_ref,
        RUNTIME_RETAINED,
        json!({"decision_event":decided,"consultation_event":consultation,"closed_by":"runtime",
            "blocker":subject.reason}),
        true,
    )
}

/// Read only technical checkout questions that suspended the planning phase.
fn planning_cards(
    db: &Connection,
    task: &str,
) -> CoreResult<Vec<(String, String, String, String)>> {
    let mut statement = db.prepare(
        "SELECT q.id,q.assignment_ref,json_extract(e.payload_json,'$.reason'),
            json_extract(e.payload_json,'$.resume_state')
         FROM pending_questions q JOIN runtime_events e ON e.task_id=q.task_id
           AND e.actor='runtime' AND e.type='USER_QUESTION_REQUESTED'
           AND json_extract(e.payload_json,'$.question_id')=q.id
         WHERE q.task_id=? AND q.assignment_ref IS NOT NULL
           AND (q.status='open' OR (q.status='superseded' AND EXISTS(
             SELECT 1 FROM runtime_events parked WHERE parked.task_id=q.task_id
               AND parked.type='ASSIGNMENT_WORKTREE_LEGACY_QUESTION_PARKED'
               AND json_extract(parked.payload_json,'$.question_id')=q.id)
               AND NOT EXISTS(SELECT 1 FROM runtime_events replacement WHERE replacement.task_id=q.task_id
                 AND replacement.type='USER_QUESTION_REQUESTED' AND EXISTS(
                   SELECT 1 FROM json_each(replacement.payload_json,'$.supersedes') WHERE value=q.id))))
           AND q.dedup_key LIKE 'assignment-checkout-disposition:%'
           AND json_type(e.payload_json,'$.assignment_checkout_disposition')='object'
           AND (json_extract(e.payload_json,'$.required_retry')=1 OR json_extract(e.payload_json,'$.reason')
             IN ('assignment_worktree_unintegrated','assignment_worktree_cancelled_changes'))
           AND json_extract(e.payload_json,'$.node_question')=0
           AND json_extract(e.payload_json,'$.resume_state') IN ('PLANNING','RECONCILING')
         ORDER BY e.id",
    )?;
    let cards = statement
        .query_map([task], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })?
        .collect::<Result<_, _>>()?;
    Ok(cards)
}

pub(in super::super) fn planning_settlement(
    db: &Connection,
    task: &str,
) -> CoreResult<Option<String>> {
    if domain::task_tx(db, task)?.0 != crate::TaskState::WaitingUser {
        return Ok(None);
    }
    for (_, assignment, reason, _) in planning_cards(db, task)? {
        if reason == "assignment_worktree_cancelled_changes" && authorized(db, task, &assignment)? {
            return Ok(Some(assignment));
        }
    }
    Ok(None)
}

fn open_reason(db: &Connection, task: &str, assignment: &str) -> CoreResult<Option<String>> {
    Ok(db.query_row(
        "SELECT json_extract(e.payload_json,'$.reason') FROM pending_questions q JOIN runtime_events e ON e.task_id=q.task_id
          AND e.actor='runtime' AND e.type='USER_QUESTION_REQUESTED' AND json_extract(e.payload_json,'$.question_id')=q.id
         WHERE q.task_id=?1 AND q.assignment_ref=?2 AND q.status='open'
           AND json_type(e.payload_json,'$.assignment_checkout_disposition')='object'
         ORDER BY e.id DESC LIMIT 1",
        (task,assignment),|row|row.get(0),
    ).optional()?)
}

pub(in super::super) fn consider_open(
    db: &Connection,
    task: &str,
    assignment: &str,
) -> CoreResult<bool> {
    let Some(reason) = open_reason(db, task, assignment)? else {
        return Ok(false);
    };
    let Some(subject) = subject(db, task, assignment, &reason)? else {
        return Ok(false);
    };
    Ok(previous(db, task, &subject.fingerprint()?)?.is_none())
}

pub(in super::super) fn request_open(
    db: &Transaction<'_>,
    task: &str,
    assignment: &str,
) -> CoreResult<bool> {
    let Some(reason) = open_reason(db, task, assignment)? else {
        return Ok(false);
    };
    request(db, task, assignment, &reason)
}

pub(in super::super) fn authorized(
    db: &Connection,
    task: &str,
    assignment: &str,
) -> CoreResult<bool> {
    let Some(subject) = subject(
        db,
        task,
        assignment,
        "assignment_worktree_cancelled_changes",
    )?
    else {
        return Ok(false);
    };
    if subject.action() != "keep_both" {
        return Ok(false);
    }
    let Some((request, _)) = previous(db, task, &subject.fingerprint()?)? else {
        return Ok(false);
    };
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM runtime_events decision
          JOIN runtime_events proof ON proof.id=json_extract(decision.payload_json,'$.blocker_event')
             AND proof.task_id=decision.task_id AND proof.id<decision.id AND proof.actor='runtime'
             AND proof.type='ASSIGNMENT_WORKTREE_IGNORED_OUTPUT_BLOCKED'
          WHERE decision.task_id=?1 AND decision.actor='runtime' AND decision.type=?2
            AND json_extract(decision.payload_json,'$.assignment_ref')=?3
            AND json_extract(decision.payload_json,'$.checkout_id')=?4
            AND json_extract(decision.payload_json,'$.current_revision')=?5
            AND json_extract(decision.payload_json,'$.current_plan_event')=?6
            AND json_extract(decision.payload_json,'$.request_event')=?7
            AND json_extract(proof.payload_json,'$.assignment_ref')=?3
            AND json_extract(proof.payload_json,'$.path')=?8
            AND json_extract(proof.payload_json,'$.keep_both')=json(?9))",
        (
            task,
            AUTOMATIC,
            assignment,
            &subject.checkout_id,
            subject.current_revision,
            subject.current_plan_event,
            request,
            &subject.path,
            subject.pair.to_string(),
        ),
        |row| row.get(0),
    )?)
}

#[derive(Clone)]
pub struct Consultation {
    pub request: i64,
    pub key: String,
    pub action: &'static str,
    pub packet: Value,
}

fn read_request(
    db: &Connection,
    task: &str,
    request: i64,
) -> CoreResult<Option<(String, Subject)>> {
    let raw: Option<(String, String)> = db
        .query_row(
            "SELECT json_extract(payload_json,'$.basis'),json_extract(payload_json,'$.subject')
         FROM runtime_events WHERE task_id=? AND actor='runtime' AND id=? AND type=?",
            (task, request, REQUESTED),
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    raw.map(|(basis, raw)| Ok((basis, serde_json::from_str(&raw)?)))
        .transpose()
}

pub fn begin(
    db: &Transaction<'_>,
    task: &str,
    owner: &ownership::OwnerEpoch,
) -> CoreResult<Option<Consultation>> {
    ownership::check_tx(db, task, owner)?;
    if !matches!(
        domain::task_tx(db, task)?.0,
        crate::TaskState::Executing
            | crate::TaskState::Planning
            | crate::TaskState::Reconciling
            | crate::TaskState::WaitingUser
    ) {
        return Ok(None);
    }
    if domain::task_tx(db, task)?.0 == crate::TaskState::WaitingUser {
        for (_, assignment, reason, _) in planning_cards(db, task)? {
            request(db, task, &assignment, &reason)?;
        }
    }
    let legacy = db.prepare(
        "SELECT q.id,q.assignment_ref,json_extract(e.payload_json,'$.reason')
         FROM pending_questions q JOIN runtime_events e ON e.task_id=q.task_id
           AND e.type='USER_QUESTION_REQUESTED' AND json_extract(e.payload_json,'$.question_id')=q.id
         WHERE q.task_id=? AND q.status='open' AND q.assignment_ref IS NOT NULL
           AND q.dedup_key LIKE 'assignment-checkout-disposition:%'
           AND coalesce(json_extract(e.payload_json,'$.asked_by'),'runtime') IN ('runtime','system')
           AND json_type(e.payload_json,'$.assignment_checkout_disposition')='object'
         ORDER BY e.id",
    )?.query_map([task], |row| Ok((row.get::<_,String>(0)?,row.get::<_, String>(1)?,row.get::<_,String>(2)?)))?
      .collect::<Result<Vec<_>, _>>()?;
    for (question, assignment, reason) in legacy {
        if request(db, task, &assignment, &reason)?
            && db.execute(
                "UPDATE pending_questions SET status='superseded',answered_at=?
                 WHERE task_id=? AND id=? AND status='open'",
                (crate::now(), task, &question),
            )? == 1
        {
            event_tx(
                db,
                task,
                "ASSIGNMENT_WORKTREE_LEGACY_QUESTION_PARKED",
                json!({
                    "question_id":question,"assignment_ref":assignment,"reason":reason,
                }),
            )?;
        }
    }
    let request:Option<i64>=db.query_row(
        "SELECT r.id FROM runtime_events r
         LEFT JOIN runtime_events last ON last.id=(
           SELECT max(e.id) FROM runtime_events e WHERE e.task_id=r.task_id AND e.actor='runtime'
             AND e.type IN (?3,?4) AND json_extract(e.payload_json,'$.request_event')=r.id)
         WHERE r.task_id=?1 AND r.actor='runtime' AND r.type=?2
           AND (last.id IS NULL OR last.type=?3 OR
             ((json_extract(last.payload_json,'$.outcome') NOT IN ('keep_both','preserve_separate','ask_owner','basis_changed','runtime_preserved')
                OR (json_extract(last.payload_json,'$.outcome')='ask_owner'
                    AND json_type(last.payload_json,'$.question_id') IS NULL))
              AND unixepoch(last.created_at)<=unixepoch('now')-min(1800,60 << min(5,max(0,
                (SELECT count(*) FROM runtime_events e WHERE e.task_id=r.task_id AND e.actor='runtime'
                  AND e.type=?3 AND json_extract(e.payload_json,'$.request_event')=r.id)-1)))))
         ORDER BY coalesce(last.type=?3,0) DESC,r.id LIMIT 1",
        (task,REQUESTED,STARTED,SETTLED),|row|row.get(0),
    ).optional()?;
    let Some(request) = request else {
        return Ok(None);
    };
    if let Some((started, _)) = turn_state(db, task, request)?.filter(|(_, kind)| kind == STARTED) {
        let decision =
            crate::channels::technical_recovery_decision(db, task, &attempt_key(request, started))?;
        settle(
            db,
            task,
            owner,
            request,
            decision.as_deref().unwrap_or("interrupted"),
        )?;
        return Ok(None);
    }
    let Some((basis, saved)) = read_request(db, task, request)? else {
        return Ok(None);
    };
    if subject(db, task, &saved.assignment_ref, &saved.reason)?
        .map(|s| s.fingerprint())
        .transpose()?
        .as_deref()
        != Some(&basis)
    {
        settle(db, task, owner, request, "basis_changed")?;
        return Ok(None);
    }
    if saved.action() != "keep_both" {
        // Only the proven keep-both pair is the coordinator's to confirm; everything
        // else is kept separately by the runtime without a turn or an owner question.
        let settled = event_tx(
            db,
            task,
            SETTLED,
            json!({"request_event":request,"blocker_event":saved.blocker_event,
                "assignment_ref":saved.assignment_ref,"checkout_id":saved.checkout_id,
                "current_revision":saved.current_revision,"current_plan_event":saved.current_plan_event,
                "outcome":RUNTIME_PRESERVED}),
        )?;
        runtime_preserve(db, task, &saved, Some(settled))?;
        return Ok(None);
    }
    let started = event_tx(
        db,
        task,
        STARTED,
        json!({"request_event":request,"owner_epoch":owner.epoch}),
    )?;
    let (goal,node,objective):(String,String,String)=db.query_row(
        "SELECT t.goal,n.node_id,n.objective FROM runtime_tasks t
         JOIN assignment_worktrees w ON w.task_id=t.task_id AND w.assignment_ref=?2
         JOIN runtime_nodes n ON n.task_id=w.task_id AND n.revision=w.revision AND n.node_id=w.node_id
         WHERE t.task_id=?1",
        (task,&saved.assignment_ref),|row|Ok((row.get(0)?,row.get(1)?,row.get(2)?)),
    )?;
    let bounded = |text: &str| text.chars().take(1000).collect::<String>();
    let retained = observed(db, task, &saved.assignment_ref)?
        .ok_or(CoreError::Refused("assignment_worktree_disposition_stale"))?;
    Ok(Some(Consultation {
        request,
        key: attempt_key(request, started),
        action: saved.action(),
        packet: json!({"available_action":saved.action(),
            "source_checkout":retained.path,"subject":saved,"goal":bounded(&goal),"node":node,"objective":bounded(&objective)}),
    }))
}

fn attempt_key(request: i64, started: i64) -> String {
    format!("checkout:{request}:{started}")
}

fn turn_state(db: &Connection, task: &str, request: i64) -> CoreResult<Option<(i64, String)>> {
    Ok(db
        .query_row(
            "SELECT id,type
         FROM runtime_events WHERE task_id=?1 AND actor='runtime' AND type IN (?2,?3)
           AND json_extract(payload_json,'$.request_event')=?4 ORDER BY id DESC LIMIT 1",
            (task, STARTED, SETTLED, request),
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?)
}

pub fn admitted(db: &Connection, task: &str, key: &str, action: &str) -> CoreResult<bool> {
    let ids = key
        .strip_prefix("checkout:")
        .and_then(|ids| ids.split_once(':'));
    let Some((request, started)) = ids.and_then(|(request, started)| {
        Some((request.parse::<i64>().ok()?, started.parse::<i64>().ok()?))
    }) else {
        return Ok(false);
    };
    if turn_state(db, task, request)?.is_none_or(|(id, kind)| id != started || kind != STARTED) {
        return Ok(false);
    }
    let Some((basis, saved)) = read_request(db, task, request)? else {
        return Ok(false);
    };
    Ok(action == saved.action()
        && subject(db, task, &saved.assignment_ref, &saved.reason)?
            .map(|s| s.fingerprint())
            .transpose()?
            .as_deref()
            == Some(&basis))
}

pub fn settle(
    db: &Transaction<'_>,
    task: &str,
    owner: &ownership::OwnerEpoch,
    request: i64,
    outcome: &str,
) -> CoreResult<()> {
    ownership::check_tx(db, task, owner)?;
    let Some((basis, saved)) = read_request(db, task, request)? else {
        return Ok(());
    };
    let last = turn_state(db, task, request)?;
    if let Some((id, kind)) = &last {
        if kind == SETTLED {
            // A retry can discover changed inputs after its previous timeout.
            // Retire that request so it cannot starve the next one.
            let retryable = outcome == "basis_changed" && db.query_row(
                "SELECT json_extract(payload_json,'$.outcome') NOT IN
                    ('keep_both','preserve_separate','ask_owner','basis_changed','runtime_preserved')
                 FROM runtime_events WHERE id=?",
                [id], |row| row.get::<_, bool>(0),
            )?;
            if !retryable {
                return Ok(());
            }
        }
    }
    let decision = if matches!(outcome, "keep_both" | "preserve_separate" | "ask_owner") {
        match last.as_ref().filter(|(_, kind)| kind == STARTED) {
            Some((started, _)) => crate::channels::technical_recovery_decision(
                db,
                task,
                &attempt_key(request, *started),
            )?,
            None => None,
        }
    } else {
        None
    };
    let outcome = if matches!(outcome, "keep_both" | "preserve_separate" | "ask_owner")
        && decision.as_deref() != Some(outcome)
    {
        "no_decision"
    } else {
        outcome
    };
    let live = subject(db, task, &saved.assignment_ref, &saved.reason)?;
    let fresh = live
        .as_ref()
        .map(Subject::fingerprint)
        .transpose()?
        .as_deref()
        == Some(&basis);
    let authorized = fresh
        && saved.action() == "keep_both"
        && outcome == "keep_both"
        && last.as_ref().is_some_and(|(_, kind)| kind == STARTED);
    let bound = live.as_ref().filter(|_| fresh).unwrap_or(&saved);
    let mut data = json!({"request_event":request,"blocker_event":bound.blocker_event,
        "assignment_ref":bound.assignment_ref,"checkout_id":bound.checkout_id,
        "current_revision":bound.current_revision,"current_plan_event":bound.current_plan_event,
        "outcome":if fresh { outcome } else { "basis_changed" }});
    // A checkout is never the owner's question: a recorded wish to ask the owner
    // (from an earlier version of the turn) keeps the copy separately instead.
    let runtime_preserves = fresh && outcome == "ask_owner";
    if runtime_preserves {
        data["outcome"] = json!(RUNTIME_PRESERVED);
    }
    let consultation = event_tx(db, task, SETTLED, data.clone())?;
    if runtime_preserves {
        runtime_preserve(db, task, bound, Some(consultation))?;
    }
    if fresh && saved.action() == "preserve_separate" && outcome == "preserve_separate" {
        preserve_separate(db, task, bound, consultation)?;
    }
    if authorized {
        let mut approval = data;
        approval["consultation_event"] = json!(consultation);
        event_tx(db, task, AUTOMATIC, approval)?;
    }
    Ok(())
}

fn preserve_separate(
    db: &Transaction<'_>,
    task: &str,
    subject: &Subject,
    consultation: i64,
) -> CoreResult<()> {
    retire_preserved(
        db,
        task,
        &subject.assignment_ref,
        "coordinator_retained_checkout",
        json!({"consultation_event":consultation}),
        false,
    )
}

/// Close the record of a copy kept separately (folder and branch stay) and settle the
/// checkout cards bound to it. `every_card` settles any open card of the exact copy;
/// otherwise only the optional cards a coordinator's choice answers.
fn retire_preserved(
    db: &Transaction<'_>,
    task: &str,
    assignment: &str,
    reason: &str,
    evidence: Value,
    every_card: bool,
) -> CoreResult<()> {
    let retained = observed(db, task, assignment)?
        .ok_or(CoreError::Refused("assignment_worktree_disposition_stale"))?;
    let binding = retained.binding;
    let filter = if every_card {
        ""
    } else {
        "AND json_extract(e.payload_json,'$.required_retry')=0
           AND json_extract(e.payload_json,'$.reason') IN
             ('assignment_worktree_unintegrated','assignment_worktree_cancelled_changes')"
    };
    let mut statement = db.prepare(&format!(
        "SELECT q.id,json_extract(e.payload_json,'$.assignment_checkout_disposition'),
            json_extract(e.payload_json,'$.resume_state')
         FROM pending_questions q JOIN runtime_events e ON e.task_id=q.task_id
           AND e.actor='runtime' AND e.type='USER_QUESTION_REQUESTED'
           AND json_extract(e.payload_json,'$.question_id')=q.id
         WHERE q.task_id=? AND q.assignment_ref=?
           AND (q.status='open' OR (q.status='superseded' AND EXISTS(
             SELECT 1 FROM runtime_events parked WHERE parked.task_id=q.task_id
               AND parked.type='ASSIGNMENT_WORKTREE_LEGACY_QUESTION_PARKED'
               AND json_extract(parked.payload_json,'$.question_id')=q.id)))
           AND q.dedup_key LIKE 'assignment-checkout-disposition:%'
           AND json_type(e.payload_json,'$.assignment_checkout_disposition')='object'
           {filter}"
    ))?;
    let cards = statement
        .query_map((task, assignment), |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<String>>(2)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    let node: Option<String> = db
        .query_row(
            "SELECT node_id FROM assignment_worktrees WHERE task_id=? AND assignment_ref=?",
            (task, assignment),
            |row| row.get(0),
        )
        .optional()?;
    let mut record = json!({
        "node":node,
        "revision":binding.revision,"current_revision":binding.current_revision,
        "current_plan_event":binding.current_plan_event,"assignment_ref":assignment,
        "checkout_id":binding.checkout_id,"reason":reason,
        "source_head":binding.source_head,"witness_digest":binding.witness_digest,
        "retained_path":retained.path,"branch":retained.tree.branch,
    });
    for (key, value) in evidence.as_object().into_iter().flatten() {
        record[key] = value.clone();
    }
    let retired = event_tx(db, task, RETAINED, record)?;
    for (question, raw, resume) in cards {
        let mut old: Binding = serde_json::from_str(&raw)?;
        if old.owner_epoch <= binding.owner_epoch {
            old.owner_epoch = binding.owner_epoch;
        }
        if old != binding {
            continue;
        }
        db.execute(
            "UPDATE pending_questions SET status='superseded',answered_at=?
                    WHERE task_id=? AND id=? AND status='open'",
            (crate::now(), task, &question),
        )?;
        event_tx(
            db,
            task,
            "ASSIGNMENT_WORKTREE_DISPOSITION_SUPERSEDED",
            json!({
                "question_id":question,"assignment_ref":assignment,"retirement_event":retired,
                "consultation_event":evidence["consultation_event"],"reason":reason
            }),
        )?;
        if domain::task_tx(db, task)?.0 == crate::TaskState::WaitingUser {
            if let Some(resume) = resume {
                resume_after_settlement(
                    db,
                    task,
                    &question,
                    &resume,
                    json!({"retirement_event":retired}),
                )?;
            }
        }
    }
    Ok(())
}

pub fn waiting(db: &Connection, task: &str, revision: i64) -> CoreResult<Option<String>> {
    Ok(db.query_row(
        "SELECT w.assignment_ref FROM runtime_events r JOIN assignment_worktrees w
         ON w.task_id=r.task_id AND w.assignment_ref=json_extract(r.payload_json,'$.subject.assignment_ref')
          AND w.state IN ('bound','integrating')
         WHERE r.task_id=?1 AND r.type=?2 AND r.actor='runtime'
          AND json_extract(r.payload_json,'$.subject.current_revision')=?3
          AND json_extract(r.payload_json,'$.subject.current_plan_event')=(
             SELECT coalesce(max(p.id),0) FROM runtime_events p WHERE p.task_id=r.task_id
              AND p.actor='runtime' AND p.type IN ('PLAN_ACCEPTED','PLAN_AMENDED')
              AND json_extract(p.payload_json,'$.revision')=?3)
          AND NOT EXISTS(SELECT 1 FROM runtime_events s WHERE s.task_id=r.task_id AND s.actor='runtime'
            AND (s.type=?4 AND json_extract(s.payload_json,'$.request_event')=r.id
            AND json_extract(s.payload_json,'$.outcome') IN ('ask_owner','basis_changed')
            OR s.type='ASSIGNMENT_WORKTREE_RETIRED' AND json_extract(s.payload_json,'$.assignment_ref')=w.assignment_ref))
         ORDER BY r.id DESC LIMIT 1",
        (task,REQUESTED,revision,SETTLED),|row|row.get(0),
    ).optional()?)
}

pub(in super::super) fn supersede_after_transfer(
    db: &Transaction<'_>,
    task: &str,
    assignment: &str,
    transfer: i64,
) -> CoreResult<()> {
    let automatic:Option<i64>=db.query_row(
        "SELECT e.id FROM runtime_events e
         JOIN runtime_events i ON i.task_id=e.task_id AND i.id=?3 AND i.actor='runtime'
           AND i.type='ASSIGNMENT_WORKTREE_INTEGRATED'
           AND json_extract(i.payload_json,'$.checkout_id')=json_extract(e.payload_json,'$.checkout_id')
         JOIN runtime_tasks t ON t.task_id=e.task_id
         WHERE e.task_id=?1 AND e.actor='runtime' AND e.type=?4 AND e.id<i.id
           AND json_extract(e.payload_json,'$.assignment_ref')=?2
           AND json_extract(e.payload_json,'$.current_revision')=t.revision
           AND json_extract(e.payload_json,'$.current_plan_event')=(
             SELECT coalesce(max(p.id),0) FROM runtime_events p WHERE p.task_id=t.task_id
              AND p.actor='runtime' AND p.type IN ('PLAN_ACCEPTED','PLAN_AMENDED')
              AND json_extract(p.payload_json,'$.revision')=t.revision)
         ORDER BY e.id DESC LIMIT 1",
        (task,assignment,transfer,AUTOMATIC),|row|row.get(0),
    ).optional()?;
    let Some(automatic) = automatic else {
        return Ok(());
    };
    let resume = if domain::task_tx(db, task)?.0 == crate::TaskState::WaitingUser {
        planning_cards(db, task)?
            .into_iter()
            .find_map(|(question, source, reason, state)| {
                (source == assignment && reason == "assignment_worktree_cancelled_changes")
                    .then_some((question, state))
            })
    } else {
        None
    };
    let questions: Vec<String> = db
        .prepare(
            "UPDATE pending_questions SET status='superseded',answered_at=?3
         WHERE task_id=?1 AND assignment_ref=?2 AND (status='open' OR (status='superseded' AND EXISTS(
           SELECT 1 FROM runtime_events parked WHERE parked.task_id=pending_questions.task_id
             AND parked.type='ASSIGNMENT_WORKTREE_LEGACY_QUESTION_PARKED'
             AND json_extract(parked.payload_json,'$.question_id')=pending_questions.id)))
           AND dedup_key LIKE 'assignment-checkout-disposition:%'
           AND EXISTS(SELECT 1 FROM runtime_events q WHERE q.task_id=?1 AND q.type='USER_QUESTION_REQUESTED'
             AND q.actor='runtime' AND json_extract(q.payload_json,'$.question_id')=pending_questions.id
             AND json_extract(q.payload_json,'$.required_retry')=1
             AND json_extract(q.payload_json,'$.reason')='assignment_worktree_cancelled_changes')
         RETURNING id",
        )?
        .query_map((task, assignment, crate::now()), |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    for question in &questions {
        event_tx(
            db,
            task,
            "ASSIGNMENT_WORKTREE_DISPOSITION_SUPERSEDED",
            json!({
                "question_id":question,"assignment_ref":assignment,"automatic_event":automatic,"transfer_event":transfer,
                "reason":"consulted_transfer_completed"
            }),
        )?;
    }
    if let Some((question, resume)) = resume.filter(|(question, _)| questions.contains(question)) {
        resume_after_settlement(
            db,
            task,
            &question,
            &resume,
            json!({"transfer_event":transfer}),
        )?;
    }
    Ok(())
}

fn resume_after_settlement(
    db: &Transaction<'_>,
    task: &str,
    question: &str,
    resume: &str,
    mut evidence: Value,
) -> CoreResult<()> {
    // Keep the task suspended when a different task-wide owner question remains.
    let other_owner_question: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM pending_questions q
         WHERE q.task_id=? AND q.status='open' AND NOT EXISTS(
           SELECT 1 FROM runtime_events e WHERE e.task_id=q.task_id
             AND e.actor='runtime' AND e.type='USER_QUESTION_REQUESTED'
             AND json_extract(e.payload_json,'$.question_id')=q.id
             AND json_extract(e.payload_json,'$.node_question')=1))",
        [task],
        |row| row.get(0),
    )?;
    if !other_owner_question {
        evidence["question_id"] = json!(question);
        evidence["resume_state"] = json!(resume);
        event_tx(db, task, "NATIVE_COORDINATOR_RELAUNCH_REQUIRED", evidence)?;
        domain::state_tx(db, task, resume.parse().map_err(CoreError::Refused)?, None)?;
    }
    Ok(())
}

//! Runtime-owned local merge at the review → verification → planning boundary.
//! Plan outcome IDs never grant Git authority. Only the exact delivered desktop
//! handoff can be sealed, before verification starts.
use super::*;
use crate::native_sessions::NativeHost;
use cortex_core::TaskState;
use rusqlite::{Connection, Transaction};

const READY: &str = "WORKSPACE_VERIFIED_MERGE_READY";
const DONE: &str = "WORKSPACE_VERIFIED_MERGE_COMPLETED";

pub(super) fn delivered_merge(
    db: &Connection,
    task: &str,
) -> CoreResult<Option<(String, String, String, i64)>> {
    Ok(db.query_row(
                "SELECT w.project_id,e.execution_id,r.request_key,d.id
                 FROM runtime_events d JOIN runtime_requests r ON r.task_id=d.task_id
                   AND r.request_key=json_extract(d.payload_json,'$.request')
                   AND r.actor='native-desktop-finish' AND r.operation='native_desktop_finished'
                   AND json_extract(r.result_json,'$.outcome')='recorded'
                 JOIN workspace_executions e ON e.runtime_task_id=d.task_id
                 JOIN workspace_tasks w ON w.task_id=e.task_id AND w.execution_id=e.execution_id
                 JOIN runtime_tasks t ON t.task_id=d.task_id AND t.state NOT IN ('CANCELLED','PAUSED','FAILED','COMPLETED')
                 WHERE d.task_id=?1 AND d.actor='runtime' AND d.type='WORKSPACE_MERGE_HANDOFF_DELIVERED'
                   AND d.id=(SELECT max(id) FROM runtime_events WHERE task_id=?1 AND type='WORKSPACE_MERGE_HANDOFF_DELIVERED')
                   AND EXISTS (SELECT 1 FROM runtime_events s WHERE s.task_id=?1 AND s.actor='runtime'
                     AND s.type='USER_STEERING' AND s.id<d.id AND json_extract(s.payload_json,'$.request')=r.request_key)",
                [task], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?, row.get::<_, i64>(3)?)),
            ).optional()?)
}

impl NativeHost {
    pub(crate) async fn verification_merge_witness(
        &self,
        task: &str,
        owner: &OwnerEpoch,
        revision: i64,
    ) -> CoreResult<Option<Value>> {
        if self.workspace_state.is_none() {
            return Ok(None);
        }
        let (t, o) = (task.to_owned(), owner.clone());
        let row = self
            .executor
            .read(move |db| {
                cortex_core::ownership::check_tx(db, &t, &o)?;
                if domain::task_tx(db, &t)? != (TaskState::Verifying, revision) {
                    return Ok(None);
                }
                delivered_merge(db, &t)
            })?
            .await
            .map_err(|_| CoreError::Refused("native_host_closed"))??;
        let Some((project, execution, request, delivery)) = row else {
            return Ok(None);
        };
        let Ok(bound) = self.bound_merge(&project, &execution).await else {
            return Ok(None);
        };
        if bound.binding.task != task
            || &bound.binding.owner != owner
            || bound.checkout != self.execution_checkout(task, owner).await?.path()
        {
            return Ok(None);
        }
        let Ok(Some(staged)) = bound
            .task(&project, &execution)
            .verification_witness(&request)
            .await
        else {
            return Ok(None);
        };
        Ok(Some(
            json!({"project":project,"execution":execution,"delivery":delivery,"request":request,
            "epoch":owner.epoch,"revision":revision,"digest":staged["digest"],"staged":staged}),
        ))
    }
}

/// Called in the same transaction that accepted the full reviewed check set.
/// A follow-up outcome is a scheduling boundary, never evidence of consent.
pub(crate) fn record_verified_merge_tx(
    db: &Transaction<'_>,
    task: &str,
    witness: &Value,
) -> CoreResult<()> {
    let (state, revision) = domain::task_tx(db, task)?;
    if state != TaskState::Recovering || witness["revision"] != revision {
        return Ok(());
    }
    let Some((pass,pending))=db.query_row(
        "SELECT v.id,p.id FROM runtime_events v JOIN runtime_events p ON p.task_id=v.task_id
           AND p.actor='runtime' AND p.type='VERIFIED_OUTCOMES_PENDING'
           AND json_extract(p.payload_json,'$.verification_event')=v.id AND p.id>v.id
           AND json_extract(p.payload_json,'$.revision')=?2
           AND json_extract(p.payload_json,'$.revision_digest')=json_extract(v.payload_json,'$.revision_digest')
           AND EXISTS(SELECT 1 FROM json_each(p.payload_json,'$.outcomes') WHERE json_extract(value,'$.after_verification')=1)
         JOIN runtime_events a ON a.task_id=v.task_id AND a.type='WORKER_COMPLETED' AND a.actor='runtime'
           AND a.id=json_extract(v.payload_json,'$.review_event') AND a.id=json_extract(p.payload_json,'$.review_event')
           AND a.id>?4 AND a.id<v.id
         JOIN runtime_nodes n ON n.task_id=v.task_id AND n.assignment_ref=json_extract(a.payload_json,'$.assignment_ref')
           AND n.revision=?2 AND n.stage='review' AND n.status='completed' AND json_extract(n.result_json,'$.verdict')='APPROVE'
         WHERE v.task_id=?1 AND v.type='VERIFICATION_PASSED' AND v.actor='runtime'
           AND json_extract(v.payload_json,'$.revision')=?2 AND json_extract(v.payload_json,'$.observed_checkout_digest')=?3
           AND NOT EXISTS(SELECT 1 FROM runtime_events change WHERE change.task_id=?1 AND change.id>a.id
              AND change.type IN ('USER_STEERING','USER_ANSWER_RECEIVED'))
           AND json_array_length(v.payload_json,'$.checks')>0
           AND v.id=(SELECT max(id) FROM runtime_events WHERE task_id=?1 AND type IN ('VERIFICATION_PASSED','VERIFICATION_FAILED'))",
        (task,revision,witness["digest"].as_str(),witness["delivery"].as_i64()),|r|Ok((r.get::<_,i64>(0)?,r.get::<_,i64>(1)?))).optional()? else{return Ok(())};
    let mut proof = witness.clone();
    proof["pass"] = json!(pass);
    proof["pending"] = json!(pending);
    lifecycle::event_tx(db, task, READY, proof)?;
    Ok(())
}

fn eligible(db: &Connection, task: &str, owner: &OwnerEpoch) -> CoreResult<Option<(i64, Value)>> {
    cortex_core::ownership::check_tx(db, task, owner)?;
    let (state, revision) = domain::task_tx(db, task)?;
    if state != TaskState::Recovering {
        return Ok(None);
    }
    let row:Option<(i64,String)>=db.query_row(
        "SELECT r.id,r.payload_json FROM runtime_events r JOIN runtime_tasks t USING(task_id)
         WHERE r.task_id=?1 AND r.type=?2 AND r.actor='runtime' AND t.blocker IS NULL
           AND json_extract(r.payload_json,'$.revision')=?3
           AND NOT EXISTS(SELECT 1 FROM runtime_events e WHERE e.task_id=?1 AND e.id>r.id
             AND e.type IN (?4,?2,'PLAN_ACCEPTED','TASK_STATE_CHANGED','VERIFICATION_PASSED','VERIFICATION_FAILED',
                           'USER_ANSWER_RECEIVED','ASSIGNMENT_CREATED','OWNER_TASK_PAUSED','USER_STEERING'))
           AND NOT EXISTS(SELECT 1 FROM runtime_events e WHERE e.task_id=?1 AND e.id>json_extract(r.payload_json,'$.delivery')
             AND e.type IN ('TASK_REOPENED','WORKSPACE_MERGE_HANDOFF_DELIVERED'))
           AND NOT EXISTS(SELECT 1 FROM runtime_nodes WHERE task_id=?1 AND status='running')
           AND NOT EXISTS(SELECT 1 FROM pending_questions WHERE task_id=?1 AND status='open')
           AND NOT EXISTS(SELECT 1 FROM tasks src JOIN tasks peer ON peer.project_root=src.project_root AND peer.id!=src.id
             JOIN runtime_tasks other ON other.task_id=peer.id LEFT JOIN task_workspaces sw ON sw.task_id=src.id
             LEFT JOIN task_workspaces pw ON pw.task_id=peer.id WHERE src.id=?1
             AND coalesce(sw.workspace_root,src.project_root)=coalesce(pw.workspace_root,peer.project_root)
             AND other.state IN ('PLANNING','EXECUTING','REVIEWING','VERIFYING','RECONCILING'))",
         (task,READY,revision,DONE),|r|Ok((r.get(0)?,r.get(1)?))).optional()?;
    let Some((id, raw)) = row else {
        return Ok(None);
    };
    if lifecycle::automatic::require_settled_execution(db, task).is_err()
        || lifecycle::steering::unhandled(db, task)?
    {
        return Ok(None);
    }
    let proof: Value = serde_json::from_str(&raw)?;
    let Some((project, execution, request, delivery)) = delivered_merge(db, task)? else {
        return Ok(None);
    };
    if proof["delivery"] != delivery
        || proof["request"] != request
        || proof["execution"] != execution
        || proof["project"] != project
    {
        return Ok(None);
    }
    Ok(Some((id, proof)))
}

impl Runtime {
    /// Constrain the very first plan before the ACP reply exists. This records
    /// no delivery and confers no authority to commit or retry a merge.
    pub(super) async fn prepare_finish_scope(
        &self,
        operation: &MergeTask<'_>,
        request: &str,
    ) -> CoreResult<()> {
        let merge = operation
            .retained()
            .map_err(|e| CoreError::Refused(e.code))?;
        if merge["finishUpdate"]["confirmation"]["state"] != "armed"
            || operation
                .continuation(request, None)
                .await
                .map_err(|e| CoreError::Refused(e.code))?
                .is_none()
        {
            return Ok(());
        }
        let task = operation.binding.task.clone();
        let owner = operation.binding.owner.clone();
        let request = request.to_owned();
        let execution = operation.execution.to_owned();
        self.host.executor.write(move |db| {
            cortex_core::ownership::check_tx(db,&task,&owner)?;
            let Some(input) = db.query_row(
                "SELECT s.id FROM runtime_events s JOIN runtime_requests r ON r.task_id=s.task_id
                 AND r.actor='native-desktop-finish' AND r.operation='native_desktop_finished'
                 AND r.request_key=?2 AND json_extract(r.result_json,'$.outcome')='recorded'
                 WHERE s.task_id=?1 AND s.actor='runtime' AND s.type='USER_STEERING'
                   AND json_extract(s.payload_json,'$.request')=?2 ORDER BY s.id DESC LIMIT 1",
                (&task,&request), |r|r.get::<_,i64>(0)).optional()? else {return Ok(())};
            if let Some(confirmation)=armed_finish(db,&task,input,&merge)? {
                lifecycle::event_tx(db,&task,"WORKSPACE_MERGE_HANDOFF_PREPARED",json!({
                    "delivery":null,"request":request,"revision":domain::task_tx(db,&task)?.1,
                    "epoch":owner.epoch,"execution":execution,"confirmation":confirmation,
                    "phase":"resolving","after_verification":null
                }))?;
            }
            Ok(())
        })?.await.map_err(|_|CoreError::Refused("native_host_closed"))?
    }

    pub(crate) async fn verified_merge_boundary(
        &self,
        task: &str,
        owner: &OwnerEpoch,
    ) -> CoreResult<bool> {
        if self.host.workspace_state.is_none() {
            return Ok(false);
        }
        let (t, o) = (task.to_owned(), owner.clone());
        let Some((event, proof)) = self
            .host
            .executor
            .read(move |db| eligible(db, &t, &o))?
            .await
            .map_err(|_| CoreError::Refused("native_host_closed"))??
        else {
            return Ok(false);
        };
        let Some(_controls) = self.background_control().await else {
            return Ok(false);
        };
        if self.archive_fenced(task, true).await? {
            return Ok(false);
        }
        let (Some(project), Some(execution)) =
            (proof["project"].as_str(), proof["execution"].as_str())
        else {
            return Ok(false);
        };
        let bound = self.bound_merge(project, execution).await?;
        if bound.binding.task != task || &bound.binding.owner != owner {
            return Ok(false);
        }
        let (t, o) = (task.to_owned(), owner.clone());
        let retained = bound
            .task(project, execution)
            .retained()
            .map_err(|e| CoreError::Refused(e.code))?;
        let delivery = proof["delivery"]
            .as_i64()
            .ok_or(CoreError::Refused("stale_conflict"))?;
        if self
            .host
            .executor
            .write(move |db| {
                let armed = armed_finish(db, &t, delivery, &retained)?.is_some();
                if continuation_history(db, &t, delivery, armed)?.is_none() {
                    return Ok(None);
                }
                if !domain::recovery_cancellations_tx(db, &t)?.1.is_empty() {
                    return Ok(None);
                }
                eligible(db, &t, &o)
            })?
            .await
            .map_err(|_| CoreError::Refused("native_host_closed"))??
            .as_ref()
            != Some(&(event, proof.clone()))
        {
            return Ok(false);
        }
        let Ok(Some(head)) = bound.task(project, execution).finish_verified(&proof).await else {
            return Ok(false);
        };
        let (t, o) = (task.to_owned(), owner.clone());
        self.host.executor.write(move|db|{
            cortex_core::ownership::check_tx(db,&t,&o)?;
            lifecycle::event_tx(db,&t,DONE,json!({"ready":event,"revision":proof["revision"],"verification_event":proof["pass"],"head":head}))?;
            Ok(true)
        })?.await.map_err(|_|CoreError::Refused("native_host_closed"))?
    }
}

/// Resume only releases a matching hold. The original, still armed Finish
/// remains the only authorization. Cancellation and terminal states revoke it.
pub(super) fn continuation_history(
    db: &Connection,
    task: &str,
    delivery: i64,
    armed: bool,
) -> CoreResult<Option<bool>> {
    let (pauses,stops,resumes,ended):(i64,i64,i64,bool)=db.query_row(
        "SELECT count(*) FILTER(WHERE type='OWNER_TASK_PAUSED'),
            count(*) FILTER(WHERE type='TASK_STATE_CHANGED' AND json_extract(payload_json,'$.state')='PAUSED'),
            count(*) FILTER(WHERE type='OWNER_TASK_RESUMED'),
            count(*) FILTER(WHERE type IN ('TASK_REOPENED','WORKSPACE_MERGE_HANDOFF_DELIVERED','WORKSPACE_VERIFIED_MERGE_COMPLETED')
                OR type='TASK_STATE_CHANGED' AND json_extract(payload_json,'$.state') IN ('FAILED','CANCELLED','COMPLETED'))>0
         FROM runtime_events WHERE task_id=?1 AND id>?2",
        (task,delivery),|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?)))?;
    if ended || pauses != stops || pauses != resumes {
        return Ok(None);
    }
    if pauses == 0 {
        return Ok(Some(false));
    }
    if !armed {
        return Ok(None);
    }
    let paired:i64=db.query_row(
        "SELECT count(DISTINCT p.id) FROM runtime_events p
         LEFT JOIN runtime_events r ON r.task_id=p.task_id AND r.actor='runtime' AND r.type='TASK_PAUSED_BY_RUNTIME'
           AND r.id=json_extract(p.payload_json,'$.runtimePause') AND r.id>?2 AND r.id<p.id
           AND json_extract(r.payload_json,'$.decided_by')='runtime' AND json_extract(r.payload_json,'$.state')='RECOVERING'
         JOIN runtime_events s ON s.task_id=p.task_id AND s.actor='runtime' AND s.type='TASK_STATE_CHANGED'
           AND s.id=p.id+1 AND json_extract(s.payload_json,'$.state')='PAUSED'
           AND json_extract(s.payload_json,'$.previous')=json_extract(p.payload_json,'$.previous')
         JOIN runtime_events u ON u.task_id=p.task_id AND u.actor='runtime' AND u.type='OWNER_TASK_RESUMED'
           AND u.id>s.id AND json_extract(u.payload_json,'$.initiator')='owner'
           AND json_extract(u.payload_json,'$.state')=json_extract(p.payload_json,'$.resumeState')
           AND json_extract(u.payload_json,'$.barrier') IS NULL
         JOIN runtime_events a ON a.task_id=p.task_id AND a.actor='runtime' AND a.type='TASK_STATE_CHANGED'
           AND a.id=u.id+1 AND json_extract(a.payload_json,'$.previous')='PAUSED'
           AND json_extract(a.payload_json,'$.state')=json_extract(u.payload_json,'$.state')
         WHERE p.task_id=?1 AND p.actor='runtime' AND p.type='OWNER_TASK_PAUSED'
           AND p.id>?2 AND json_extract(p.payload_json,'$.previous')=json_extract(p.payload_json,'$.resumeState')
           AND NOT EXISTS(SELECT 1 FROM runtime_events x WHERE x.task_id=p.task_id AND x.id>s.id AND x.id<u.id
              AND x.type IN ('OWNER_TASK_PAUSED','OWNER_TASK_RESUMED','TASK_STATE_CHANGED','USER_STEERING','USER_ANSWER_RECEIVED'))
           AND ((json_extract(p.payload_json,'$.initiator')='runtime'
             AND json_extract(p.payload_json,'$.previous')='RECOVERING' AND json_extract(u.payload_json,'$.runtime_pause')=r.id)
            OR (json_extract(p.payload_json,'$.initiator')='owner'
             AND json_extract(p.payload_json,'$.previous')='EXECUTING'
             AND json_extract(p.payload_json,'$.blocker') IS NULL AND json_type(p.payload_json,'$.runtimePause') IS NULL
             AND json_type(u.payload_json,'$.runtime_pause')='null' AND json_array_length(u.payload_json,'$.questionIds')=0))
           AND json_array_length(p.payload_json,'$.waitIds')=0 AND json_array_length(p.payload_json,'$.questionIds')=0",
        (task,delivery),|r|r.get(0))?;
    Ok((paired == pauses).then_some(true))
}

pub(super) fn armed_finish(
    db: &Connection,
    task: &str,
    delivery: i64,
    merge: &Value,
) -> CoreResult<Option<i64>> {
    let finish = &merge["finishUpdate"];
    let confirmation = &finish["confirmation"];
    let (Some(id), Some(event)) = (merge["conflictId"].as_str(), confirmation["event"].as_i64())
    else {
        return Ok(None);
    };
    if confirmation["state"] != "armed"
        || confirmation["method"] != "squash"
        || merge["handoff"]["requestId"] != format!("finish-update-{id}")
        || confirmation["acceptedHead"] != merge["sourceRevision"]
        || finish["targetRevision"] != merge["targetRevision"]
        || finish["target"] != confirmation["targetBranch"]
        || event >= delivery
    {
        return Ok(None);
    }
    let valid:bool=db.query_row(
        "SELECT EXISTS(SELECT 1 FROM runtime_events WHERE task_id=?1 AND actor='runtime'
         AND type='WORKSPACE_FINISH_CONFIRMATION' AND id=?2 AND json_extract(payload_json,'$.decision')='armed'
         AND json_extract(payload_json,'$.ref')=?3 AND json_extract(payload_json,'$.cycle')=?4
         AND json_extract(payload_json,'$.targetBranch')=?5
         AND id=(SELECT max(id) FROM runtime_events WHERE task_id=?1 AND type='WORKSPACE_FINISH_CONFIRMATION'))",
        (task,event,confirmation["ref"].as_str(),confirmation["cycle"].as_i64(),confirmation["targetBranch"].as_str()),|r|r.get(0))?;
    Ok(valid.then_some(event))
}

pub(super) fn prior_order(db: &Connection, task: &str, delivery: i64) -> CoreResult<Value> {
    let raw:Option<String>=db.query_row(
        "SELECT json_extract(p.payload_json,'$.outcomes[0]') FROM runtime_events p JOIN runtime_tasks t USING(task_id)
         JOIN runtime_events v ON v.task_id=p.task_id AND v.actor='runtime' AND v.type='VERIFICATION_PASSED'
          AND v.id=json_extract(p.payload_json,'$.verification_event') AND v.id>?2 AND v.id<p.id
          AND json_extract(v.payload_json,'$.revision')=json_extract(p.payload_json,'$.revision')
         WHERE p.task_id=?1 AND p.actor='runtime' AND p.type='VERIFIED_OUTCOMES_PENDING'
           AND p.id=(SELECT max(id) FROM runtime_events WHERE task_id=?1 AND type='VERIFIED_OUTCOMES_PENDING')
           AND json_array_length(p.payload_json,'$.outcomes')=1 AND json_extract(p.payload_json,'$.outcomes[0].after_verification')=1
           AND EXISTS(SELECT 1 FROM json_each(t.plan_json,'$.outcomes') o
             WHERE json_extract(o.value,'$.id')=json_extract(p.payload_json,'$.outcomes[0].id')
             AND json_extract(o.value,'$.statement')=json_extract(p.payload_json,'$.outcomes[0].statement'))",
        (task,delivery),|r|r.get(0)).optional()?;
    Ok(raw
        .map(|s| serde_json::from_str(&s))
        .transpose()?
        .unwrap_or(Value::Null))
}

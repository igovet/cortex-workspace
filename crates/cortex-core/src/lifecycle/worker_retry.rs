//! A new plan is not evidence that a worker's repeated obstacle has cleared.
use crate::{CoreError, CoreResult};
use rusqlite::{Connection, OptionalExtension};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};

const LIMIT: usize = 3;

pub(super) fn failure_subject(
    db: &Connection,
    task: &str,
    assignment: &str,
    blocker: &Value,
) -> CoreResult<Option<Value>> {
    if blocker_key(blocker).is_none() {
        return Ok(None);
    }
    let subject = db
        .query_row(
            "SELECT revision,node_id,role,objective,scope_json FROM runtime_nodes
         WHERE task_id=? AND assignment_ref=? AND stage='execution'",
            (task, assignment),
            |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(4)?,
                ))
            },
        )
        .optional()?;
    let Some((revision, node, role, objective, scope)) = subject else {
        return Ok(None);
    };
    let read_only =
        crate::scheduler::policy::node_read_only(db, task, revision, &node, &role, "execution")?;
    Ok(Some(json!({"id":node,"role":role,"objective":objective,
        "scope":serde_json::from_str::<Value>(&scope)?,"read_only":read_only})))
}

fn blocker_key(blocker: &Value) -> Option<(&str, String)> {
    if !blocker["derived"].is_null() {
        return None;
    }
    let kind = blocker["kind"].as_str()?;
    let subject = match kind {
        "other_role_work" => blocker["detail"].as_str()?,
        "tool_unavailable" => blocker["capability"].as_str()?,
        _ => return None,
    };
    let normalized = match kind {
        "tool_unavailable" => subject.split_whitespace().collect::<Vec<_>>().join(" "),
        _ => super::loop_guard::normalize(subject),
    };
    (!normalized.is_empty()).then_some((kind, normalized))
}

fn paths(node: &Value) -> BTreeSet<&str> {
    node["scope"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect()
}

fn same_route(proposal: &Value, failed: &Value) -> bool {
    let proposed_id = proposal["id"].as_str().map(super::loop_guard::node_base);
    let failed_id = failed["id"].as_str().map(super::loop_guard::node_base);
    let same_work = proposed_id == failed_id || proposal["objective"] == failed["objective"];
    same_work
        && proposal["role"] == failed["role"]
        && crate::scheduler::policy::plan_node_read_only(proposal)
            == crate::scheduler::policy::plan_node_read_only(failed)
        && paths(proposal) == paths(failed)
}

pub(super) fn require_changed_route<'a>(
    db: &Connection,
    task: &str,
    proposals: impl IntoIterator<Item = &'a Value>,
) -> CoreResult<()> {
    let proposals: Vec<_> = proposals.into_iter().collect();
    if proposals.is_empty() {
        return Ok(());
    }
    // Revision changes and independent progress leave this obstacle in force.
    // New owner instructions or an answer can change the failed input.
    let mut statement = db.prepare(&format!(
        "SELECT f.payload_json, CASE WHEN n.node_id IS NULL THEN NULL ELSE
            json_object('id',n.node_id,'role',n.role,'objective',n.objective,'scope',json(n.scope_json))
            END
         FROM runtime_events f
         LEFT JOIN runtime_nodes n ON n.task_id=f.task_id AND n.stage='execution'
            AND n.assignment_ref=json_extract(f.payload_json,'$.assignment_ref')
         WHERE f.task_id=?1 AND f.type='WORKER_FAILED'
           AND json_extract(f.payload_json,'$.result.blocker.kind') IN ('tool_unavailable','other_role_work')
           AND NOT {}
           AND f.id>coalesce((SELECT max(id) FROM runtime_events WHERE task_id=?1 AND type IN
              ('TASK_REOPENED','USER_STEERING','USER_ANSWER_RECEIVED','WORKER_USER_ANSWER_RECEIVED')),0)
         ORDER BY f.id DESC",
        super::automatic::infrastructure_failure_sql()
    ))?;
    let failures = statement.query_map([task], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
    })?;
    let mut counts = BTreeMap::new();
    let mut seen = BTreeSet::new();
    for row in failures {
        let (raw, legacy) = row?;
        let failure: Value = serde_json::from_str(&raw)?;
        let blocker = &failure["result"]["blocker"];
        let (Some((kind, key)), Some(assignment)) =
            (blocker_key(blocker), failure["assignment_ref"].as_str())
        else {
            continue;
        };
        if !seen.insert(assignment.to_owned()) {
            continue;
        }
        let node = match (&failure["retry_subject"], legacy) {
            (subject, _) if subject.is_object() => subject.clone(),
            (_, Some(legacy)) => serde_json::from_str(&legacy)?,
            _ => continue,
        };
        for (index, proposal) in proposals.iter().enumerate() {
            if !same_route(proposal, &node) {
                continue;
            }
            let (count, blocker, report) = counts
                .entry((index, kind.to_owned(), key.clone()))
                .or_insert_with(|| (0, blocker.clone(), failure["result"]["report_ref"].clone()));
            *count += 1;
            if *count == LIMIT {
                return Err(CoreError::WorkerRetryLimit(json!({
                    "node":proposal["id"],"role":proposal["role"],"scope":proposal["scope"],
                    "limit":LIMIT,"blocker":blocker,"report_ref":report
                })));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn role_prerequisites_ignore_attempt_numbers_but_keep_the_obstacle() {
        let blocker = |detail: &str| json!({"kind":"other_role_work","detail":detail});
        let first = blocker("Writer must bind the output on attempt 1");
        let second = blocker("Writer must bind the output on attempt 2");
        let different = blocker("Explorer must locate the evidence");
        assert_eq!(blocker_key(&first), blocker_key(&second));
        assert_ne!(blocker_key(&first), blocker_key(&different));

        let mut derived = first;
        derived["derived"] = json!("turn_not_finished");
        assert!(blocker_key(&derived).is_none());
    }

    #[test]
    fn capabilities_keep_version_while_ignoring_the_observation_text() {
        let blocker = |version: &str, detail: &str| json!({"kind":"tool_unavailable","capability":version,"detail":detail});
        let missing = blocker("python3", "missing");
        let refused = blocker("python3", "refused");
        let other_version = blocker("python2", "missing");
        assert_eq!(blocker_key(&missing), blocker_key(&refused));
        assert_ne!(blocker_key(&missing), blocker_key(&other_version));
    }
}

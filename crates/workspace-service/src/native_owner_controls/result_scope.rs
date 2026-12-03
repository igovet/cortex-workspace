//! Owner brief, tracked outcomes and final limitations for the displayed result.
use cortex_core::{lifecycle::plan, CoreResult};
use rusqlite::{Connection, OptionalExtension};
use serde_json::{json, Value};

const HISTORICAL_CRITERIA: usize = 2 * plan::MAX_OUTCOMES;

pub(super) fn add(
    db: &Connection,
    task: &str,
    synthesis: Option<&str>,
    description: Option<&str>,
    result: &mut Value,
) -> CoreResult<()> {
    let (goal, revision): (String, i64) = db.query_row(
        "SELECT goal,revision FROM runtime_tasks WHERE task_id=?",
        [task],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    // Only durable, current-revision handoffs whose receiving event exists are shown.
    let mut handoff_query = db.prepare(
        "SELECT payload_json FROM runtime_events WHERE task_id=?1 AND type='VERIFICATION_HANDOFF_RECORDED'
         AND actor='runtime' AND id>coalesce((SELECT max(id) FROM runtime_events WHERE task_id=?1
           AND type='TASK_REOPENED'),0) ORDER BY id DESC LIMIT 64",
    )?;
    let records = handoff_query
        .query_map([task], |row| row.get::<_, String>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    let mut confirmed_handoffs = Vec::new();
    for raw in records {
        let event: Value = serde_json::from_str(&raw)?;
        if event["revision"].as_i64() != Some(revision) {
            continue;
        }
        for item in event["handoffs"].as_array().into_iter().flatten() {
            let (Some(recipient), Some(receipt), Some(argv)) = (
                nonblank(&item["recipient_task"]),
                item["recipient_event"].as_i64(),
                item["argv"].as_array(),
            ) else {
                continue;
            };
            if argv.is_empty() || argv.iter().any(|arg| arg.as_str().is_none()) {
                continue;
            }
            let received: Option<String> = db
                .query_row(
                    "SELECT payload_json FROM runtime_events WHERE id=?1 AND task_id=?2
                 AND type='VERIFICATION_HANDOFF_RECEIVED' AND actor='runtime'",
                    (receipt, recipient),
                    |row| row.get(0),
                )
                .optional()?;
            let Some(received) = received else { continue };
            let received: Value = serde_json::from_str(&received)?;
            if received["source_task"] != task
                || received["recipient_task"] != recipient
                || received["argv"] != item["argv"]
                || received["receipt_ref"] != item["receipt_ref"]
                || nonblank(&item["receipt_ref"]).is_none()
            {
                continue;
            }
            let workspace_task: Option<String> = db.query_row(
                "SELECT w.task_id FROM workspace_executions e JOIN workspace_tasks w ON w.execution_id=e.execution_id
                 WHERE e.runtime_task_id=?1 LIMIT 1", [recipient], |row| row.get(0),
            ).optional()?;
            confirmed_handoffs.push(json!({"recipientTaskId":workspace_task,
                "recipientRuntimeTaskId":recipient,"argv":argv}));
        }
    }
    if !confirmed_handoffs.is_empty() {
        result["confirmedHandoffs"] = json!(confirmed_handoffs);
    }
    let planned = plan::task_outcomes(db, task)?.unwrap_or_default();
    let raw: Option<(i64, String, String)> = db
        .query_row(
            "SELECT id,type,payload_json FROM runtime_events WHERE task_id=?1
             AND type IN ('SYNTHESIS_SUBMITTED','SYNTHESIS_RUNTIME_COMPOSED','ANSWER_SUBMITTED')
             AND id>coalesce((SELECT max(id) FROM runtime_events WHERE task_id=?1
               AND type IN ('PLAN_ACCEPTED','TASK_REOPENED')),0)
             ORDER BY id DESC LIMIT 1",
            [task],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    let mut published = Value::Null;
    let mut owner_closed = false;
    if let Some((id, kind, raw)) = raw {
        let value: Value = serde_json::from_str(&raw)?;
        let disclosed = if let Some(text) = synthesis {
            db.query_row(
                "SELECT EXISTS(SELECT 1 FROM runtime_events WHERE task_id=?1 AND id>?2
                 AND type='SYNTHESIS_VERIFICATION_DISCLOSED' AND actor='runtime'
                 AND json_extract(payload_json,'$.synthesis_event')=?2
                 AND json_extract(payload_json,'$.revision')=?3
                 AND json_extract(payload_json,'$.text')=?4
                 AND json_type(payload_json,'$.verification_event')='integer')",
                (task, id, revision, text),
                |row| row.get::<_, bool>(0),
            )?
        } else {
            false
        };
        if synthesis.is_some()
            && (value["text"].as_str() == synthesis || disclosed)
            && (value["revision"].is_null() || value["revision"].as_i64() == Some(revision))
        {
            if kind == "ANSWER_SUBMITTED"
                && value["owner_closed_as_is"] == true
                && value["revision"].as_i64() == Some(revision)
            {
                if let Some(answer) = value["owner_finish_answer_event"].as_i64() {
                    owner_closed = owner_close_receipt(db, task, id, revision, answer)?;
                }
            }
            published = value;
        }
    }

    // Keep an earlier statement visible if a later plan omitted or changed it.
    // Match final evidence only to the same id and statement in the final plan.
    let mut query = db.prepare(
        "SELECT json_extract(o.value,'$.id'),json_extract(o.value,'$.statement')
         FROM runtime_events e, json_each(e.payload_json,'$.plan.outcomes') o
         WHERE e.task_id=? AND e.type IN ('PLAN_ACCEPTED','PLAN_AMENDED') AND o.type='object'
           AND json_type(o.value,'$.id')='text' AND json_type(o.value,'$.statement')='text'
         GROUP BY 1,2 ORDER BY min(e.id),min(o.key) LIMIT ?",
    )?;
    let mut tracked = query
        .query_map((task, HISTORICAL_CRITERIA as i64 + 1), |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    if tracked.len() > HISTORICAL_CRITERIA {
        tracked.truncate(HISTORICAL_CRITERIA);
        result["criteriaPartial"] = json!(true);
    }
    for (id, statement) in planned.iter().filter_map(|row| {
        Some((
            row["id"].as_str()?.to_owned(),
            row["statement"].as_str()?.to_owned(),
        ))
    }) {
        if !tracked.iter().any(|row| row.0 == id && row.1 == statement) {
            tracked.push((id, statement));
        }
    }
    let mut criteria = Vec::new();
    for (id, statement) in tracked {
        let current = planned
            .iter()
            .any(|o| o["id"] == id && o["statement"] == statement);
        let submitted = published["outcomes"]
            .as_array()
            .filter(|_| current)
            .and_then(|rows| {
                let mut matches = rows.iter().filter(|o| o["id"] == id);
                let row = matches.next()?;
                matches.next().is_none().then_some(row)
            });
        let done = submitted.filter(|o| o["status"] == "done");
        let evidence = done.and_then(|o| nonblank(&o["evidence"]));
        let status = if evidence.is_some() {
            "reported_done"
        } else if owner_closed && submitted.is_some_and(|o| o["status"] == "not_done") {
            "owner_closed"
        } else {
            "open"
        };
        let mut row = json!({
            "id": id, "statement": statement, "status": status
        });
        if let Some(evidence) = evidence {
            row["evidence"] = json!(evidence);
        }
        criteria.push(row);
    }
    let open_checks: Vec<_> = published["not_verified"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|row| {
            let item = nonblank(&row["item"])?;
            let name = nonblank(&row["description"]).unwrap_or(item);
            let mut check = json!({"name":name});
            if let Some(blocker) = nonblank(&row["blocker"]) {
                check["detail"] = json!(blocker);
            }
            Some(check)
        })
        .collect();
    if revision > 0 || !criteria.is_empty() || !open_checks.is_empty() {
        let original = description
            .filter(|text| !text.trim().is_empty())
            .or_else(|| (!goal.trim().is_empty()).then_some(goal.as_str()));
        if let Some(original) = original {
            result["originalGoal"] = json!(original);
        }
    }
    if !criteria.is_empty() {
        result["criteria"] = json!(criteria);
    }
    if !open_checks.is_empty() {
        result["openChecks"] = json!(open_checks);
    }
    Ok(())
}

// Runtime writes the finish reference only after interpreting an explicit close
// answer. Project that decision only when its retained question and answer still
// bind to this publication, task and revision.
fn owner_close_receipt(
    db: &Connection,
    task: &str,
    publication: i64,
    revision: i64,
    answer: i64,
) -> CoreResult<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM runtime_events e JOIN runtime_events final
           ON final.task_id=e.task_id AND final.id=?3 AND final.actor='runtime'
         JOIN runtime_events q
           ON q.task_id=e.task_id AND q.id<e.id AND q.type='USER_QUESTION_REQUESTED'
           AND q.actor='runtime'
           AND json_extract(q.payload_json,'$.question_id')=json_extract(e.payload_json,'$.question_id')
         JOIN pending_questions a ON a.task_id=e.task_id AND a.id=json_extract(e.payload_json,'$.question_id')
         WHERE e.task_id=?1 AND e.id=?2 AND e.id<?3 AND e.type='USER_ANSWER_RECEIVED'
           AND e.actor='runtime' AND a.status='answered' AND a.answer_source IN ('text','elicitation')
           AND json_extract(e.payload_json,'$.answer_source')=a.answer_source
           AND json_extract(q.payload_json,'$.revision')=?4
           AND json_extract(q.payload_json,'$.after_verification')=1
           AND json_extract(q.payload_json,'$.skill_proposal') IS NULL
           AND json_extract(q.payload_json,'$.batch_id') IS NULL
           AND q.id=(SELECT max(id) FROM runtime_events WHERE task_id=?1
             AND type='USER_QUESTION_REQUESTED' AND id<?3)
           AND q.id>coalesce((SELECT max(id) FROM runtime_events WHERE task_id=?1
             AND type IN ('PLAN_ACCEPTED','TASK_REOPENED') AND id<?3),0)
           AND NOT EXISTS(SELECT 1 FROM runtime_events changed WHERE changed.task_id=e.task_id
             AND changed.id>e.id AND changed.id<?3 AND changed.type IN (
               'ANSWER_SUBMITTED','USER_ANSWER_RECEIVED','USER_STEERING','TASK_REOPENED',
               'PLAN_ACCEPTED','PLAN_AMENDED','VERIFICATION_REVISED','REPLAN_REQUEST_ACCEPTED',
               'ASSIGNMENT_CREATED'
             )))",
        (task, answer, publication, revision),
        |r| r.get(0),
    )?)
}

fn nonblank(value: &Value) -> Option<&str> {
    value.as_str().filter(|text| !text.trim().is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn database(goal: &str, plan: &Value) -> Connection {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE runtime_tasks (task_id TEXT, goal TEXT, revision INTEGER, plan_json TEXT);
             CREATE TABLE runtime_events (id INTEGER PRIMARY KEY, task_id TEXT, type TEXT, actor TEXT, payload_json TEXT);
             CREATE TABLE pending_questions (task_id TEXT, id TEXT, answer_source TEXT, status TEXT);",
        )
        .unwrap();
        db.execute(
            "INSERT INTO runtime_tasks VALUES ('task',?,2,?)",
            (goal, plan.to_string()),
        )
        .unwrap();
        db
    }

    fn event(db: &Connection, kind: &str, payload: &Value) -> i64 {
        db.execute(
            "INSERT INTO runtime_events (task_id,type,actor,payload_json) VALUES ('task',?,'runtime',?)",
            (kind, payload.to_string()),
        )
        .unwrap();
        db.last_insert_rowid()
    }

    #[test]
    fn verification_disclosure_preserves_only_exactly_bound_synthesis_outcomes() {
        let db = database(
            "Original",
            &json!({"outcomes":[{"id":"a","statement":"A"}]}),
        );
        let source = event(
            &db,
            "SYNTHESIS_SUBMITTED",
            &json!({"revision":2,"text":"Original summary",
            "outcomes":[{"id":"a","status":"done","evidence":"Evidence"}]}),
        );
        let mut result = json!({});
        add(
            &db,
            "task",
            Some("Summary with failed check"),
            None,
            &mut result,
        )
        .unwrap();
        assert_eq!(result["criteria"][0]["status"], "open");
        event(
            &db,
            "SYNTHESIS_VERIFICATION_DISCLOSED",
            &json!({"synthesis_event":source,
            "revision":2,"verification_event":99,"text":"Summary with failed check"}),
        );
        let mut bound = json!({});
        add(
            &db,
            "task",
            Some("Summary with failed check"),
            None,
            &mut bound,
        )
        .unwrap();
        assert_eq!(bound["criteria"][0]["status"], "reported_done");
        let mut changed = json!({});
        add(&db, "task", Some("Another summary"), None, &mut changed).unwrap();
        assert_eq!(changed["criteria"][0]["status"], "open");
    }

    #[test]
    fn only_durable_current_handoffs_are_projected_with_receiving_workspace_link() {
        let db = database("Original", &json!({"outcomes":[]}));
        db.execute_batch(
            "CREATE TABLE workspace_tasks(task_id TEXT, execution_id TEXT);
            CREATE TABLE workspace_executions(execution_id TEXT, runtime_task_id TEXT);
            INSERT INTO workspace_tasks VALUES ('receiving-draft','e');
            INSERT INTO workspace_executions VALUES ('e','receiving-runtime');",
        )
        .unwrap();
        db.execute(
            "INSERT INTO runtime_events(task_id,type,actor,payload_json)
            VALUES ('receiving-runtime','VERIFICATION_HANDOFF_RECEIVED','runtime',?)",
            [
                json!({"source_task":"task","recipient_task":"receiving-runtime",
                "argv":["cargo","test"],"receipt_ref":"receipt"})
                .to_string(),
            ],
        )
        .unwrap();
        let received = db.last_insert_rowid();
        event(
            &db,
            "VERIFICATION_HANDOFF_RECORDED",
            &json!({"revision":2,"handoffs":[
                {"recipient_task":"receiving-runtime","recipient_event":received,"argv":["cargo","test"],"receipt_ref":"receipt"},
                {"recipient_task":"missing","recipient_event":received+1,"argv":["false"]}
            ]}),
        );
        event(
            &db,
            "VERIFICATION_HANDOFF_RECORDED",
            &json!({"revision":1,"handoffs":[
                {"recipient_task":"receiving-runtime","recipient_event":received,"argv":["old"]}
            ]}),
        );
        let mut result = json!({});
        add(&db, "task", None, None, &mut result).unwrap();
        assert_eq!(
            result["confirmedHandoffs"],
            json!([{"recipientTaskId":"receiving-draft",
            "recipientRuntimeTaskId":"receiving-runtime","argv":["cargo","test"]}])
        );
    }

    #[test]
    fn result_scope_retains_original_criteria_and_limitations_after_acceptance() {
        let goal = "Run the benchmark on all devices.\n\nMeasure wall time and peak memory.";
        let summary = "Build 47 was confirmed on one iPhone. Android and wider iOS measurements are still open.";
        let old = json!({"id":"benchmark","statement":"Measure wall time and peak memory on all devices."});
        let revised = json!({"id":"benchmark","statement":"Pass the automated Assistant tests."});
        let phone = json!({"id":"build","statement":"Confirm build 47 behavior on iPhone."});
        let current = json!({"outcomes":[revised,phone]});
        let db = database(goal, &current);
        event(&db, "PLAN_ACCEPTED", &json!({"plan":{"outcomes":[old]}}));
        event(&db, "PLAN_ACCEPTED", &json!({"plan":current}));
        event(
            &db,
            "SYNTHESIS_SUBMITTED",
            &json!({
                "text":summary,
                "outcomes":[
                    {"id":"benchmark","status":"done","evidence":"Assistant tests passed."},
                    {"id":"build","status":"done","evidence":"Owner confirmed the behavior on iPhone 11 Pro Max."}
                ],
                "not_verified":[
                    {"item":"android-matrix","description":"Android measurements","blocker":"No Android device available."},
                    {"item":"iOS device measurements","blocker":"The other devices were unavailable."}
                ]
            }),
        );
        let mut result = json!({
            "checks":[{"name":"Assistant tests","outcome":"passed"}],
            "summary":summary,
            "acceptanceAvailable":false
        });
        add(&db, "task", Some(summary), None, &mut result).unwrap();
        assert_eq!(result["originalGoal"], goal);
        assert_eq!(result["summary"], summary);
        assert_eq!(
            result["criteria"][0],
            json!({
                "id":"benchmark","statement":old["statement"],"status":"open"
            })
        );
        assert_eq!(result["criteria"][1]["evidence"], "Assistant tests passed.");
        assert_eq!(result["criteria"][2]["status"], "reported_done");
        assert_eq!(
            result["openChecks"],
            json!([
                {"name":"Android measurements","detail":"No Android device available."},
                {"name":"iOS device measurements","detail":"The other devices were unavailable."}
            ])
        );
        assert_eq!(
            result["checks"],
            json!([{"name":"Assistant tests","outcome":"passed"}])
        );
        assert_eq!(result["acceptanceAvailable"], false);
    }

    #[test]
    fn result_scope_never_reuses_old_publication_or_infers_a_withdrawal() {
        let goal = "Measure physical iOS devices.";
        let summary = "The original measurements remain open.";
        let plan = json!({"outcomes":[{"id":"test","statement":goal}]});
        let db = database("", &plan);
        event(&db, "PLAN_ACCEPTED", &json!({"plan":plan}));
        event(
            &db,
            "ANSWER_SUBMITTED",
            &json!({
                "text":summary,"revision":2,
                "owner_closed_as_is":true,
                "outcomes":[{"id":"test","status":"not_done","evidence":"Generic owner answer"}]
            }),
        );
        let mut result = json!({});
        add(&db, "task", Some(summary), Some(goal), &mut result).unwrap();
        assert_eq!(result["originalGoal"], goal);
        assert_eq!(result["criteria"][0]["status"], "open");
        assert!(result["criteria"][0]["evidence"].is_null());

        event(
            &db,
            "SYNTHESIS_SUBMITTED",
            &json!({
                "text":summary,"revision":2,
                "outcomes":[{"id":"test","status":"done","evidence":"Outdated evidence"}],
                "not_verified":[{"item":"Superseded check","blocker":"Old environment"}]
            }),
        );
        event(&db, "TASK_REOPENED", &json!({"revision":2}));
        let mut reopened = json!({});
        add(&db, "task", Some(summary), Some(goal), &mut reopened).unwrap();
        assert_eq!(reopened["criteria"][0]["status"], "open");
        assert!(reopened["openChecks"].is_null());
    }

    #[test]
    fn result_scope_labels_only_an_exact_owner_close_receipt_as_unfinished() {
        let goal = "Measure physical iOS devices.";
        let summary = "The original measurements remain open.";
        let plan = json!({"outcomes":[{"id":"test","statement":goal}]});
        let db = database("Wrapped or revised runtime request.", &plan);
        event(&db, "PLAN_ACCEPTED", &json!({"plan":plan}));
        db.execute(
            "INSERT INTO pending_questions VALUES ('task','q','text','answered')",
            [],
        )
        .unwrap();
        event(
            &db,
            "USER_QUESTION_REQUESTED",
            &json!({
                "question_id":"q","revision":2,"after_verification":true
            }),
        );
        let answer = event(
            &db,
            "USER_ANSWER_RECEIVED",
            &json!({
                "question_id":"q","answer_source":"text"
            }),
        );
        event(
            &db,
            "ANSWER_SUBMITTED",
            &json!({
                "text":summary,"revision":2,"owner_closed_as_is":true,
                "owner_finish_answer_event":answer,
                "outcomes":[{"id":"test","status":"not_done","evidence":"No measurement."}]
            }),
        );
        let mut result = json!({});
        add(&db, "task", Some(summary), Some(goal), &mut result).unwrap();
        assert_eq!(result["originalGoal"], goal);
        assert_eq!(result["criteria"][0]["status"], "owner_closed");
        assert!(result["criteria"][0]["evidence"].is_null());

        db.execute(
            "UPDATE runtime_events SET actor='worker' WHERE id=?",
            [answer],
        )
        .unwrap();
        let mut unbound = json!({});
        add(&db, "task", Some(summary), Some(goal), &mut unbound).unwrap();
        assert_eq!(unbound["criteria"][0]["status"], "open");
    }
}

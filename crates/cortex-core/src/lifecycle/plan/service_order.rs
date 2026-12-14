//! A verified Finish handoff can leave one service action outstanding while
//! workers still have a resolution or inspection to perform before verification.
use super::*;

pub(super) fn restore(db: &Connection, task: &str, plan: &mut Value) -> CoreResult<bool> {
    let Some(outcomes) = plan["outcomes"].as_array() else {
        return Ok(false);
    };
    if outcomes.len() > MAX_OUTCOMES
        || plan[CARRIED]
            .as_array()
            .is_some_and(|c| c.len() > MAX_OUTCOMES)
    {
        return Ok(false);
    }
    let remaining: Vec<_> = outcomes
        .iter()
        .enumerate()
        .filter(|(_, o)| {
            !plan[CARRIED]
                .as_array()
                .into_iter()
                .flatten()
                .any(|c| c["id"] == o["id"])
        })
        .collect();
    let [(index, outcome)] = remaining.as_slice() else {
        return Ok(false);
    };
    let marker: Option<String> = db.query_row(
        "SELECT v.payload_json FROM runtime_events v
         JOIN runtime_tasks t ON t.task_id=v.task_id AND t.revision=json_extract(v.payload_json,'$.revision')
         JOIN task_owners o ON o.task_id=v.task_id AND o.epoch=json_extract(v.payload_json,'$.epoch')
         JOIN workspace_executions x ON x.runtime_task_id=v.task_id AND x.execution_id=json_extract(v.payload_json,'$.execution')
         JOIN workspace_tasks w ON w.task_id=x.task_id AND w.execution_id=x.execution_id
         JOIN runtime_events a ON a.task_id=v.task_id AND a.id=json_extract(v.payload_json,'$.confirmation')
          AND a.id<v.id AND a.type='WORKSPACE_FINISH_CONFIRMATION' AND a.actor='runtime'
          AND json_extract(a.payload_json,'$.decision')='armed'
         WHERE v.task_id=?1 AND v.actor='runtime'
          AND v.type IN ('WORKSPACE_MERGE_HANDOFF_VALIDATED','WORKSPACE_MERGE_HANDOFF_PREPARED')
          AND NOT EXISTS(SELECT 1 FROM runtime_events e WHERE e.task_id=?1 AND e.id>v.id
          AND e.type IN ('WORKSPACE_MERGE_HANDOFF_VALIDATED','WORKSPACE_MERGE_HANDOFF_PREPARED',
            'WORKSPACE_MERGE_HANDOFF_DELIVERED','WORKSPACE_FINISH_CONFIRMATION','WORKSPACE_VERIFIED_MERGE_COMPLETED',
            'USER_STEERING','USER_ANSWER_RECEIVED','TASK_REOPENED','OWNER_TASK_PAUSED','PLAN_ACCEPTED','PLAN_AMENDED'))
         ORDER BY v.id DESC LIMIT 1", [task], |r|r.get(0)).optional()?;
    let Some(marker) = marker else {
        return Ok(false);
    };
    let marker: Value = serde_json::from_str(&marker)?;
    let prior = &marker["after_verification"];
    if prior.is_null() {
        return Ok(
            matches!(marker["phase"].as_str(), Some("resolving" | "staged"))
                && outcome["after_verification"] == true,
        );
    }
    if marker["phase"] != "staged"
        || prior["after_verification"] != true
        || prior["id"] != outcome["id"]
        || prior["statement"] != outcome["statement"]
    {
        return Ok(false);
    }
    if outcome["after_verification"] == true {
        return Ok(true);
    }
    let index = *index;
    let mut delivering = plan["tasks"]
        .as_array_mut()
        .into_iter()
        .flatten()
        .filter(|n| {
            n["delivers"]
                .as_array()
                .is_some_and(|ids| ids.contains(&prior["id"]))
        });
    let Some(node) = delivering.next() else {
        return refuse("service_action_requires_verification");
    };
    if delivering.next().is_some()
        || node["delivers"] != json!([prior["id"]])
        || node.get("context").is_some()
    {
        return refuse("service_action_requires_verification");
    }
    node.as_object_mut().unwrap().remove("delivers");
    node["objective"]=json!("Inspect the staged resolution against both sides within your scope. Report evidence and any defects for independent review. Leave the index, commit and Finish to the service.");
    node["read_only"] = json!(true);
    plan["outcomes"][index]["after_verification"] = json!(true);
    plan["outcomes"][index]["deferred"] = prior["deferred"].clone();
    Ok(true)
}

#[test]
fn service_order_only_applies_to_the_current_authenticated_finish() {
    let db = Connection::open_in_memory().unwrap();
    db.execute_batch(
        "CREATE TABLE runtime_events(id,task_id,type,actor,payload_json);
        CREATE TABLE runtime_tasks(task_id,revision);
        CREATE TABLE task_owners(task_id,epoch);
        CREATE TABLE workspace_executions(runtime_task_id,execution_id,task_id);
        CREATE TABLE workspace_tasks(task_id,execution_id);
        INSERT INTO runtime_tasks VALUES('t',4);
        INSERT INTO task_owners VALUES('t',2);
        INSERT INTO workspace_executions VALUES('t','x','w');
        INSERT INTO workspace_tasks VALUES('w','x');",
    )
    .unwrap();
    let action = json!({"id":"finish","statement":"Complete Finish","after_verification":true,"deferred":"Requires successful checks"});
    let plan = json!({"outcomes":[action],"tasks":[{"id":"inspect","role":"general","objective":"Resolve conflicts","dependencies":[],"scope":["a.rs"],"model":"auto","competencies":["backend"]}],"verification":[["cargo","test"]],"verification_requires_outcomes":[]});
    assert_eq!(
        validate(&plan).unwrap_err().code(),
        "plan_outcome_verification_order"
    );
    db.execute(
        "INSERT INTO runtime_events VALUES(1,'t','WORKSPACE_FINISH_CONFIRMATION','runtime',?)",
        [json!({"decision":"armed"}).to_string()],
    )
    .unwrap();
    let mut marker = json!({"phase":"resolving","revision":4,"epoch":2,"execution":"x","confirmation":1,"after_verification":null});
    db.execute(
        "INSERT INTO runtime_events VALUES(2,'t','WORKSPACE_MERGE_HANDOFF_PREPARED','runtime',?)",
        [marker.to_string()],
    )
    .unwrap();
    let mut first = plan.clone();
    assert!(restore(&db, "t", &mut first).unwrap());
    assert_eq!(first, plan);
    validate_inner(&first, false, None, true).unwrap();
    marker["phase"] = json!("staged");
    marker["after_verification"] = action;
    db.execute(
        "INSERT INTO runtime_events VALUES(3,'t','WORKSPACE_MERGE_HANDOFF_VALIDATED','runtime',?)",
        [marker.to_string()],
    )
    .unwrap();
    let mut stale = plan.clone();
    stale["outcomes"][0] = json!({"id":"finish","statement":"Complete Finish"});
    stale["tasks"][0]["delivers"] = json!(["finish"]);
    let sibling = json!({"id":"report","role":"explorer","objective":"Inspect the report","scope":["b.rs"],"dependencies":[],"model":"auto"});
    stale["tasks"].as_array_mut().unwrap().push(sibling.clone());
    let mut restored = stale.clone();
    assert!(restore(&db, "t", &mut restored).unwrap());
    assert_eq!(restored["tasks"][1], sibling);
    assert_eq!(restored["tasks"][0]["read_only"], true);
    assert!(restored["tasks"][0].get("delivers").is_none());
    assert_eq!(restored["outcomes"], plan["outcomes"]);
    validate_inner(&restored, false, None, true).unwrap();
    let mut changed = stale.clone();
    changed["outcomes"][0]["statement"] = json!("Something else");
    assert!(!restore(&db, "t", &mut changed).unwrap());
    db.execute("UPDATE task_owners SET epoch=3", []).unwrap();
    assert!(!restore(&db, "t", &mut stale).unwrap());
    db.execute("UPDATE task_owners SET epoch=2", []).unwrap();
    db.execute(
        "INSERT INTO runtime_events VALUES(4,'t','OWNER_TASK_PAUSED','runtime','{}')",
        [],
    )
    .unwrap();
    assert!(!restore(&db, "t", &mut stale).unwrap());
}

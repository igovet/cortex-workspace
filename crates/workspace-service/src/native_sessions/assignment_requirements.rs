//! Check requested capabilities with the same catalogue and native handlers
//! as execution channels. This does not grant access to any specific target.
use crate::{native_instructions, native_tool_errors};
use cortex_core::{lifecycle::plan, CoreResult};
use rusqlite::Connection;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};

pub(super) fn preflight(
    db: &Connection,
    task: &str,
    operation: &str,
    args: &Value,
) -> CoreResult<Option<Value>> {
    let mut replacement;
    let (nodes, prefix): (&[Value], _) = if operation == "handoff_retry" {
        let Some(role) = args["role"].as_str() else {
            return Ok(None);
        };
        let raw: Option<String> = db.query_row(
            "SELECT plan_json FROM runtime_tasks WHERE task_id=?",
            [task],
            |row| row.get(0),
        )?;
        let Some(raw) = raw else { return Ok(None) };
        let plan: Value = serde_json::from_str(&raw)?;
        let Some(node) = plan["tasks"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|node| node["id"] == args["node"] && node["required_tools"].is_array())
        else {
            return Ok(None);
        };
        replacement = node.clone();
        if cortex_core::scheduler::policy::plan_node_read_only(node) {
            replacement["read_only"] = json!(true);
        }
        replacement["role"] = json!(role);
        (std::slice::from_ref(&replacement), "role")
    } else if let Some(nodes) = args["changes"]["upsert_tasks"].as_array() {
        (nodes, "changes.upsert_tasks")
    } else if let Some(nodes) = args["plan"]["tasks"].as_array() {
        (nodes, "plan.tasks")
    } else {
        return Ok(None);
    };
    let mut catalogues = BTreeMap::<String, BTreeSet<String>>::new();
    for (index, node) in nodes.iter().enumerate() {
        let Some(required) = node["required_tools"].as_array() else {
            continue;
        };
        let role = plan::role(node["role"].as_str().unwrap_or_default())?;
        let mut canonical = node.clone();
        canonical["role"] = json!(role);
        plan::validate_worker_access(&canonical, args["plan"]["deliverable"] == plan::ANSWER)?;
        let offered = catalogues.entry(role.clone()).or_insert_with(|| {
            native_instructions::catalogue("worker", Some(&role), Some("execution"))
                .unwrap_or_default()
                .into_iter()
                .filter_map(|tool| {
                    tool["name"]
                        .as_str()
                        .filter(|name| super::tool_supported(name))
                        .map(str::to_owned)
                })
                .collect()
        });
        if let Some(i) = required
            .iter()
            .position(|tool| !tool.as_str().is_some_and(|name| offered.contains(name)))
        {
            let field = if operation == "handoff_retry" {
                "role".to_string()
            } else {
                format!("{prefix}[{index}].required_tools[{i}]")
            };
            return Ok(Some(native_tool_errors::reply_at(
                "worker_tool_unavailable",
                &field,
            )));
        }
    }
    Ok(None)
}

#[test]
fn assignment_requirements_follow_execution_catalogue() {
    let db = Connection::open_in_memory().unwrap();
    let node = json!({"role":"general","required_tools":["project_read","project_edit"]});
    let mut call = json!({"plan":{"tasks":[node]}});
    assert!(preflight(&db, "t", "plan_submit", &call).unwrap().is_none());
    call["plan"]["deliverable"] = json!("answer");
    assert_eq!(
        preflight(&db, "t", "plan_submit", &call)
            .unwrap_err()
            .code(),
        "worker_requires_write_access"
    );
    call["plan"]["tasks"][0]["required_tools"] = json!(["project_read", "sprint_task_result"]);
    let refusal = preflight(&db, "t", "plan_submit", &call).unwrap().unwrap();
    assert_eq!(
        refusal["structuredContent"]["field"],
        "plan.tasks[0].required_tools[1]"
    );
    let change = json!({"changes":{"upsert_tasks":[{"role":"explorer","required_tools":["synthesis_submit"]}]}});
    let refusal = preflight(&db, "t", "steer_plan", &change).unwrap().unwrap();
    assert_eq!(
        refusal["structuredContent"]["field"],
        "changes.upsert_tasks[0].required_tools[0]"
    );
    db.execute_batch("CREATE TABLE runtime_tasks(task_id TEXT,plan_json TEXT);")
        .unwrap();
    db.execute("INSERT INTO runtime_tasks VALUES ('t',?)",[json!({"tasks":[{"role":"worker-general","id":"n","required_tools":["project_write"]}]}).to_string()]).unwrap();
    assert_eq!(
        preflight(
            &db,
            "t",
            "handoff_retry",
            &json!({"node":"n","role":"explorer"})
        )
        .unwrap_err()
        .code(),
        "worker_requires_write_access"
    );
}

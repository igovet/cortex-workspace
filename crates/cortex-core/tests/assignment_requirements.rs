//! Plan admission, amendment and scheduling must agree on worker requirements.
//! No tool declaration grants authority or makes a missing report available.
mod support;

use cortex_core::{
    lifecycle::{domain, plan, plan_merge, TaskMachine},
    Store, TaskState,
};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use support::Project;

fn proposal() -> Value {
    json!({"tasks":[{"id":"work","role":"general","objective":"Inspect the export contract",
        "dependencies":[],"scope":["src/export.rs"],"model":"auto","delivers":["export"],
        "competencies":["backend"],"required_tools":["project_read"]}],
        "verification":[["cargo","test"]],
        "outcomes":[{"id":"export","statement":"The export contract is documented"}]})
}

fn planning() -> (Project, Store) {
    let project = Project::new();
    let store = project.open();
    TaskMachine::new(&store)
        .create("t", "Document the export contract", "owner")
        .unwrap();
    set_state(&store, "PLANNING");
    (project, store)
}

fn set_state(store: &Store, state: &str) {
    store
        .write(|db| {
            db.execute(
                "UPDATE runtime_tasks SET state=? WHERE task_id='t'",
                [state],
            )?;
            Ok(())
        })
        .unwrap();
}

fn stored(store: &Store) -> String {
    store
        .read(|db| {
            Ok(db.query_row(
                "SELECT plan_json FROM runtime_tasks WHERE task_id='t'",
                [],
                |r| r.get(0),
            )?)
        })
        .unwrap()
}

#[test]
fn required_tools_are_bounded_unique_canonical_names() {
    for invalid in [
        json!([]),
        json!("project_read"),
        json!([null]),
        json!([""]),
        json!(["project read"]),
        json!(["project_read", "project_read"]),
        json!(["a".repeat(65)]),
        json!((0..17).map(|n| format!("tool_{n}")).collect::<Vec<_>>()),
    ] {
        let mut candidate = proposal();
        candidate["tasks"][0]["required_tools"] = invalid;
        assert_eq!(
            plan::validate(&candidate).unwrap_err().code(),
            "invalid_required_tools",
            "{candidate}"
        );
    }
    let mut legacy = proposal();
    legacy["tasks"][0]
        .as_object_mut()
        .unwrap()
        .remove("required_tools");
    assert!(plan::validate(&legacy).unwrap()["tasks"][0]
        .get("required_tools")
        .is_none());
}

#[test]
fn writer_tools_cannot_be_requested_through_a_read_only_role_node_or_answer_plan() {
    for mode in ["explorer", "declared", "answer"] {
        let mut candidate = proposal();
        match mode {
            "explorer" => candidate["tasks"][0]["role"] = json!("explorer"),
            "declared" => candidate["tasks"][0]["read_only"] = json!(true),
            _ => {
                candidate["deliverable"] = json!("answer");
                candidate["verification"] = json!([]);
            }
        }
        candidate["tasks"][0]["required_tools"] = json!([
            "project_read",
            "read_report",
            "command_run",
            "outside_command"
        ]);
        plan::validate(&candidate).unwrap();
        for tool in [
            "project_write",
            "project_edit",
            "project_mkdir",
            "project_delete",
            "project_skill_link",
            "outside_write",
            "access_request",
        ] {
            candidate["tasks"][0]["required_tools"] = json!(["project_read", tool]);
            assert_eq!(
                plan::validate(&candidate).unwrap_err().code(),
                "worker_requires_write_access",
                "{mode}: {tool}"
            );
        }
    }
    let mut investigator = proposal();
    investigator["tasks"][0]["role"] = json!("explorer");
    investigator["tasks"][0]["read_only"] = json!(false);
    assert_eq!(
        plan::validate(&investigator).unwrap_err().code(),
        "worker_requires_write_access"
    );
}

#[test]
fn changing_access_without_changing_the_objective_cannot_bypass_replan_or_steering() {
    let (project, store) = planning();
    let mut writer = proposal();
    writer["tasks"][0]["required_tools"] = json!(["project_edit"]);
    store
        .write(|db| plan::accept_tx(db, "t", "coordinator", "initial", &writer))
        .unwrap();
    let original = stored(&store);
    let mut readonly = writer.clone();
    readonly["tasks"][0]["read_only"] = json!(true);

    set_state(&store, "EXECUTING");
    let digest = format!("{:x}", Sha256::digest(original.as_bytes()));
    let mut upsert = readonly["tasks"][0].clone();
    upsert.as_object_mut().unwrap().remove("model");
    for request in [
        json!({"expected_plan":digest,"plan":readonly}),
        json!({"expected_plan":digest,"changes":{"upsert_tasks":[upsert]}}),
    ] {
        assert_eq!(
            store
                .write(|db| plan::amend_active_tx(db, "t", &request))
                .unwrap_err()
                .code(),
            "worker_requires_write_access"
        );
        assert_eq!(stored(&store), original);
    }
    set_state(&store, "PLANNING");
    drop(store);
    let store = project.open();
    assert_eq!(
        store
            .write(|db| plan::accept_tx(db, "t", "coordinator", "replan", &readonly))
            .unwrap_err()
            .code(),
        "worker_requires_write_access"
    );
    assert_eq!(stored(&store), original);
    store
        .read(|db| {
            assert_eq!(domain::task_tx(db, "t")?, (TaskState::Planning, 1));
            assert_eq!(
                db.query_row(
                    "SELECT count(*) FROM runtime_events WHERE task_id='t'
            AND type IN ('PLAN_ACCEPTED','PLAN_AMENDED')",
                    [],
                    |row| row.get::<_, i64>(0)
                )?,
                1
            );
            Ok(())
        })
        .unwrap();
    readonly["tasks"][0]["required_tools"] = json!(["project_read"]);
    store
        .write(|db| plan::accept_tx(db, "t", "coordinator", "replan", &readonly))
        .unwrap();
    let updated: Value = serde_json::from_str(&stored(&store)).unwrap();
    assert_eq!(
        updated["tasks"][0]["required_tools"],
        json!(["project_read"])
    );
    assert_eq!(updated["tasks"][0]["read_only"], true);
}

#[test]
fn fusion_keeps_declared_requirements_on_the_exact_original_node() {
    let mut proposal = proposal();
    proposal["tasks"][0]
        .as_object_mut()
        .unwrap()
        .remove("required_tools");
    let mut second = proposal["tasks"][0].clone();
    second["id"] = json!("publish");
    second["dependencies"] = json!(["work"]);
    second["objective"] = json!("Document the export contract");
    proposal["tasks"].as_array_mut().unwrap().push(second);
    let mut control = plan::validate(&proposal).unwrap();
    assert_eq!(
        plan_merge::normalize(&mut control, &Default::default()).len(),
        1
    );
    for position in [0, 1] {
        let mut separate = proposal.clone();
        separate["tasks"][position]["required_tools"] = json!(["project_edit"]);
        let mut normalized = plan::validate(&separate).unwrap();
        let before = normalized.clone();
        assert!(plan_merge::normalize(&mut normalized, &Default::default()).is_empty());
        assert_eq!(normalized["tasks"], before["tasks"]);
    }
}

#[test]
fn immutable_required_section_must_fit_the_bound_edition_before_dispatch() {
    let (_project, store) = planning();
    let digest = format!("{:x}", Sha256::digest(b"export"));
    store
        .write(|db| {
            db.execute(
                "INSERT INTO reports VALUES ('r_aaaaaaaaaaaa','t','report','r.md','now')",
                [],
            )?;
            db.execute(
                "INSERT INTO editions(report_id,title,summary,author,updated_at,digest,size_bytes)
            VALUES ('r_aaaaaaaaaaaa','Export','Contract','worker','now',?,6)",
                [&digest],
            )?;
            Ok(())
        })
        .unwrap();
    let mut candidate = proposal();
    candidate["tasks"][0]["required_reports"] = json!([{"report_id":"r_aaaaaaaaaaaa",
        "sha256":digest,"section":{"start":1,"end":7}}]);
    assert_eq!(
        store
            .write(|db| plan::accept_tx(db, "t", "coordinator", "plan", &candidate))
            .unwrap_err()
            .code(),
        "required_report_section_unavailable"
    );
    candidate["tasks"][0]["required_reports"][0]["section"]["end"] = json!(6);
    store
        .write(|db| plan::accept_tx(db, "t", "coordinator", "plan", &candidate))
        .unwrap();
}

#[test]
fn a_direct_predecessor_may_still_need_to_publish_its_report() {
    let (_project, store) = planning();
    let mut candidate = proposal();
    let mut consumer = candidate["tasks"][0].clone();
    consumer["id"] = json!("consumer");
    consumer["dependencies"] = json!(["work"]);
    consumer["required_reports"] = json!([{"from_node":"work","section":{"start":0,"end":10}}]);
    candidate["tasks"].as_array_mut().unwrap().push(consumer);
    store
        .write(|db| plan::accept_tx(db, "t", "coordinator", "plan", &candidate))
        .unwrap();
    let stored: Value = serde_json::from_str(&stored(&store)).unwrap();
    assert_eq!(
        stored["tasks"][1]["required_reports"],
        candidate["tasks"][1]["required_reports"]
    );
}

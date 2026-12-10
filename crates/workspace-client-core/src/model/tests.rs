use super::*;
use serde::{de::DeserializeOwned, Serialize};
use serde_json::{json, Value};
use std::fmt::Debug;

fn round_trip<T: Debug + PartialEq + Serialize + DeserializeOwned>(input: Value) -> T {
    let record: T = serde_json::from_value(input).unwrap();
    let encoded = serde_json::to_value(&record).unwrap();
    assert_eq!(serde_json::from_value::<T>(encoded).unwrap(), record);
    record
}

#[test]
fn machine_and_project_reads_preserve_unknowns() {
    let machine = round_trip::<Machine>(json!({
        "id": "peer-A", "name": "Machine A", "kind": "remote",
        "connection": {"state": "unavailable", "reason": "revoked"},
        "capabilities": null, "facts": null
    }));
    assert_eq!(machine.connection.state, ConnectionState::Unavailable);
    assert!(machine.capabilities.is_none());
    let project = round_trip::<Project>(json!({
        "id": "shared", "machineId": "peer-A", "name": "Example", "repository": "/example"
    }));
    assert!(project.open_branch.is_none());
    let read = round_trip::<ReadState<Vec<Task>>>(json!({"state": "confirmed", "value": []}));
    assert!(matches!(read, ReadState::Confirmed { value } if value.is_empty()));
    let refused = round_trip::<ReadState<Vec<Task>>>(json!({
        "state": "refused", "reason": "not_available", "last_confirmed": []
    }));
    assert!(
        matches!(refused, ReadState::Refused { last_confirmed: Some(value), .. } if value.is_empty())
    );
}

#[test]
fn task_uses_exact_protocol_revision_and_typed_settings() {
    let json = json!({
        "id": "t-1", "projectId": "p-1", "title": "Open",
        "sourceVersion": "9007199254740993", "status": "needs_you",
        "checkout": {"kind": "worktree", "branch": "test", "path": "/example/checkout"},
        "settings": {"model": "fixture", "effort": "standard", "mode": "guarded", "language": "en"}
    });
    let task = round_trip::<Task>(json.clone());
    assert!(task.description.is_none());
    assert_eq!(task.status, Some(TaskStatus::NeedsYou));
    assert_eq!(task.settings.unwrap().mode, AccessMode::Guarded);
    assert_eq!(task.source_version.unwrap().get(), 9_007_199_254_740_993);

    let mut bad = json;
    bad["sourceVersion"] = json!(9_007_199_254_740_993u64);
    assert!(serde_json::from_value::<Task>(bad).is_err());
}

#[test]
fn sprint_plan_and_unread_dependencies_are_distinct() {
    let sprint = round_trip::<Sprint>(json!({
        "id": "s-1", "projectId": "p-1", "description": "Example", "runMode": "hybrid",
        "planning": "ready", "taskIds": [], "queueState": "idle",
        "plan": {"version": 3, "items": [
            {"key": "a", "description": "First", "dependsOn": []},
            {"key": "b", "description": "Second", "dependsOn": ["a"]}
        ]},
        "materializedVersion": null
    }));
    assert_eq!(sprint.plan.unwrap().items[1].depends_on, ["a"]);
    assert!(sprint.materialized_version.is_none());
    let member = round_trip::<LiveSprintMember>(json!({
        "taskId": "t-1", "readStatus": "unreadable", "dependencies": null,
        "editable": false, "canBePredecessor": false, "approvedPlanKey": null
    }));
    assert!(member.dependencies.is_none());
}

#[test]
fn conversation_uses_scoped_execution_and_keeps_unanswered_question() {
    let session = round_trip::<TaskSession>(json!({
        "execution": {
            "task": {"project": {"machineId": "peer", "projectId": "p-1"}, "taskId": "t-1"},
            "executionId": "e-1"
        },
        "rows": [{
            "key": {"by": "history", "id": "h-1"}, "kind": "cortex", "revision": "5", "text": "Hi"
        }],
        "workers": [],
        "decisions": [{
            "kind": "question", "id": "q-1", "from": "coordinator", "text": "Which option?",
            "options": [{"label": "First", "recommended": true}], "withdrawn": false
        }]
    }));
    assert_eq!(session.execution.task.project.machine_id.as_str(), "peer");
    assert_eq!(session.rows[0].key, ConversationKey::History("h-1".into()));
    assert!(matches!(&session.decisions[0], Decision::Question(q) if q.answer.is_none()));
}

#[test]
fn results_do_not_imply_acceptance_and_settings_revisions_remain_opaque() {
    let result = round_trip::<ResultRecord>(json!({
        "version": 3, "digest": "fixture-digest", "summary": "Example",
        "checks": [{"name": "manual", "outcome": "not_run", "detail": "Not requested"}]
    }));
    assert_eq!(result.checks[0].outcome, CheckOutcome::NotRun);
    assert!(result.acceptance_available.is_none());
    let acceptance = round_trip::<Acceptance>(json!({
        "version": "9007199254740993", "digest": "fixture-digest", "displayVersion": 3
    }));
    assert_eq!(
        acceptance.version,
        AcceptanceVersion::Exact("9007199254740993".into())
    );

    let settings = round_trip::<MachineSettings>(json!({
        "machineId": "local", "file": "user_defaults", "revision": "file-revision",
        "value": {"language": "en"}
    }));
    assert_eq!(settings.revision.0, "file-revision");
}

#[test]
fn archive_distinguishes_unreported_retention_from_an_explicit_null() {
    let absent = round_trip::<ArchiveRecord>(json!({"at": 1000, "previousStatus":"done"}));
    let disabled =
        round_trip::<ArchiveRecord>(json!({"at": 1000, "retentionAt":null, "sizeMb":1.5}));
    let anchored = round_trip::<ArchiveRecord>(json!({"at": 1000, "retentionAt":2000}));
    assert!(absent.retention_at.is_none());
    assert_eq!(
        disabled.retention_at,
        Some(RetentionAnchor::NoAutomaticCleanup)
    );
    assert_eq!(disabled.size_mb.and_then(|n| n.as_f64()), Some(1.5));
    assert_eq!(anchored.retention_at, Some(RetentionAnchor::At(2000)));
}

#[test]
fn rework_does_not_confuse_absent_and_explicit_null_execution_bindings() {
    let absent = round_trip::<TaskPresentation>(json!({"reworkAvailable":true}));
    let unbound = round_trip::<TaskPresentation>(json!({
        "reworkAvailable":true, "reworkVersion":"3",
        "reworkExecutionId":null, "reworkOwnerEpoch":null,
    }));
    assert_eq!(absent.rework_execution_id, None);
    assert_eq!(absent.rework_owner_epoch, None);
    assert_eq!(unbound.rework_execution_id, Some(None));
    assert_eq!(unbound.rework_owner_epoch, Some(None));
}

#[test]
fn sprint_conversation_and_review_kinds_survive_model_serialization() {
    let source: Value =
        serde_json::from_str(include_str!("../../tests/fixtures/store/view-reads.json")).unwrap();
    let sprint_json = source["board"]["boardProduct"]["sprints"][0].clone();
    let held = round_trip::<Sprint>(sprint_json.clone());
    let saved = serde_json::to_value(&held).unwrap();
    assert_eq!(
        saved["conversation"][2]["attachments"],
        sprint_json["conversation"][2]["attachments"]
    );
    assert_eq!(saved["conversation"][5]["options"], json!(["Here"]));

    let row = &source["facts"]["product"]["tasks"]["fixture-task"];
    let result = round_trip::<ResultRecord>(row["result"].clone());
    assert_eq!(result.kind, Some(ResultKind::Work));
    assert_eq!(result.checks[0].kind, Some(CheckKind::Manual));
    assert_eq!(result.checks[1].kind, Some(CheckKind::Automated));
    assert_eq!(
        result.checks[1].technical_reason.as_deref(),
        Some("verification_executable_unavailable")
    );
    let review = round_trip::<ReviewFacts>(row["reviewActions"].clone());
    assert_eq!(review.acknowledge_open_checks, Some(true));
    assert_eq!(review.workspace_changed, Some(true));
}

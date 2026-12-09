//! Seeded records for tests and the screen-check harness: projects, tasks and sprints
//! built from the service's own record shapes, and one demonstration workspace.
//!
//! Feed them to a shell with `for event in seed.events() { shell.accept(&event) }`.

pub use super::client::Seed;
use serde_json::{json, Value};
use workspace_client_core::model::{Project, Sprint, Task};

/// A registered project on the local machine.
pub fn project(id: &str, name: &str) -> Project {
    serde_json::from_value(json!({
        "id": id,
        "machineId": "local",
        "name": name,
        "repository": format!("/srv/{id}"),
        "openBranch": null,
        "defaultBranch": "main",
        "activated": true,
        "issue": null,
        "issueCause": null,
    }))
    .expect("a project record")
}

/// A board task. `status` is the product status (`working`, `needs_you`, `review`,
/// `ready_to_merge`, `done`, ...); a started task has an execution.
pub fn task(id: &str, project: &str, title: &str, status: &str, sprint: Option<&str>) -> Task {
    let mut record = json!({
        "id": id,
        "projectId": project,
        "title": title,
        "status": status,
        "executionId": format!("{id}-run"),
    });
    if let Some(sprint) = sprint {
        record["sprintId"] = Value::from(sprint);
    }
    serde_json::from_value(record).expect("a task record")
}

/// A sprint: `planning` is `planning`, `question`, `ready` or `created`; `queue` is
/// `idle`, `running`, `paused` or `complete`.
pub fn sprint(id: &str, project: &str, title: &str, planning: &str, queue: &str, tasks: &[&str]) -> Sprint {
    serde_json::from_value(json!({
        "id": id,
        "projectId": project,
        "title": title,
        "description": title,
        "runMode": "manual",
        "planning": planning,
        "planningTaskId": null,
        "conversation": null,
        "checkout": null,
        "targetBranch": null,
        "taskIds": tasks,
        "plan": null,
        "materializedVersion": null,
        "history": null,
        "queueState": queue,
        "pauseReason": null,
        "automaticQueue": null,
        "settings": null,
        "archivedAt": null,
    }))
    .expect("a sprint record")
}

/// A small workspace: two projects, a running sprint with two tasks, a task that needs
/// the owner, one in review and one done.
pub fn demo() -> Seed {
    let mut seed = Seed::new("local");
    seed.projects = vec![project("alpha", "Alpha"), project("beta", "Beta")];
    seed.boards = vec![
        (
            "alpha".into(),
            vec![
                task("t1", "alpha", "Fix the login form", "working", None),
                task("t2", "alpha", "Port the board", "working", Some("s1")),
                task("t3", "alpha", "Answer the schema question", "needs_you", Some("s1")),
                task("t4", "alpha", "Write the release notes", "done", None),
            ],
            vec![sprint("s1", "alpha", "Native shell", "created", "running", &["t2", "t3"])],
        ),
        (
            "beta".into(),
            vec![task("t5", "beta", "Review the cache change", "review", None)],
            Vec::new(),
        ),
    ];
    seed
}

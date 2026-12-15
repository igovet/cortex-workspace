//! Seeded records for tests and the screen-check harness: projects, tasks and sprints
//! built from the service's own record shapes, and one demonstration workspace.
//!
//! Feed them to a shell with `for event in seed.events() { shell.accept(&event) }`.

pub use super::client::Seed;
use serde_json::{json, Value};
use workspace_client_core::model::{
    ConversationKey, ConversationRow, Decision, ExecutionKey, Project, ProjectKey, Question,
    Sprint, Task, TaskKey, TaskOverlay, TaskSession, Worker, WorkerAttempt,
};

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
pub fn sprint(
    id: &str,
    project: &str,
    title: &str,
    planning: &str,
    queue: &str,
    tasks: &[&str],
) -> Sprint {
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

/// The execution of a seeded task (`task` gives every task `<id>-run`).
pub fn execution(project: &str, task: &str) -> ExecutionKey {
    ExecutionKey {
        task: TaskKey {
            project: ProjectKey {
                machine_id: "local".into(),
                project_id: project.into(),
            },
            task_id: task.into(),
        },
        execution_id: format!("{task}-run").into(),
    }
}

/// A retained conversation row: `kind` is `user`, `assistant`, `tool` or `system`.
pub fn row(id: &str, kind: &str, text: &str) -> ConversationRow {
    ConversationRow {
        key: ConversationKey::History(id.into()),
        revision: None,
        kind: kind.into(),
        text: Some(text.into()),
        recorded_at: Some("2026-12-01T10:00:00Z".into()),
        attempt: None,
    }
}

/// The runtime row that records dispatching `worker` on its seeded attempt
/// ([`attempt_of`]), as the history read delivers a `workerDispatch`.
pub fn dispatch(id: &str, worker: &str, label: &str) -> ConversationRow {
    ConversationRow {
        key: ConversationKey::History(id.into()),
        revision: None,
        kind: "system".into(),
        text: None,
        recorded_at: Some("2026-12-01T10:00:00Z".into()),
        attempt: Some(WorkerAttempt {
            worker_id: worker.into(),
            attempt_id: attempt_of(worker),
            role_label: Some(label.into()),
            terminal_status: None,
            update_only: false,
        }),
    }
}

/// The attempt a seeded worker is on.
pub fn attempt_of(worker: &str) -> String {
    format!("{worker}-attempt")
}

/// A worker of an execution on its seeded attempt ([`attempt_of`]): `status` is the
/// wire word (`working`, `waiting_you`, `completed`, ...).
pub fn worker(
    id: &str,
    role: &str,
    label: &str,
    status: &str,
    goal: &str,
    now: Option<&str>,
) -> Worker {
    serde_json::from_value(json!({
        "id": id,
        "runtimeAttemptId": attempt_of(id),
        "role": role,
        "roleLabel": label,
        "status": status,
        "goal": goal,
        "now": now,
        "waitsFor": null,
        "result": null,
    }))
    .expect("a worker record")
}

/// An open question with its options: (label, note, recommended).
pub fn question(
    id: &str,
    text: &str,
    description: &str,
    options: &[(&str, &str, bool)],
) -> Question {
    serde_json::from_value(json!({
        "id": id,
        "from": "coordinator",
        "workerId": null,
        "text": text,
        "description": description,
        "options": options.iter().enumerate().map(|(index, (label, sub, recommended))| json!({
            "label": label,
            "sub": if sub.is_empty() { Value::Null } else { Value::from(*sub) },
            "optionId": format!("o{index}"),
            "recommended": recommended,
        })).collect::<Vec<_>>(),
        "answer": null,
        "withdrawn": false,
    }))
    .expect("a question record")
}

/// Task facts with a published result: `checks` are (name, outcome wire word).
pub fn result_overlay(
    task: &str,
    status: &str,
    version: u64,
    summary: &str,
    checks: &[(&str, &str)],
) -> TaskOverlay {
    serde_json::from_value(json!({
        "taskId": task,
        "executionId": format!("{task}-run"),
        "status": status,
        "result": {
            "version": version,
            "digest": format!("{task}-result-{version}"),
            "summary": summary,
            "checks": checks.iter().map(|(name, outcome)| json!({
                "name": name,
                "outcome": outcome,
                "detail": "",
            })).collect::<Vec<_>>(),
        },
    }))
    .expect("a task overlay")
}

/// A session of `execution` with its workers and decisions.
pub fn session(
    execution: &ExecutionKey,
    workers: Vec<Worker>,
    decisions: Vec<Decision>,
) -> TaskSession {
    TaskSession {
        plan: None,
        execution: execution.clone(),
        rows: Vec::new(),
        workers,
        decisions,
    }
}

/// The conversation of "Answer the schema question" (t3): the owner's request, the
/// coordinator's replies, a folded run of its own steps, two dispatched workers, an
/// open question and a published first result.
pub fn schema_conversation(seed: &mut Seed) {
    let key = execution("alpha", "t3");
    seed.overlays.push((
        "alpha".into(),
        result_overlay(
            "t3",
            "needs_you",
            1,
            "Mapped the two readers of the tasks table and drafted the migration plan. The migration waits for the schema decision.",
            &[("Schema readers mapped", "passed"), ("Store tests", "not_run")],
        ),
    ));
    let rows = vec![
        row("m1", "user", "Add an archived flag to tasks and keep old rows readable by both readers."),
        row("m2", "assistant", "I will check the current schema and its migrations first, then propose the change."),
        row("m3", "tool", "Read crates/store/src/schema.rs"),
        row("m4", "tool", "Searched the migrations for the tasks table"),
        row("m5", "tool", "Read crates/store/migrations/0012_tasks.sql"),
        row("m6", "assistant", "The tasks table has two readers. Before the migration is written I need one decision from you."),
        dispatch("d1", "w1", "Explorer"),
        dispatch("d2", "w2", "Implementer"),
    ];
    let session = session(
        &key,
        vec![
            worker(
                "w1",
                "worker-explorer",
                "Explorer",
                "completed",
                "Map every reader of the tasks table",
                None,
            ),
            worker(
                "w2",
                "worker-general",
                "Implementer",
                "waiting_you",
                "Write the migration and its tests",
                Some("Waiting for the schema decision"),
            ),
        ],
        vec![Decision::Question(question(
            "q1",
            "Should archived tasks keep their rows in the tasks table?",
            "Both readers already filter by status, so either choice keeps them working.",
            &[
                ("Keep them in the tasks table", "One migration", true),
                ("Move them to an archive table", "Two migrations", false),
                ("Decide after the release", "", false),
            ],
        ))],
    );
    seed.conversations.push((key, rows, Some(session)));
}

/// The machine's settings read model (`config.read`) as the service's settings reader
/// shapes it, with the parts the Defaults page reads: a Claude coordinator at high
/// effort, Auto routing on Balanced with adaptive escalation, a two-model coordinator
/// list, automatic language, Guarded access and worktree checkouts.
pub fn settings_reply() -> Value {
    json!({
        "machineName": "This computer",
        "config": {
            "revisions": {"routing": 1, "user_defaults": 1, "project_ceiling": 0, "mcp_servers": 1},
            "surfaces": {
                "routing": {
                    "coordinatorModels": [
                        {"engine": "claude-agent-acp", "model": "claude-opus-4-1",
                         "tiers": {"flagship": {"min": "high", "max": "max"}, "deep": {"min": "medium", "max": "high"}}},
                        {"engine": "codex-acp", "model": "gpt-5",
                         "tiers": {"standard": {"min": "low", "max": "medium"}}}
                    ]
                },
                "user_defaults": {
                    "coordinator": {"engine": "claude-agent-acp", "model": "claude-opus-4-1", "effort": "high", "parameters": {}},
                    "autoCoordinator": {"mode": "auto", "strategy": "balanced", "adaptiveEscalation": true},
                    "routeDefault": null,
                    "language": "auto",
                    "mode": "guarded",
                    "checkout": "worktree",
                    "ceiling": {},
                    "preserved": []
                },
                "mcp_servers": []
            },
            "catalogue": {
                "claude-agent-acp": {"models": [
                    {"id": "claude-opus-4-1", "label": "Claude Opus 4.1", "efforts": ["low", "medium", "high", "max"]},
                    {"id": "claude-sonnet-4-5", "label": "Claude Sonnet 4.5", "efforts": ["low", "medium", "high"]}
                ]},
                "codex-acp": {"models": [
                    {"id": "gpt-5", "label": "GPT-5", "efforts": ["low", "medium", "high"]}
                ]},
                "opencode": {"models": []}
            },
            "files": {"missing": []}
        },
        "connections": []
    })
}

/// A small workspace: two projects, a running sprint with two tasks, a task that needs
/// the owner (with its conversation, see [`schema_conversation`]), one in review and
/// one done, and the machine's settings ([`settings_reply`]).
pub fn demo() -> Seed {
    let mut seed = Seed::new("local");
    seed.projects = vec![project("alpha", "Alpha"), project("beta", "Beta")];
    seed.boards = vec![
        (
            "alpha".into(),
            vec![
                task("t1", "alpha", "Fix the login form", "working", None),
                task("t2", "alpha", "Port the board", "working", Some("s1")),
                task(
                    "t3",
                    "alpha",
                    "Answer the schema question",
                    "needs_you",
                    Some("s1"),
                ),
                task("t4", "alpha", "Write the release notes", "done", None),
            ],
            vec![sprint(
                "s1",
                "alpha",
                "Native shell",
                "created",
                "running",
                &["t2", "t3"],
            )],
        ),
        (
            "beta".into(),
            vec![task(
                "t5",
                "beta",
                "Review the cache change",
                "review",
                None,
            )],
            Vec::new(),
        ),
    ];
    schema_conversation(&mut seed);
    seed.settings = Some(settings_reply());
    seed
}

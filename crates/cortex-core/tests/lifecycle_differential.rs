//! Compare every pair in the independently exported TLC matrix with the
//! production policy or its actual transactional entry point. The reference
//! never selects a guard, supplies an evidence fact or predicts a refusal code.
mod support;
use cortex_core::{
    lifecycle::{
        self, completion, domain, event_tx,
        transition::task::{decide, Command},
        FoundationGuards, TaskMachine,
    },
    workspace, CoreError, CoreResult, Store, TaskState,
};
use serde_json::json;
use std::collections::BTreeMap;
use support::Project;
use TaskState::*;

const STATES: [TaskState; 15] = [
    Created,
    Planning,
    PlanReady,
    AnswerReady,
    Executing,
    Reviewing,
    Verifying,
    Reconciling,
    WaitingUser,
    Recovering,
    Blocked,
    Paused,
    Completed,
    Failed,
    Cancelled,
];
const SINGLE: [&str; 15] = [
    "START",
    "PAUSE",
    "INTERRUPT",
    "CANCEL",
    "REOPEN",
    "REOPEN_CLOSED",
    "REWORK",
    "CERTIFY",
    "CERTIFY_ANSWER",
    "COMPLETE_EMPTY",
    "BARRIER",
    "ASK",
    "TECHNICAL_PLANNING",
    "START_AUTHORIZED_VERIFICATION",
    "UPGRADE_PAUSE",
];
const PREFIX: [&str; 6] = [
    "GRAPH_",
    "REQUEST_",
    "DOMAIN_",
    "RESUME_",
    "RESUME_UNKNOWN_",
    "RESTORE_QUESTION_",
];

fn start(project: &Project, store: &Store) -> TaskState {
    store
        .write(|db| {
            db.execute(
                "INSERT INTO workspace_projects VALUES ('p',?,'owner','now',1)",
                [project.0.to_str().unwrap()],
            )?;
            Ok(())
        })
        .unwrap();
    let draft = workspace::create_draft(
        store,
        "p",
        "owner",
        &json!({
            "protocol":{"major":1,"minor":8},"requestId":"create","projectId":"p","actorId":"owner",
            "operation":"tasks.create","target":"p","expectedVersion":"0","ownerEpoch":null,
            "payload":{"description":"Lifecycle comparison","checkout":{"kind":"main"}}
        }),
    )
    .unwrap()
    .receipt;
    let started = workspace::start_native(store,"p","owner",&json!({
        "protocol":{"major":1,"minor":8},"requestId":"start","projectId":"p","actorId":"owner",
        "operation":"tasks.start","target":draft["target"],"expectedVersion":"1","ownerEpoch":null,"payload":{}
    })).unwrap();
    let task = started["task"].as_str().unwrap();
    store.read(|db| Ok(domain::task_tx(db, task)?.0)).unwrap()
}

fn state(record: &str) -> TaskState {
    record
        .parse()
        .unwrap_or_else(|_| panic!("unknown state {record}"))
}

fn run(project: &Project, store: &Store, source: TaskState, action: &str) -> Option<TaskState> {
    // Pure commands are called exactly as the production adapters invoke them.
    // In particular, a graph edge can exist while an unevidenced request fails.
    if let Some(name) = action.strip_prefix("GRAPH_") {
        let target = state(name);
        return lifecycle::allowed(source, target).then_some(target);
    }
    if let Some(name) = action.strip_prefix("DOMAIN_") {
        return decide(source, Command::Advance(state(name)));
    }
    if let Some(name) = action.strip_prefix("RESTORE_QUESTION_") {
        return decide(source, Command::RestoreQuestion(state(name)));
    }
    let pure = match action {
        "START" => {
            return if source == Created {
                Some(start(project, store))
            } else {
                decide(source, Command::Start)
            }
        }
        "REWORK" => Some(Command::Rework),
        "CERTIFY" => Some(Command::Certify),
        "ASK" => Some(Command::Ask),
        "TECHNICAL_PLANNING" => Some(Command::TechnicalPlanning),
        "START_AUTHORIZED_VERIFICATION" => Some(Command::StartAuthorizedVerification),
        "UPGRADE_PAUSE" => Some(Command::UpgradePause),
        _ => None,
    };
    if let Some(command) = pure {
        return decide(source, command);
    }

    // Each transaction starts with independent durable state. Seeding the
    // phase is not an assertion that any production evidence was obtained.
    let task = format!("case_{}_{action}", source.as_str());
    let owner = TaskMachine::new(store)
        .create(&task, "Compare phases", "owner")
        .unwrap();
    let resume = action.strip_prefix("RESUME_");
    let (version,cursor)=store.write(|db|{
        db.execute("UPDATE runtime_tasks SET state=? WHERE task_id=?", (source.as_str(),&task))?;
        if let Some(saved)=resume {
            let previous=state(saved.strip_prefix("UNKNOWN_").unwrap_or(saved));
            event_tx(db,&task,"OWNER_TASK_PAUSED",json!({
                "previous":previous,"resumeState":previous,"initiator":"owner",
                "blocker":null,"questionIds":[],"waitIds":[]
            }))?;
            if saved.starts_with("UNKNOWN_") {
                db.execute("UPDATE runtime_tasks SET blocker='native_session_outcome_unknown' WHERE task_id=?",[&task])?;
            }
        }
        if action=="REOPEN_CLOSED" {
            event_tx(db,&task,"OWNER_TASK_RESOLVED",json!({}))?;
        }
        if action=="CERTIFY_ANSWER" {
            db.execute("UPDATE runtime_tasks SET synthesis='Retained answer' WHERE task_id=?",[&task])?;
            event_tx(db,&task,"ANSWER_SUBMITTED",json!({"text":"Retained answer"}))?;
        }
        let cursor:i64=db.query_row("SELECT max(id) FROM runtime_events WHERE task_id=?",[&task],|r|r.get(0))?;
        Ok((domain::pause_version_tx(db,&task)?,cursor))
    }).unwrap();
    let result: CoreResult<()> = if let Some(name) = action.strip_prefix("REQUEST_") {
        let target = state(name);
        TaskMachine::new(store)
            .transition(
                &task,
                &owner,
                "request",
                target,
                (target == Blocked).then_some("worker_failed"),
                &FoundationGuards,
            )
            .map(|_| ())
    } else {
        store.write(|db| match action {
            "CANCEL" => domain::cancel_task_tx(db, &task, "cancelled"),
            "INTERRUPT" => domain::interrupt_tx(db, &task),
            "REOPEN" | "REOPEN_CLOSED" => domain::reopen_tx(db, &task).map(|_| ()),
            "BARRIER" => {
                domain::native_recovery_required_tx(db, &task, "native_session_outcome_unknown")
            }
            "COMPLETE_EMPTY" | "CERTIFY_ANSWER" => {
                completion::complete_tx(db, &task, &Default::default())
            }
            "PAUSE" => {
                domain::owner_pause_tx(db, &task, &owner, "pause", false, version).map(|_| ())
            }
            _ if resume.is_some() => {
                domain::owner_pause_tx(db, &task, &owner, "resume", true, version).map(|_| ())
            }
            _ => panic!("unhandled action {action}"),
        })
    };
    let (after, written) = store
        .read(|db| {
            let written: i64 = db.query_row(
                "SELECT count(*) FROM runtime_events WHERE task_id=? AND id>?",
                (&task, cursor),
                |r| r.get(0),
            )?;
            Ok((domain::task_tx(db, &task)?.0, written))
        })
        .unwrap();
    match result {
        Ok(()) => {
            if source != after {
                assert!(written > 0, "{source:?} {action} changed without an event");
            }
            Some(after)
        }
        Err(CoreError::Refused(code) | CoreError::CompletionGap { code, .. })
            if matches!(
                code,
                "task_paused"
                    | "invalid_state_transition"
                    | "completion_domain_unavailable"
                    | "execution_baseline_required"
                    | "task_not_resumable"
                    | "already_paused"
                    | "task_not_paused"
                    | "invalid_pause_record"
                    | "completion_not_expected"
                    | "completion_synthesis_or_blocker"
                    | "completion_nodes_incomplete"
                    | "completion_review_missing"
            ) =>
        {
            assert_eq!(
                (after, written),
                (source, 0),
                "{source:?} {action} refused with effects"
            );
            None
        }
        Err(error) => panic!("{source:?} {action} unexpectedly failed: {error:?}"),
    }
}

#[test]
fn task_lifecycle_matches_tlc_reference() {
    let mut reference = BTreeMap::new();
    for line in include_str!("../../../docs/project/spec/Lifecycle.tsv").lines() {
        let fields: Vec<_> = line.split('\t').collect();
        let [from, action, to] = fields.as_slice() else {
            panic!("malformed lifecycle reference")
        };
        let expected = (*to != "REJECT").then(|| state(to));
        assert!(
            reference.insert((*from, *action), expected).is_none(),
            "duplicate {line}"
        );
    }
    let actions: Vec<_> = SINGLE
        .iter()
        .map(|s| s.to_string())
        .chain(PREFIX.iter().flat_map(|prefix| {
            STATES
                .iter()
                .map(move |phase| format!("{prefix}{}", phase.as_str()))
        }))
        .collect();
    assert_eq!(reference.len(), STATES.len() * actions.len());
    let project = Project::new();
    let store = project.open();
    for source in STATES {
        for action in &actions {
            let expected = reference
                .remove(&(source.as_str(), action.as_str()))
                .unwrap_or_else(|| panic!("missing {source:?} {action}"));
            assert_eq!(
                run(&project, &store, source, action),
                expected,
                "{source:?} {action}"
            );
        }
    }
    assert!(reference.is_empty());
}

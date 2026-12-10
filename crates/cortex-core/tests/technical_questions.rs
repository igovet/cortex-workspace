//! Fewer owner questions: a technical question the coordinator marked and
//! recommended is decided by the runtime and recorded; consents and product
//! decisions are still asked; several questions go out as one batch; an equivalent
//! pending question is never opened twice.
mod support;
use cortex_core::{
    lifecycle::{domain, skill_proposals, TaskMachine},
    workspace::{self, NativeExecutionPolicy},
    Store, TaskState,
};
use serde_json::{json, Value};
use support::Project;

fn started() -> (Project, Store, String) {
    let p = Project::new();
    let s = p.open();
    s.write(|db| {
        db.execute(
            "INSERT INTO workspace_projects VALUES ('p',?,'owner','now',1)",
            [p.0.to_str()],
        )?;
        Ok(())
    })
    .unwrap();
    let draft = workspace::create_draft(
        &s,
        "p",
        "owner",
        &json!({
        "protocol":{"major":1,"minor":8},"requestId":"draft","projectId":"p","actorId":"owner",
        "operation":"tasks.create","target":"p","expectedVersion":"0","ownerEpoch":null,
        "payload":{"description":"Implement the change","checkout":{"kind":"main"}}}),
    )
    .unwrap()
    .receipt;
    let start = json!({"protocol":{"major":1,"minor":8},"requestId":"start","projectId":"p","actorId":"owner",
        "operation":"tasks.start","target":draft["target"],"expectedVersion":draft["entityVersion"],"ownerEpoch":null,"payload":{}});
    let receipt = workspace::start_native_input_with_policy(
        &s,
        "p",
        "owner",
        &start,
        None,
        None,
        Some(NativeExecutionPolicy::AutomaticContinuation),
    )
    .unwrap();
    let task = receipt["task"].as_str().unwrap().to_owned();
    (p, s, task)
}

fn events(s: &Store, task: &str, kind: &str) -> Vec<Value> {
    s.read(|db| {
        let mut q = db.prepare(
            "SELECT payload_json FROM runtime_events WHERE task_id=? AND type=? ORDER BY id",
        )?;
        let rows = q
            .query_map((task, kind), |r| r.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows
            .iter()
            .map(|r| serde_json::from_str(r).unwrap())
            .collect())
    })
    .unwrap()
}

fn open_questions(s: &Store, task: &str) -> i64 {
    s.read(|db| {
        Ok(db.query_row(
            "SELECT count(*) FROM pending_questions WHERE task_id=? AND status='open'",
            [task],
            |r| r.get(0),
        )?)
    })
    .unwrap()
}

fn planning(s: &Store, task: &str) {
    s.write(|db| {
        db.execute(
            "UPDATE runtime_tasks SET state='PLANNING' WHERE task_id=?",
            [task],
        )?;
        Ok(())
    })
    .unwrap();
}

fn ask(
    s: &Store,
    p: &Project,
    task: &str,
    key: &str,
    args: Value,
) -> cortex_core::CoreResult<Value> {
    s.write(|db| skill_proposals::request(db, &p.0, task, "coord", key, &args))
}

const TECH: &str = "Run the full Storybook suite before closing?";

fn tech_args() -> Value {
    json!({"question":TECH,"options":["Run the full suite","Skip it"],"recommended":2,"decision_kind":"technical"})
}

#[test]
fn a_recommended_technical_question_is_decided_and_recorded_not_asked() {
    let p = Project::new();
    let s = p.open();
    TaskMachine::new(&s).create("t", "goal", "owner").unwrap();
    planning(&s, "t");
    let reply = ask(&s, &p, "t", "q1", tech_args()).unwrap();
    assert_eq!(reply["outcome"], "decided_by_runtime");
    assert_eq!(reply["decisions"][0]["answer"], "Skip it");
    assert_eq!(open_questions(&s, "t"), 0);
    s.read(|db| {
        assert_eq!(domain::task_tx(db, "t")?.0, TaskState::Planning);
        Ok(())
    })
    .unwrap();
    let recorded = events(&s, "t", skill_proposals::TECHNICAL_DECIDED);
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0]["chosen"], "Skip it");
    assert_eq!(recorded[0]["chosen_position"], 2);
    assert_eq!(
        recorded[0]["reason"],
        "technical_decision_recommended_option"
    );
    assert_eq!(recorded[0]["automatic"], false);
    assert!(events(&s, "t", "USER_QUESTION_REQUESTED").is_empty());
}

#[test]
fn an_automatic_task_does_not_stop_for_a_technical_question() {
    let (p, s, task) = started();
    planning(&s, &task);
    let reply = ask(&s, &p, &task, "q1", tech_args()).unwrap();
    assert_eq!(reply["outcome"], "decided_by_runtime");
    assert_eq!(open_questions(&s, &task), 0);
    s.read(|db| {
        assert_eq!(domain::task_tx(db, &task)?.0, TaskState::Planning);
        Ok(())
    })
    .unwrap();
    assert_eq!(
        events(&s, &task, skill_proposals::TECHNICAL_DECIDED)[0]["automatic"],
        true
    );
}

#[test]
fn consents_and_unmarked_questions_are_still_asked() {
    for (i, args) in [
        json!({"question":"Install the missing tool with sudo?","options":["Yes, use sudo","No"],"recommended":2,"decision_kind":"technical"}),
        json!({"question":"Удалить старые файлы проекта?","options":["Удалить","Оставить"],"recommended":2,"decision_kind":"technical"}),
        json!({"question":TECH,"options":["Run the full suite","Skip it"],"recommended":2}),
    ]
    .into_iter()
    .enumerate()
    {
        let p = Project::new();
        let s = p.open();
        TaskMachine::new(&s).create("t", "goal", "owner").unwrap();
        planning(&s, "t");
        let reply = ask(&s, &p, "t", &format!("q{i}"), args).unwrap();
        assert_eq!(reply["state"], "WAITING_USER", "case {i}");
        assert_eq!(open_questions(&s, "t"), 1, "case {i}");
        assert!(events(&s, "t", skill_proposals::TECHNICAL_DECIDED).is_empty(), "case {i}");
    }
}

#[test]
fn open_questions_are_grouped_into_one_batch_and_only_technical_members_are_decided() {
    let p = Project::new();
    let s = p.open();
    TaskMachine::new(&s).create("t", "goal", "owner").unwrap();
    planning(&s, "t");
    let reply = ask(&s, &p, "t", "q1", json!({"questions":[
        {"question":TECH,"options":["Run the full suite","Skip it"],"recommended":1,"decision_kind":"technical"},
        {"question":"Which design direction should we take?","options":["Compact","Spacious"],"recommended":1,"topic":"Design"},
        {"question":"Which tone should the text have?","options":["Formal","Friendly"],"recommended":2,"topic":"Tone"}
    ]}))
    .unwrap();
    assert_eq!(reply["state"], "WAITING_USER");
    assert_eq!(reply["question_ids"].as_array().unwrap().len(), 2);
    assert!(reply["batch_id"].is_string());
    assert_eq!(
        reply["decided_by_runtime"][0]["answer"],
        "Run the full suite"
    );
    assert_eq!(open_questions(&s, "t"), 2);
    assert_eq!(events(&s, "t", "QUESTION_BATCH_CREATED").len(), 1);
    assert_eq!(events(&s, "t", skill_proposals::TECHNICAL_DECIDED).len(), 1);
}

#[test]
fn an_equivalent_question_is_not_opened_while_one_is_pending() {
    let p = Project::new();
    let s = p.open();
    TaskMachine::new(&s).create("t", "goal", "owner").unwrap();
    planning(&s, "t");
    let args = json!({"question":"Which design direction should we take?","options":["Compact","Spacious"],"recommended":1});
    ask(&s, &p, "t", "q1", args.clone()).unwrap();
    assert_eq!(open_questions(&s, "t"), 1);
    assert!(ask(&s, &p, "t", "q2", args).is_err());
    assert_eq!(open_questions(&s, "t"), 1);
}

//! A worker question declared technical with a recommended option is decided by
//! the runtime through the shared safety guard; without a recommendation, with
//! safety wording or in a mixed batch it is not decided and takes the
//! coordinator consultation instead of reaching the owner.
mod support;
use cortex_core::lifecycle::{skill_proposals, waits, waits::QuestionForm, TaskMachine};
use serde_json::{json, Value};
use support::Project;

fn form(question: &str, recommended: Option<usize>) -> QuestionForm {
    let mut options = vec![
        json!({"label":"Run the full suite"}),
        json!({"label":"Skip it"}),
    ];
    if let Some(position) = recommended {
        options[position - 1]["recommended"] = json!(true);
    }
    QuestionForm {
        question: question.to_owned(),
        description: None,
        options,
    }
}

fn run(
    forms: &[QuestionForm],
    technical: &[bool],
    key: &str,
) -> (Project, cortex_core::Store, Option<Value>) {
    let p = Project::new();
    let s = p.open();
    TaskMachine::new(&s).create("t", "goal", "owner").unwrap();
    s.write(|db| {
        db.execute(
            "UPDATE runtime_tasks SET state='EXECUTING' WHERE task_id='t'",
            [],
        )?;
        Ok(())
    })
    .unwrap();
    let topics = vec![None; forms.len()];
    let result = s
        .write(|db| {
            waits::decide_worker_technical_tx(db, "t", "ch", key, forms, &topics, technical)
        })
        .unwrap();
    (p, s, result)
}

fn count(s: &cortex_core::Store, sql: &str, bind: &str) -> i64 {
    s.read(|db| Ok(db.query_row(sql, [bind], |r| r.get(0))?))
        .unwrap()
}

#[test]
fn a_recommended_technical_worker_question_is_decided_and_recorded() {
    let (_p, s, result) = run(
        &[form("Run the full Storybook suite first?", Some(2))],
        &[true],
        "k1",
    );
    let result = result.expect("decided");
    assert_eq!(result["status"], "decided_by_runtime");
    assert_eq!(result["answers"][0]["answer"], "Skip it");
    assert_eq!(
        count(
            &s,
            "SELECT count(*) FROM runtime_events WHERE task_id='t' AND type=?",
            skill_proposals::TECHNICAL_DECIDED
        ),
        1
    );
    assert_eq!(
        count(
            &s,
            "SELECT count(*) FROM pending_questions WHERE task_id=? AND status='open'",
            "t"
        ),
        0
    );
    let payload: String = s
        .read(|db| {
            Ok(db.query_row(
                "SELECT payload_json FROM runtime_events WHERE type=?",
                [skill_proposals::TECHNICAL_DECIDED],
                |r| r.get(0),
            )?)
        })
        .unwrap();
    let payload: Value = serde_json::from_str(&payload).unwrap();
    assert_eq!(payload["asked_by"], "worker");
    assert_eq!(payload["chosen_position"], 2);
}

#[test]
fn a_retry_with_the_same_key_replays_the_decision_without_a_second_event() {
    let p = Project::new();
    let s = p.open();
    TaskMachine::new(&s).create("t", "goal", "owner").unwrap();
    let forms = [form("Run the full Storybook suite first?", Some(1))];
    for _ in 0..2 {
        let r = s
            .write(|db| {
                waits::decide_worker_technical_tx(db, "t", "ch", "k", &forms, &[None], &[true])
            })
            .unwrap();
        assert_eq!(r.unwrap()["answers"][0]["answer"], "Run the full suite");
    }
    assert_eq!(
        count(
            &s,
            "SELECT count(*) FROM runtime_events WHERE task_id='t' AND type=?",
            skill_proposals::TECHNICAL_DECIDED
        ),
        1
    );
}

#[test]
fn without_a_recommendation_or_a_marker_the_question_is_left_for_the_coordinator() {
    let (_p, s, none) = run(
        &[form("Run the full Storybook suite first?", None)],
        &[true],
        "k1",
    );
    assert!(none.is_none());
    assert_eq!(
        count(
            &s,
            "SELECT count(*) FROM runtime_events WHERE task_id='t' AND type=?",
            skill_proposals::TECHNICAL_DECIDED
        ),
        0
    );
    assert_eq!(
        count(
            &s,
            "SELECT count(*) FROM pending_questions WHERE task_id=? AND status='open'",
            "t"
        ),
        0
    );
    let (_p, _s, unmarked) = run(
        &[form("Run the full Storybook suite first?", Some(1))],
        &[false],
        "k2",
    );
    assert!(unmarked.is_none());
    let (_p, _s, mixed) = run(
        &[
            form("Run the full Storybook suite first?", Some(1)),
            form("Retry the flaky test once?", Some(1)),
        ],
        &[true, false],
        "k3",
    );
    assert!(mixed.is_none());
}

#[test]
fn safety_worded_worker_questions_are_never_decided() {
    for question in [
        "Install the missing tool with sudo?",
        "Удалить старые файлы проекта?",
        "Deploy the fix to production?",
    ] {
        let (_p, s, result) = run(&[form(question, Some(2))], &[true], "k");
        assert!(result.is_none(), "{question}");
        assert_eq!(
            count(
                &s,
                "SELECT count(*) FROM runtime_events WHERE task_id='t' AND type=?",
                skill_proposals::TECHNICAL_DECIDED
            ),
            0
        );
    }
}

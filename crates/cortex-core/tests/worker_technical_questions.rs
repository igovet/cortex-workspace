//! Forwarded worker questions stay open. Only an owner-enabled deadline can
//! apply recommendations after the coordinator has forwarded them.
mod support;
use cortex_core::lifecycle::{
    skill_proposals,
    waits::{technical_timeout, QuestionForm},
    TaskMachine,
};
use serde_json::json;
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

fn forwarded(forms: &[QuestionForm], technical: &[bool]) -> bool {
    let p = Project::new();
    let s = p.open();
    TaskMachine::new(&s).create("t", "goal", "owner").unwrap();
    s.write(|db| {
        db.execute("UPDATE runtime_tasks SET state='EXECUTING' WHERE task_id='t'", [])?;
        for (index, form) in forms.iter().enumerate() {
            db.execute(
                "INSERT INTO pending_questions(id,task_id,assignment_ref,dedup_key,text,options_json,status,created_at)
                 VALUES (?,'t','a',?,?,?,'open',?)",
                (format!("pq_{index}"), format!("ch:key:{index}"), &form.question,
                 json!(form.options).to_string(), cortex_core::now()),
            )?;
        }
        let mark = |channel| technical_timeout::mark_opened_worker_tx(db, "t", channel, "key", forms, technical);
        assert!(!mark("another-channel")?);
        let marked = mark("ch")?;
        assert!(!mark("ch")?);
        assert_eq!(technical_timeout::sweep_tx(db, "t", None, 1_800_000_000_000)?, technical_timeout::Sweep::Idle);
        assert_eq!(
            db.query_row("SELECT count(*) FROM pending_questions WHERE status='open'", [], |r| r.get::<_,i64>(0))?,
            forms.len() as i64
        );
        for (event, expected) in [(technical_timeout::PENDING, i64::from(marked)), (skill_proposals::TECHNICAL_DECIDED, 0)] {
            assert_eq!(db.query_row("SELECT count(*) FROM runtime_events WHERE type=?", [event], |r| r.get::<_,i64>(0))?, expected);
        }
        Ok(marked)
    }).unwrap()
}

#[test]
fn a_recommended_worker_question_is_eligible_for_timeout_only_after_forwarding() {
    assert!(forwarded(
        &[form("Run the full Storybook suite first?", Some(2))],
        &[true]
    ));
}

#[test]
fn missing_recommendation_or_marker_excludes_the_whole_batch() {
    assert!(!forwarded(
        &[form("Run the full Storybook suite first?", None)],
        &[true]
    ));
    assert!(!forwarded(
        &[form("Run the full Storybook suite first?", Some(1))],
        &[false]
    ));
    assert!(!forwarded(
        &[
            form("Run the full Storybook suite first?", Some(1)),
            form("Retry the flaky test once?", Some(1))
        ],
        &[true, false]
    ));
}

#[test]
fn safety_worded_worker_questions_are_never_decided() {
    for question in [
        "Install the missing tool with sudo?",
        "Удалить старые файлы проекта?",
        "Deploy the fix to production?",
    ] {
        assert!(
            !forwarded(&[form(question, Some(2))], &[true]),
            "{question}"
        );
    }
}

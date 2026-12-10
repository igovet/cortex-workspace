//! The optional technical question timeout: a fully technical, recommended and
//! guard-safe question still open for the owner is decided with its
//! recommendation after the owner's minutes; nothing else ever is.
mod support;
use cortex_core::{
    lifecycle::{
        domain, skill_proposals,
        waits::{
            self,
            technical_timeout::{self, Sweep},
            QuestionForm,
        },
        TaskMachine,
    },
    Store, TaskState,
};
use serde_json::{json, Value};
use support::Project;

const T0: i64 = 1_800_000_000_000;
const MINUTE: i64 = 60_000;
const TECH: &str = "Run the full Storybook suite before closing?";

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

/// An open coordinator question for the owner (asked without the technical marker).
fn open(p: &Project, s: &Store, question: &str) -> String {
    TaskMachine::new(s).create("t", "goal", "owner").unwrap();
    s.write(|db| {
        db.execute(
            "UPDATE runtime_tasks SET state='PLANNING' WHERE task_id='t'",
            [],
        )?;
        Ok(())
    })
    .unwrap();
    let args =
        json!({"question":question,"options":["Run the full suite","Skip it"],"recommended":2});
    let reply = s
        .write(|db| skill_proposals::request(db, &p.0, "t", "coord", "q1", &args))
        .unwrap();
    assert_eq!(reply["state"], "WAITING_USER");
    reply["question_id"].as_str().unwrap().to_owned()
}

fn mark(s: &Store, id: &str, question: &str, recommended: Option<usize>, technical: bool) -> bool {
    s.write(|db| {
        technical_timeout::mark_open_tx(
            db,
            "t",
            "k",
            &[id.to_owned()],
            &[form(question, recommended)],
            &[technical],
        )
    })
    .unwrap()
}

fn sweep(s: &Store, minutes: Option<u64>, at: i64) -> Sweep {
    s.write(|db| technical_timeout::sweep_tx(db, "t", minutes, at))
        .unwrap()
}

fn events(s: &Store, kind: &str) -> Vec<Value> {
    s.read(|db| {
        let mut q = db.prepare(
            "SELECT payload_json FROM runtime_events WHERE task_id='t' AND type=? ORDER BY id",
        )?;
        let rows = q
            .query_map([kind], |r| r.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows
            .iter()
            .map(|r| serde_json::from_str(r).unwrap())
            .collect())
    })
    .unwrap()
}

fn status(s: &Store, id: &str) -> (String, Option<String>) {
    s.read(|db| {
        Ok(db.query_row(
            "SELECT status,answer_text FROM pending_questions WHERE id=?",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?)
    })
    .unwrap()
}

#[test]
fn the_recommendation_is_applied_once_the_deadline_passes() {
    let p = Project::new();
    let s = p.open();
    let id = open(&p, &s, TECH);
    assert!(mark(&s, &id, TECH, Some(2), true));
    assert_eq!(
        sweep(&s, Some(30), T0),
        Sweep::Waiting {
            deadline_ms: T0 + 30 * MINUTE
        }
    );
    assert_eq!(
        sweep(&s, Some(30), T0 + 30 * MINUTE - 1),
        Sweep::Waiting {
            deadline_ms: T0 + 30 * MINUTE
        }
    );
    assert_eq!(status(&s, &id).0, "open");
    assert_eq!(sweep(&s, Some(30), T0 + 30 * MINUTE), Sweep::Decided(1));
    assert_eq!(status(&s, &id), ("answered".into(), Some("Skip it".into())));
    let decided = events(&s, skill_proposals::TECHNICAL_DECIDED);
    assert_eq!(decided.len(), 1);
    assert_eq!(decided[0]["reason"], "owner_timeout");
    assert_eq!(decided[0]["chosen"], "Skip it");
    assert_eq!(decided[0]["timeout_minutes"], 30);
    assert_eq!(decided[0]["question_id"], id.as_str());
    s.read(|db| {
        assert_eq!(domain::task_tx(db, "t")?.0, TaskState::Planning);
        Ok(())
    })
    .unwrap();
    assert_eq!(events(&s, "NATIVE_COORDINATOR_RELAUNCH_REQUIRED").len(), 1);
    // Nothing is decided twice.
    assert_eq!(sweep(&s, Some(30), T0 + 90 * MINUTE), Sweep::Idle);
    assert_eq!(events(&s, skill_proposals::TECHNICAL_DECIDED).len(), 1);
}

#[test]
fn nothing_happens_while_the_setting_is_off() {
    let p = Project::new();
    let s = p.open();
    let id = open(&p, &s, TECH);
    assert!(mark(&s, &id, TECH, Some(2), true));
    assert_eq!(sweep(&s, None, T0 + 10_000 * MINUTE), Sweep::Idle);
    assert_eq!(sweep(&s, Some(0), T0 + 10_000 * MINUTE), Sweep::Idle);
    assert!(events(&s, technical_timeout::ARMED).is_empty());
    assert_eq!(status(&s, &id).0, "open");
}

#[test]
fn product_unsafe_unrecommended_and_mixed_questions_are_never_marked_or_applied() {
    let cases: [(&str, Option<usize>, bool); 4] = [
        ("Install the missing tool with sudo?", Some(2), true),
        ("Удалить старые файлы проекта?", Some(2), true),
        (TECH, None, true),
        (TECH, Some(2), false),
    ];
    for (i, (question, recommended, technical)) in cases.into_iter().enumerate() {
        let p = Project::new();
        let s = p.open();
        let id = open(&p, &s, question);
        assert!(!mark(&s, &id, question, recommended, technical), "case {i}");
        assert_eq!(sweep(&s, Some(1), T0), Sweep::Idle, "case {i}");
        assert_eq!(
            sweep(&s, Some(1), T0 + 1_000 * MINUTE),
            Sweep::Idle,
            "case {i}"
        );
        assert_eq!(status(&s, &id).0, "open", "case {i}");
        assert!(
            events(&s, skill_proposals::TECHNICAL_DECIDED).is_empty(),
            "case {i}"
        );
    }
    // One technical member does not make a mixed batch eligible.
    let p = Project::new();
    let s = p.open();
    let id = open(&p, &s, TECH);
    let marked = s
        .write(|db| {
            technical_timeout::mark_open_tx(
                db,
                "t",
                "k",
                &[id.clone(), "pq_other".to_owned()],
                &[
                    form(TECH, Some(2)),
                    form("Pick the storage engine?", Some(2)),
                ],
                &[true, false],
            )
        })
        .unwrap();
    assert!(!marked);
}

#[test]
fn a_restart_keeps_the_recorded_deadline() {
    let p = Project::new();
    let id = {
        let s = p.open();
        let id = open(&p, &s, TECH);
        assert!(mark(&s, &id, TECH, Some(2), true));
        assert_eq!(
            sweep(&s, Some(20), T0),
            Sweep::Waiting {
                deadline_ms: T0 + 20 * MINUTE
            }
        );
        id
    };
    let s = p.open();
    // The reopened store does not restart the clock from the later observation.
    assert_eq!(
        sweep(&s, Some(20), T0 + 19 * MINUTE),
        Sweep::Waiting {
            deadline_ms: T0 + 20 * MINUTE
        }
    );
    assert_eq!(sweep(&s, Some(20), T0 + 20 * MINUTE), Sweep::Decided(1));
    assert_eq!(events(&s, technical_timeout::ARMED).len(), 1);
    assert_eq!(status(&s, &id).0, "answered");
}

#[test]
fn an_owner_answer_before_the_deadline_wins() {
    let p = Project::new();
    let s = p.open();
    let id = open(&p, &s, TECH);
    assert!(mark(&s, &id, TECH, Some(2), true));
    assert_eq!(
        sweep(&s, Some(10), T0),
        Sweep::Waiting {
            deadline_ms: T0 + 10 * MINUTE
        }
    );
    let answered = s
        .write(|db| {
            waits::answer_selected_tx(db, "t", &id, "Run the full suite", "text", None, Some(0))
        })
        .unwrap();
    assert!(answered);
    assert_eq!(sweep(&s, Some(10), T0 + 60 * MINUTE), Sweep::Idle);
    assert_eq!(
        status(&s, &id),
        ("answered".into(), Some("Run the full suite".into()))
    );
    assert!(events(&s, skill_proposals::TECHNICAL_DECIDED).is_empty());
}

#[test]
fn a_changed_setting_or_question_resets_the_timer() {
    let p = Project::new();
    let s = p.open();
    let id = open(&p, &s, TECH);
    assert!(mark(&s, &id, TECH, Some(2), true));
    assert_eq!(
        sweep(&s, Some(10), T0),
        Sweep::Waiting {
            deadline_ms: T0 + 10 * MINUTE
        }
    );
    // A new number of minutes starts again from the observation that sees it.
    assert_eq!(
        sweep(&s, Some(60), T0 + 5 * MINUTE),
        Sweep::Waiting {
            deadline_ms: T0 + 65 * MINUTE
        }
    );
    assert_eq!(
        sweep(&s, Some(60), T0 + 64 * MINUTE),
        Sweep::Waiting {
            deadline_ms: T0 + 65 * MINUTE
        }
    );
    // The question text changing makes the record stale: it is not applied.
    s.write(|db| {
        db.execute(
            "UPDATE pending_questions SET text='Something else entirely?' WHERE id=?",
            [&id],
        )?;
        Ok(())
    })
    .unwrap();
    assert_eq!(sweep(&s, Some(60), T0 + 1_000 * MINUTE), Sweep::Idle);
    assert_eq!(status(&s, &id).0, "open");
}

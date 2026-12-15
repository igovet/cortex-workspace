mod support;

use cortex_core::{
    channels::{self, Principal},
    lifecycle::{plan, TaskMachine},
    strategy::{self, Mode},
};
use serde_json::json;
use support::Project;

#[test]
fn coordinator_selects_each_depth_for_the_same_low_risk_work() {
    for (requested, expected) in [
        ("fast", Mode::Fast),
        ("collaborative", Mode::Collaborative),
        ("deep", Mode::Deep),
    ] {
        let project = Project::new();
        let store = project.open();
        let owner = TaskMachine::new(&store)
            .create("t", "Update the guide", "owner")
            .unwrap();
        let proposal = json!({
            "execution_mode":requested,
            "tasks":[{"id":"guide","role":"general","competencies":["documentation"],
                "objective":"Update the guide","scope":["docs/guide.md"],
                "model":"auto","dependencies":[],"delivers":["guide"]}],
            "outcomes":[{"id":"guide","statement":"The guide is updated"}],
            "verification":[["cargo","test"]]
        });
        store
            .write(|db| {
                db.execute(
                    "UPDATE runtime_tasks SET state='PLANNING' WHERE task_id='t'",
                    [],
                )?;
                let channel = channels::issue_tx(db, "t", &owner, Principal::Coordinator)?;
                plan::accept_tx(db, "t", &channel.channel_id, "submit", &proposal)?;
                Ok(())
            })
            .unwrap();
        drop(store);
        let reopened = project.open();
        reopened
            .read(|db| {
                let risk: String = db.query_row(
                    "SELECT json_extract(payload_json,'$.strategy.planned_risk')
                     FROM runtime_events WHERE task_id='t' AND type='PLAN_ACCEPTED'",
                    [],
                    |row| row.get(0),
                )?;
                assert_eq!(risk, "low");
                assert_eq!(strategy::current_mode(db, "t")?, Some(expected));
                Ok(())
            })
            .unwrap();
    }
}

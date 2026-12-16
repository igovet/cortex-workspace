mod support;

use cortex_core::{
    channels::{authenticate, issue_tx, Principal},
    lifecycle::{event_tx, worker_results, TaskMachine},
};
use serde_json::json;
use support::Project;

#[test]
fn worker_result_batches_keep_their_boundary_and_coordinator_authority() {
    let project = Project::new();
    let store = project.open();
    let owner = TaskMachine::new(&store)
        .create("t", "goal", "owner")
        .unwrap();
    store.write(|db| {
        db.execute("UPDATE runtime_tasks SET state='EXECUTING',revision=1 WHERE task_id='t'", [])?;
        db.execute_batch(
            "INSERT INTO runtime_nodes
             (task_id,revision,node_id,role,objective,dependencies_json,scope_json,stage,status,assignment_ref)
             VALUES ('t',1,'first','worker-explorer','First','[]','[]','execution','completed','first-attempt'),
                    ('t',1,'second','worker-explorer','Second','[]','[]','execution','completed','second-attempt'),
                    ('t',1,'running','worker-explorer','Independent','[]','[]','execution','running','running-attempt');",
        )?;
        let completed = |assignment, report| event_tx(db, "t", "WORKER_COMPLETED",
            json!({"assignment_ref":assignment,"result":{"report_ref":report}}));
        let first = completed("first-attempt", "first-report")?;
        let first_batch = worker_results::pending(db, "t", 1)?.unwrap();
        assert_eq!((first_batch.after, first_batch.through), (0, first));

        let second = completed("second-attempt", "second-report")?;
        let channel = issue_tx(db, "t", &owner, Principal::WorkerResults {
            revision: 1, after: 0, through: first,
        })?;
        let identity = authenticate(db, &channel.channel_id, channel.secret(), false)?;
        assert_eq!(identity.stage.as_deref(), Some("active_steering"));
        let attempt_action = |name, source, additional: serde_json::Value| {
            let mut args = json!({"source_request":source,"request_key":"change"});
            args.as_object_mut().unwrap().extend(additional.as_object().unwrap().clone());
            cortex_core::lifecycle::steering::active_action_tx(db, &identity, &channel.channel_id, name, &args)
                .unwrap_err().code()
        };
        assert_eq!(attempt_action("steer_worker", worker_results::source(first), json!({})),
            "active_steering_source_not_handed");
        assert_eq!(attempt_action("steer_plan", worker_results::source(second), json!({})),
            "active_steering_source_not_handed");
        assert_eq!(attempt_action("steer_plan", worker_results::source(first), json!({"plan":{}})),
            "worker_results_require_targeted_plan");
        assert!(issue_tx(db, "t", &owner, Principal::WorkerResults {
            revision: 1, after: 0, through: second,
        }).is_err());

        event_tx(db, "t", worker_results::SETTLED_EVENT, json!({
            "channel_id":channel.channel_id,"revision":1,"after":0,"through":first
        }))?;
        let next = worker_results::pending(db, "t", 1)?.unwrap();
        assert_eq!((next.after, next.through), (first, second));
        assert_eq!(next.reports.len(), 1);
        assert_eq!(next.reports[0]["report_ref"], "second-report");

        db.execute("UPDATE runtime_tasks SET state='PLANNING',revision=2 WHERE task_id='t'", [])?;
        assert!(authenticate(db, &channel.channel_id, channel.secret(), false).is_err());
        assert!(worker_results::pending(db, "t", 1)?.is_none());
        Ok(())
    }).unwrap();
}

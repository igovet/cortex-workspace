//! The queries that run on a timer or on every wake of a project (the liveness check, the
//! technical question timeout, the orphaned command check) must be bounded by an index. On a
//! store with many closed tasks and many events none of them may scan a large table.
mod support;

use cortex_core::lifecycle::{liveness, waits::technical_timeout, TaskMachine};
use support::Project;

/// Every periodic or background statement, with the tables it must never scan.
fn statements() -> Vec<(&'static str, String)> {
    let orphans = "SELECT task_id,actor,request_key,json_extract(result_json,'$.tool_call_ref') FROM runtime_requests
        WHERE operation IN ('command_run','outside_command','project_git') AND (operation!='project_git' OR json_type(result_json,'$.checkout')='object') AND json_extract(result_json,'$.settled') IS NOT 1
        AND json_extract(result_json,'$.complete') IS NOT 1 ORDER BY rowid";
    let handled = "SELECT task_id,actor,request_key,result_json FROM runtime_requests
        WHERE operation IN ('command_run','outside_command','project_git') AND (operation!='project_git' OR json_type(result_json,'$.checkout')='object')
        AND json_extract(result_json,'$.settled') IS NOT 1 AND json_type(result_json,'$.handle')='object'";
    let t = "'t0'";
    vec![
        ("liveness: active tasks", liveness::ACTIVE_TASKS_SQL.to_owned()),
        ("liveness: newest event", format!("SELECT CAST(strftime('%s',created_at) AS INTEGER) FROM runtime_events WHERE task_id={t} AND type<>'TASK_SCHEDULING_WATCHDOG' ORDER BY id DESC LIMIT 1")),
        ("watchdog: newest progress", format!("SELECT id,CAST(strftime('%s',created_at) AS INTEGER) FROM runtime_events WHERE task_id={t} AND type NOT IN ('TASK_SCHEDULING_WATCHDOG','NATIVE_TASK_CONTINUED') ORDER BY id DESC LIMIT 1")),
        ("watchdog: firings", format!("SELECT count(*) FROM runtime_events WHERE task_id={t} AND type='TASK_SCHEDULING_WATCHDOG' AND id>0")),
        ("watchdog: worker waits", format!("SELECT id,payload_json FROM runtime_events WHERE task_id={t} AND type='WORKER_WAIT_CHANGED' ORDER BY id")),
        ("liveness: last recovery", format!("SELECT CAST(strftime('%s',created_at) AS INTEGER) FROM runtime_events WHERE task_id={t} AND type='TASK_LIVENESS_RECOVERY' ORDER BY id DESC LIMIT 1")),
        ("liveness: attempts", format!("SELECT count(*) FROM runtime_events WHERE task_id={t} AND type='TASK_LIVENESS_RECOVERY' AND id>coalesce((SELECT max(id) FROM runtime_events WHERE task_id={t} AND type IN ('NATIVE_ATTEMPT_DELIVERY','WORKER_COMPLETED','PLAN_ACCEPTED')),0)")),
        ("liveness: graph", format!("SELECT node_id,status,assignment_ref,dependencies_json FROM runtime_nodes WHERE task_id={t} AND revision=1 ORDER BY rowid")),
        ("liveness: open question", format!("SELECT EXISTS(SELECT 1 FROM pending_questions WHERE task_id={t} AND status='open')")),
        ("technical timeout: tasks", technical_timeout::PENDING_TASKS_SQL.replace("?1", "'OWNER_QUESTION_TECHNICAL_PENDING'")),
        ("technical timeout: records", format!("SELECT id,payload_json FROM runtime_events WHERE task_id={t} AND type='OWNER_QUESTION_TECHNICAL_PENDING' ORDER BY id")),
        ("orphaned commands", orphans.to_owned()),
        ("command handles", handled.to_owned()),
    ]
}

#[test]
fn periodic_queries_never_scan_a_large_table() {
    let project = Project::new();
    let store = project.open();
    let machine = TaskMachine::new(&store);
    for n in 0..40 {
        machine.create(&format!("t{n}"), "Goal", "owner").unwrap();
    }
    store
        .write(|db| {
            db.execute_batch(
                "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<20000)
                 INSERT INTO runtime_events(task_id,type,actor,payload_json,created_at)
                   SELECT 't'||(i%40),'NATIVE_COMMAND_FINISHED','runtime','{\"receipt\":{\"tool_call_ref\":\"r'||i||'\"}}','2026-01-01T00:00:00+00:00' FROM n;
                 WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<20000)
                 INSERT INTO runtime_requests(task_id,request_key,actor,operation,digest,result_json)
                   SELECT 't'||(i%40),'k'||i,'a','command_run','d','{\"complete\":1}' FROM n;
                 UPDATE runtime_tasks SET state='COMPLETED' WHERE task_id!='t0';
                 UPDATE runtime_tasks SET state='EXECUTING' WHERE task_id='t0';",
            )?;
            // Statistics as a long-lived store has them: the planner must pick the indexes.
            db.execute_batch("ANALYZE")?;
            Ok(())
        })
        .unwrap();
    store
        .read(|db| {
            let mut bad = Vec::new();
            for (name, sql) in statements() {
                let mut q = db.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
                let plan: Vec<String> = q
                    .query_map([], |r| r.get::<_, String>(3))
                    .unwrap()
                    .map(|r| r.unwrap())
                    .collect();
                for line in &plan {
                    // One row per task, never per event, so a scan of these stays small.
                    let per_task = ["runtime_tasks", "task_owners", "pending_questions"]
                        .iter()
                        .any(|t| line == &format!("SCAN {t}"));
                    if line.starts_with("SCAN ")
                        && !line.contains("USING")
                        && !line.contains("CONSTANT ROW")
                        && !per_task
                    {
                        bad.push(format!("{name}: {line}"));
                    }
                }
            }
            assert!(bad.is_empty(), "full scans in periodic queries: {bad:#?}");
            Ok(())
        })
        .unwrap();
}

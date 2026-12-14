//! Evidence reader for the no-paid orchestration journeys. It reads settled
//! product rows; setup time and a stalled fixture's deadline are never samples.
use cortex_core::{observability, Store};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};

struct Event {
    id: i64,
    kind: String,
    time_us: i64,
    data: Value,
}

impl Event {
    fn evidence(&self) -> Value {
        json!({"id":self.id,"type":self.kind,"at_us":self.time_us})
    }
}

#[allow(dead_code)] // Used by native_desktop, absent from native_sessions.
pub(super) fn capture(
    scenario: &str,
    store: &Store,
    project: &str,
    workspace_task: &str,
    execution: &str,
    runtime_task: &str,
    owner_requests: &[&str],
) {
    capture_task(
        scenario,
        store,
        project,
        Some((workspace_task, execution)),
        runtime_task,
        owner_requests,
    )
}

#[allow(dead_code)] // Used by native_sessions, absent from native_desktop.
pub(super) fn capture_session_harness(
    scenario: &str,
    store: &Store,
    run_id: &str,
    runtime_task: &str,
    owner_requests: &[&str],
) {
    capture_task(scenario, store, run_id, None, runtime_task, owner_requests)
}

fn capture_task(
    scenario: &str,
    store: &Store,
    project: &str,
    workspace: Option<(&str, &str)>,
    runtime_task: &str,
    owner_requests: &[&str],
) {
    if std::env::var_os("CORTEX_ORCH_MEASURE").is_none() {
        return;
    }
    let timing = observability::task_timings(store, runtime_task).unwrap();
    let evidence = store
        .read(|db| {
            let state: String = match workspace {
                Some((task, execution)) => db.query_row(
                    "SELECT r.state FROM runtime_tasks r JOIN workspace_executions e
                       ON r.task_id=e.runtime_task_id JOIN workspace_tasks w ON w.task_id=e.task_id
                     WHERE w.project_id=? AND e.task_id=? AND e.execution_id=? AND r.task_id=?",
                    (project, task, execution, runtime_task),
                    |r| r.get(0),
                )?,
                None => db.query_row(
                    "SELECT state FROM runtime_tasks WHERE task_id=?",
                    [runtime_task],
                    |r| r.get(0),
                )?,
            };
            assert_eq!(timing.state, state);
            let mut query = db.prepare(
                "SELECT id,type,unixepoch(substr(created_at,1,19)||'Z')*1000000
                                  +CAST(substr(created_at,21,6) AS INTEGER),payload_json
                 FROM runtime_events WHERE task_id=? ORDER BY id",
            )?;
            let events = query
                .query_map([runtime_task], |r| {
                    let raw: String = r.get(3)?;
                    Ok(Event {
                        id: r.get(0)?,
                        kind: r.get(1)?,
                        time_us: r.get(2)?,
                        data: serde_json::from_str(&raw).expect("malformed fixture evidence"),
                    })
                })?
                .collect::<Result<Vec<_>, _>>()?;
            let starts: Vec<_> = events.iter().filter(|e| e.kind == "TASK_CREATED").collect();
            let [start] = starts.as_slice() else {
                panic!("expected exactly one task creation boundary");
            };
            let terminal = events.iter().rev().find(|e| {
                e.kind == "TASK_STATE_CHANGED"
                    && e.data["state"] == state
                    && matches!(state.as_str(), "COMPLETED" | "FAILED" | "CANCELLED")
            });
            assert!(terminal.is_none_or(|end| end.id > start.id && end.time_us >= start.time_us));

            let mut query = db.prepare(
                "SELECT id,attempt_id,engine_session_ref,call_sequence,stop_reason,failed
                 FROM usage_records WHERE task_id=? ORDER BY attempt_id,call_sequence",
            )?;
            let calls = query
                .query_map([runtime_task], |r| {
                    Ok(json!({
                        "id":r.get::<_, String>(0)?,
                        "attempt":r.get::<_, String>(1)?,
                        "session":r.get::<_, String>(2)?,
                        "sequence":r.get::<_, i64>(3)?,
                        "stop_reason":r.get::<_, Option<String>>(4)?,
                        "failed":r.get::<_, bool>(5)?,
                    }))
                })?
                .collect::<Result<Vec<_>, _>>()?;
            let mut seen_calls = BTreeSet::new();
            for call in &calls {
                assert!(seen_calls.insert((
                    call["attempt"].as_str().unwrap(),
                    call["session"].as_str().unwrap(),
                    call["sequence"].as_i64().unwrap(),
                )));
            }
            // Every settled usage ID must resolve. Cancelled or interrupted
            // dispatches can have usage without a NATIVE_TURN_SETTLED row.
            let ids: BTreeSet<_> = calls.iter().map(|call| call["id"].as_str().unwrap()).collect();
            for id in events
                .iter()
                .filter(|e| e.kind == "NATIVE_TURN_SETTLED")
                .filter_map(|e| e.data["usage_id"].as_str())
            {
                assert!(ids.contains(id), "missing settled usage record");
            }

            let mut owner_actions = Vec::new();
            let mut seen_requests = BTreeSet::new();
            for request in owner_requests {
                assert!(seen_requests.insert(request));
                let mut query = db.prepare(
                    "SELECT operation FROM workspace_requests WHERE project_id=?1 AND request_id=?2
                     UNION SELECT operation FROM runtime_requests WHERE task_id=?3 AND request_key=?2",
                )?;
                let operations = query
                    .query_map((project, request, runtime_task), |r| r.get::<_, String>(0))?
                    .collect::<Result<Vec<_>, _>>()?;
                assert!(!operations.is_empty(), "missing owner request {request}");
                owner_actions.push(json!({"request":request,"operations":operations}));
            }

            let mut gaps = vec![json!("scheduler delays without paired retained boundaries")];
            let mut waits = Vec::new();
            let mut pending = BTreeMap::new();
            for e in &events {
                let (category, key, opening) = match e.kind.as_str() {
                    "NATIVE_WORKER_CAPACITY_WAITING" | "NATIVE_WORKER_CAPACITY_WAIT_ENDED" => (
                        "worker_capacity",
                        e.data["assignment_ref"].as_str().expect("capacity wait without assignment"),
                        e.kind.ends_with("WAITING"),
                    ),
                    "NATIVE_PROVIDER_ROUTE_WAITING" | "NATIVE_PROVIDER_ROUTE_WAIT_ENDED" => (
                        "provider_route",
                        e.data["wait_id"].as_str().expect("provider wait without identity"),
                        e.kind.ends_with("WAITING"),
                    ),
                    "NATIVE_WRITE_CONFLICT_WAITING" | "NATIVE_WRITE_CONFLICT_WAIT_ENDED" => (
                        "write_conflict",
                        "",
                        e.kind.ends_with("WAITING"),
                    ),
                    _ => continue,
                };
                if opening {
                    pending.entry((category, key)).or_insert(e);
                } else if let Some(begin) = pending.remove(&(category, key)) {
                    waits.push((category, begin, e));
                } else {
                    gaps.push(json!({"category":category,"unmatched_end":e.evidence()}));
                }
            }
            for ((category, _), begin) in pending {
                gaps.push(json!({"category":category,"unmatched_start":begin.evidence()}));
            }

            let event_by_id: BTreeMap<_, _> = events.iter().map(|e| (e.id, e)).collect();
            let mut dependency_ready = BTreeMap::<i64, &Event>::new();
            for interval in timing.intervals.iter().filter(|i| i.category == "dependency_handoff") {
                let [prior_result, _delivery] = interval.source.as_slice() else {
                    panic!("dependency handoff without two boundaries");
                };
                let begin = event_by_id[&prior_result.strip_prefix("runtime:").unwrap().parse::<i64>().unwrap()];
                let assignment = interval.assignment_ref.as_deref().unwrap();
                // Use the consumer claim instead of delivery, which also
                // includes adapter launch and prompt preparation.
                let matching: Vec<_> = events.iter().filter(|e| {
                    e.kind == "ASSIGNMENT_CREATED" && e.data["assignment_ref"] == assignment
                }).collect();
                let [claim] = matching.as_slice() else {
                    panic!("ambiguous downstream assignment {assignment}");
                };
                dependency_ready
                    .entry(claim.id)
                    .and_modify(|previous| {
                        if previous.id < begin.id {
                            *previous = begin;
                        }
                    })
                    .or_insert(begin);
            }
            for (claim, begin) in dependency_ready {
                waits.push(("dependency_result_to_claim", begin, event_by_id[&claim]));
            }

            let mut union: Vec<(i64, i64)> = Vec::new();
            waits.sort_unstable_by_key(|(_, begin, _)| (begin.time_us, begin.id));
            for (_, begin, end) in &waits {
                assert!(end.id > begin.id && end.time_us >= begin.time_us);
                if let Some((_, prev_end)) = union.last_mut().filter(|(_, prev_end)| *prev_end >= begin.time_us) {
                    *prev_end = (*prev_end).max(end.time_us);
                } else {
                    union.push((begin.time_us, end.time_us));
                }
            }
            let wait_us: i64 = union.iter().map(|(start, end)| end - start).sum();
            Ok(json!({
                "scenario":scenario,
                "project":workspace.map(|_| project),
                "workspace_task":workspace.map(|(task, _)| task),
                "execution":workspace.map(|(_, execution)| execution),
                "run_id":workspace.is_none().then_some(project),
                "driver":if workspace.is_some() {"workspace-service pump"} else {"native session and explicit advance calls"},
                "runtime_task":runtime_task,
                "state":state,
                "start":start.evidence(),
                "terminal":terminal.map(Event::evidence),
                "total_duration_ms":terminal.map(|end| (end.time_us-start.time_us) as f64/1000.0),
                "observed_orchestration_wait_ms":wait_us as f64/1000.0,
                "waits":waits.into_iter().map(|(category, begin, end)| json!({
                    "category":category,"begin":begin.evidence(),"end":end.evidence()
                })).collect::<Vec<_>>(),
                "wait_observation_gaps":gaps,
                "model_dispatch_count":calls.len(),
                "model_dispatches":calls,
                "owner_intervention_count":owner_actions.len(),
                "owner_interventions":owner_actions
            }))
        })
        .unwrap();
    println!("orchestration_measurement {evidence}");
}

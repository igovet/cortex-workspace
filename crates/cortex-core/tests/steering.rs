//! Owner messages to a working task: recorded once, never interrupting running work,
//! applied at the coordinator's next boundary and delivered to it exactly once.
//! Owner `deny-write:` rules are recorded with the message and enforced.
mod support;
use cortex_core::{
    lifecycle::{completion, domain, plan, steering},
    workspace::{control, create_draft, start_native_input_with_policy, NativeExecutionPolicy},
    CoreError, CoreResult, Store,
};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use support::Project;

fn setup() -> (Project, Store) {
    let p = Project::new();
    let s = p.open();
    s.write(|db| {
        db.execute(
            "INSERT INTO workspace_projects VALUES ('p',?,'owner','now',1)",
            [p.0.to_str().unwrap()],
        )?;
        Ok(())
    })
    .unwrap();
    (p, s)
}
/// A started native task: (runtime task, execution).
fn started(s: &Store, n: usize) -> (String, String) {
    started_with(s, n, "Steering fixture")
}
fn started_with(s: &Store, n: usize, description: &str) -> (String, String) {
    started_with_policy(s, n, description, None)
}
fn started_with_policy(
    s: &Store,
    n: usize,
    description: &str,
    policy: Option<NativeExecutionPolicy>,
) -> (String, String) {
    let create = json!({"protocol":{"major":1,"minor":8},"requestId":format!("create-{n}"),"projectId":"p","actorId":"owner",
        "operation":"tasks.create","target":"p","expectedVersion":"0","ownerEpoch":null,
        "payload":{"description":description,"checkout":{"kind":"main"}}});
    let draft = create_draft(s, "p", "owner", &create).unwrap().receipt["target"]
        .as_str()
        .unwrap()
        .to_owned();
    let start = json!({"protocol":{"major":1,"minor":8},"requestId":format!("start-{n}"),"projectId":"p","actorId":"owner",
        "operation":"tasks.start","target":draft,"expectedVersion":"1","ownerEpoch":null,"payload":{}});
    let started =
        start_native_input_with_policy(s, "p", "owner", &start, None, None, policy).unwrap();
    (
        started["task"].as_str().unwrap().to_owned(),
        started["receipt"]["target"].as_str().unwrap().to_owned(),
    )
}
/// Admit and finish one owner message as the service does; `restart` is what an
/// older caller would pass, and Core never restarts a boundary message.
fn say(s: &Store, execution: &str, key: &str, text: &str) -> CoreResult<Value> {
    let request = control::canonical_request(
        json!({"projectId":"p","executionId":execution,"requestId":key,"action":"prompt","text":text}),
        None,
    )?;
    control::admit_input(s, "p", "owner", &request, None)?;
    control::finish(s, "p", "owner", &request, true)
}
fn one(s: &Store, sql: &str) -> String {
    s.read(|db| {
        Ok(db
            .query_row(sql, [], |r| r.get::<_, rusqlite::types::Value>(0))
            .map(|v| match v {
                rusqlite::types::Value::Text(t) => t,
                rusqlite::types::Value::Integer(i) => i.to_string(),
                rusqlite::types::Value::Null => String::new(),
                other => format!("{other:?}"),
            })?)
    })
    .unwrap()
}
/// The task in `state` with one running worker node holding a live reservation.
fn working(s: &Store, task: &str, state: &str, stage: &str) {
    s.write(|db| {
        db.execute("UPDATE runtime_tasks SET state=?,revision=1 WHERE task_id=?", (state, task))?;
        db.execute("INSERT INTO runtime_nodes VALUES (?,1,'n','worker-backend-dev','Work','[]','[\"src\"]',?,'running','a-n',NULL)",
            (task, stage))?;
        db.execute("INSERT INTO capacity_reservations VALUES ('r-n','fixture',?,'a-n','attempt-n','worker','reserved','0','0',NULL)",
            [task])?;
        Ok(())
    })
    .unwrap();
}
fn count(s: &Store, event: &str) -> i64 {
    s.read(|db| {
        Ok(db.query_row(
            "SELECT count(*) FROM runtime_events WHERE type=?",
            [event],
            |r| r.get(0),
        )?)
    })
    .unwrap()
}

fn active_plan_args(s: &Store) -> Value {
    let raw = one(s, "SELECT plan_json FROM runtime_tasks");
    let stored: Value = serde_json::from_str(&raw).unwrap();
    json!({
        "expected_plan": format!("{:x}", Sha256::digest(raw.as_bytes())),
        "source_request": "owner-steer",
        "plan": plan::steerable_plan(&stored).unwrap(),
    })
}

fn begin_plan(s: &Store, task: &str, proposed: &Value) {
    s.write(|db| {
        plan::accept_tx(
            db,
            task,
            "coordinator",
            "plan",
            &support::with_goal(proposed),
        )?;
        db.execute(
            "UPDATE runtime_tasks SET state='EXECUTING' WHERE task_id=?",
            [task],
        )?;
        Ok(())
    })
    .unwrap();
}

fn node(id: &str, role: &str, deps: &[&str]) -> Value {
    let mut plan = json!({"tasks":[{"id":id,"role":role,"objective":format!("Work on {id}"),
        "dependencies":deps,"scope":["src"],"model":"auto"}]});
    support::fixture_choices::fill_plan_choices(&mut plan);
    plan["tasks"][0].take()
}

fn assert_amend_refused(s: &Store, task: &str, args: &Value, code: &str) {
    let snapshot = || {
        (
            one(s, "SELECT plan_json FROM runtime_tasks"),
            one(s, "SELECT json_group_array(json_array(node_id,role,objective,dependencies_json,scope_json,status,assignment_ref,result_json)) FROM (SELECT * FROM runtime_nodes ORDER BY node_id)"),
            count(s, "PLAN_AMENDED"),
        )
    };
    let before = snapshot();
    assert_eq!(
        s.write(|db| plan::amend_active_tx(db, task, args))
            .unwrap_err()
            .code(),
        code
    );
    assert_eq!(
        snapshot(),
        before,
        "refusal must leave no partial amendment"
    );
}

#[test]
fn owner_scope_selection_recalculates_actions_and_exclusively_bound_checks() {
    use cortex_core::lifecycle::{scope_reduction, skill_proposals, waits};
    let (project, s) = setup();
    let (task, execution) = started(&s, 302);
    let mut retained = node("keep", "frontend-dev", &["exclude"]);
    retained["delivers"] = json!(["keep"]);
    let mut excluded = node("exclude", "general", &[]);
    excluded["delivers"] = json!(["exclude"]);
    let keep_check = json!(["test", "-f", "src/kept"]);
    let old_check = json!(["test", "-f", "src/excluded"]);
    let shared_check = json!(["cargo", "check"]);
    let independently_owed = json!(["cargo", "test"]);
    begin_plan(
        &s,
        &task,
        &json!({
            "tasks":[excluded, retained],
            "outcomes":[{"id":"keep","statement":"Perform and verify the kept action."},
                        {"id":"exclude","statement":"Perform the excluded action."}],
            "verification":[keep_check, old_check, shared_check],
            "verification_requires_outcomes":["keep","exclude"],
            "verification_outcomes_by_command":[
                {"argv":keep_check,"outcomes":["keep"]},
                {"argv":old_check,"outcomes":["exclude"]},
                {"argv":shared_check,"outcomes":["keep","exclude"]}
            ]
        }),
    );
    say(
        &s,
        &execution,
        "narrow",
        "Skip the excluded action. Perform and verify the kept action.",
    )
    .unwrap();
    s.write(|db| {
        db.execute(
            "UPDATE runtime_tasks SET state='PLANNING' WHERE task_id=?",
            [&task],
        )?;
        assert!(steering::apply_pending_tx(db, &task)?);
        cortex_core::lifecycle::event_tx(
            db,
            &task,
            "VERIFICATION_FAILED",
            json!({"revision":1,"unresolved_commands":[keep_check,old_check,shared_check]}),
        )?;
        cortex_core::lifecycle::event_tx(
            db,
            &task,
            "VERIFICATION_REVISED",
            json!({"revision":1,"dropped_failed":[independently_owed]}),
        )?;
        Ok(())
    })
    .unwrap();

    let mut keep = node("keep", "general", &[]);
    keep["delivers"] = json!(["keep"]);
    let next = json!({"tasks":[keep],"outcomes":[{"id":"keep"}],
        "verification":[keep_check],"verification_requires_outcomes":["keep"]});
    assert_eq!(
        s.write(|db| plan::accept_tx(db, &task, "coordinator", "unapproved", &next))
            .unwrap_err()
            .code(),
        "plan_outcome_dropped",
    );

    let form =
        json!({"scope_reduction":{"source_request":"narrow","exclude_outcomes":["exclude"]}});
    for (key, selected) in [("decline", 1), ("confirm", 0)] {
        let q = s
            .write(|db| skill_proposals::request(db, &project.0, &task, "coordinator", key, &form))
            .unwrap();
        let id = q["question_id"].as_str().unwrap();
        s.write(|db| {
            let label = if selected == 0 {
                "Confirm scope reduction"
            } else {
                "Keep the current scope"
            };
            assert!(waits::answer_selected_tx(
                db,
                &task,
                id,
                label,
                "text",
                Some("owner"),
                Some(selected)
            )?);
            assert_eq!(
                scope_reduction::summary(db, &task)?.is_some(),
                selected == 0
            );
            Ok(())
        })
        .unwrap();
    }
    let accepted = s
        .write(|db| plan::accept_tx(db, &task, "coordinator", "narrowed", &next))
        .unwrap();
    assert_eq!(accepted["state"], "PLAN_READY");
    let stored = active_plan_args(&s)["plan"].clone();
    assert_eq!(
        stored["outcomes"],
        json!([{"id":"keep","statement":"Perform and verify the kept action."}])
    );
    assert_eq!(stored["tasks"].as_array().unwrap().len(), 1);
    assert_eq!(stored["tasks"][0]["id"], "keep");
    assert_eq!(stored["tasks"][0]["dependencies"], json!([]));
    assert_eq!(
        stored["verification"],
        json!([keep_check, shared_check, independently_owed])
    );
    assert_eq!(
        stored["verification_outcomes_by_command"],
        json!([
            {"argv":keep_check,"outcomes":["keep"]},
            {"argv":shared_check,"outcomes":["keep"]}
        ])
    );
    assert_eq!(count(&s, scope_reduction::APPLIED), 1);
    let owed = s
        .read(|db| plan::required_verification_view(db, &task))
        .unwrap();
    assert!(owed.iter().any(|entry| entry["argv"] == keep_check));
    assert!(owed.iter().any(|entry| entry["argv"] == independently_owed));
    assert!(owed.iter().all(|entry| entry["argv"] != old_check));
}

#[test]
fn conflicting_inherited_binding_reports_the_command_and_retry_inherits_it() {
    let (_project, s) = setup();
    let (task, _execution) = started(&s, 305);
    let first = json!(["test", "-f", "src/first"]);
    let second = json!(["test", "-f", "src/second"]);
    let mut work = node("work", "general", &[]);
    work["delivers"] = json!(["goal", "other"]);
    let initial = json!({
        "tasks":[work.clone()],
        "outcomes":[{"id":"goal","statement":"Complete the goal."},{"id":"other","statement":"Complete the other result."}],
        "verification":[first.clone(),second.clone()],
        "verification_outcomes_by_command":[
            {"argv":first.clone(),"outcomes":["goal"]},
            {"argv":second.clone(),"outcomes":["goal"]}
        ]
    });
    begin_plan(&s, &task, &initial);
    s.write(|db| {
        db.execute(
            "UPDATE runtime_tasks SET state='PLANNING' WHERE task_id=?",
            [&task],
        )?;
        db.execute(
            "UPDATE runtime_nodes SET status='completed',result_json=? WHERE task_id=?",
            [
                json!({"report_ref":"retained","report_digest":"f".repeat(64),"checks":[]})
                    .to_string(),
                task.clone(),
            ],
        )?;
        Ok(())
    })
    .unwrap();

    let mut conflicting = initial.clone();
    conflicting["verification_outcomes_by_command"] =
        json!([{"argv":second.clone(),"outcomes":["other"]}]);
    let error = s
        .write(|db| {
            plan::accept_tx(
                db,
                &task,
                "coordinator",
                "conflict",
                &support::with_goal(&conflicting),
            )
        })
        .unwrap_err();
    match error {
        CoreError::VerificationOutcomeBindingChanged {
            command_index,
            submitted,
            inherited,
        } => {
            assert_eq!(command_index, 1);
            assert_eq!(submitted, json!(["other"]));
            assert_eq!(inherited, json!(["goal"]));
        }
        other => panic!("unexpected refusal: {}", other.code()),
    }

    let mut retry = initial;
    retry["verification_outcomes_by_command"] = json!([{"argv":first.clone(),"outcomes":["goal"]}]);
    let accepted = s
        .write(|db| {
            plan::accept_tx(
                db,
                &task,
                "coordinator",
                "inherit",
                &support::with_goal(&retry),
            )
        })
        .unwrap();
    assert_eq!(accepted["state"], "PLAN_READY");
    let stored: Value = s
        .read(|db| {
            let raw: String = db.query_row(
                "SELECT plan_json FROM runtime_tasks WHERE task_id=?",
                [&task],
                |r| r.get(0),
            )?;
            Ok(serde_json::from_str(&raw).unwrap())
        })
        .unwrap();
    assert_eq!(
        stored["verification_outcomes_by_command"],
        json!([
            {"argv":first,"outcomes":["goal"]},
            {"argv":second,"outcomes":["goal"]}
        ])
    );
}

#[test]
fn exact_owner_scope_directive_applies_once_and_does_not_waive_a_later_failure() {
    let (_project, s) = setup();
    let (task, execution) = started(&s, 303);
    let mut work = node("work", "general", &[]);
    work["delivers"] = json!(["main", "optional"]);
    let general = json!(["cargo", "check"]);
    let retired = json!(["test", "-f", "src/optional"]);
    begin_plan(
        &s,
        &task,
        &json!({"tasks":[work],
            "outcomes":[{"id":"main","statement":"Complete the required work."},
                        {"id":"optional","statement":"Complete the extra work."}],
            "verification":[general,retired],
            "verification_outcomes_by_command":[{"argv":retired,"outcomes":["optional"]}]
        }),
    );
    say(
        &s,
        &execution,
        "example",
        "For example, you can type:\nexclude-outcome: optional",
    )
    .unwrap();
    assert!(s
        .read(|db| cortex_core::lifecycle::scope_reduction::summary(db, &task))
        .unwrap()
        .is_none());
    say(
        &s,
        &execution,
        "named",
        "Исключаю «Complete the extra work.»",
    )
    .unwrap();
    assert!(s
        .read(|db| cortex_core::lifecycle::scope_reduction::summary(db, &task))
        .unwrap()
        .is_some());
    s.write(|db| {
        cortex_core::lifecycle::event_tx(db, &task, "PLAN_AMENDED", json!({"revision":1}))?;
        Ok(())
    })
    .unwrap();
    assert!(s
        .read(|db| cortex_core::lifecycle::scope_reduction::summary(db, &task))
        .unwrap()
        .is_none());
    say(&s, &execution, "direct", "exclude-outcome: optional").unwrap();
    let mut work = node("work", "general", &[]);
    work["delivers"] = json!(["main"]);
    let next = json!({"tasks":[work],"outcomes":[{"id":"main"}],"verification":[general]});
    s.write(|db| {
        db.execute(
            "UPDATE runtime_tasks SET state='PLANNING' WHERE task_id=?",
            [&task],
        )?;
        assert!(steering::apply_pending_tx(db, &task)?);
        cortex_core::lifecycle::event_tx(
            db,
            &task,
            "VERIFICATION_FAILED",
            json!({"revision":1,"unresolved_commands":[retired]}),
        )?;
        plan::accept_tx(db, &task, "coordinator", "direct-plan", &next)?;
        assert!(cortex_core::lifecycle::scope_reduction::summary(db, &task)?.is_none());
        assert!(plan::required_verification_view(db, &task)?
            .iter()
            .all(|e| e["argv"] != retired));
        cortex_core::lifecycle::event_tx(
            db,
            &task,
            "VERIFICATION_FAILED",
            json!({"revision":2,"unresolved_commands":[retired]}),
        )?;
        assert!(plan::required_verification_view(db, &task)?
            .iter()
            .any(|e| e["argv"] == retired));
        db.execute(
            "UPDATE runtime_tasks SET state='PLANNING' WHERE task_id=?",
            [&task],
        )?;
        let mut reintroduced = next.clone();
        reintroduced["tasks"][0]["delivers"] = json!(["main", "optional"]);
        reintroduced["outcomes"]
            .as_array_mut()
            .unwrap()
            .push(json!({"id":"optional","statement":"Complete the extra work."}));
        assert_eq!(
            plan::accept_tx(db, &task, "coordinator", "stale-scope", &reintroduced)
                .unwrap_err()
                .code(),
            "scope_reduction_outcome_reintroduced",
        );
        Ok(())
    })
    .unwrap();
}

#[test]
fn direct_live_scope_reduction_retains_an_independent_completed_result() {
    let (_project, s) = setup();
    let (task, execution) = started(&s, 304);
    let mut keep = node("keep", "general", &[]);
    keep["delivers"] = json!(["keep"]);
    let mut exclude = node("exclude", "frontend-dev", &[]);
    exclude["delivers"] = json!(["exclude"]);
    let keep_check = json!(["test", "-f", "src/kept"]);
    let drop_check = json!(["test", "-f", "src/excluded"]);
    begin_plan(
        &s,
        &task,
        &json!({
            "tasks":[keep,exclude],
            "outcomes":[{"id":"keep","statement":"Complete the independent action."},
                        {"id":"exclude","statement":"Complete the other action."}],
            "verification":[keep_check,drop_check],
            "verification_outcomes_by_command":[{"argv":drop_check,"outcomes":["exclude"]}]
        }),
    );
    s.write(|db| {
        db.execute(
            "UPDATE runtime_nodes SET status='completed',assignment_ref='independent-assignment',
               result_json=json_object('report_ref','retained-fixture')
             WHERE task_id=? AND node_id='keep'",
            [&task],
        )?;
        Ok(())
    })
    .unwrap();
    say(&s, &execution, "owner-narrow", "exclude-outcome: exclude").unwrap();
    let mut args = active_plan_args(&s);
    args["plan"]["tasks"]
        .as_array_mut()
        .unwrap()
        .retain(|n| n["id"] == "keep");
    args["plan"]["outcomes"]
        .as_array_mut()
        .unwrap()
        .retain(|o| o["id"] == "keep");
    args["plan"]["verification"] = json!([keep_check]);
    args["plan"]
        .as_object_mut()
        .unwrap()
        .remove("verification_outcomes_by_command");
    assert_amend_refused(&s, &task, &args, "active_plan_verification_locked");
    args["source_request"] = json!("owner-narrow");
    let accepted = s
        .write(|db| plan::amend_active_tx(db, &task, &args))
        .unwrap();
    assert_eq!(accepted["revision"], 1);
    assert_eq!(accepted["nodes"]["cancelled"], json!(["exclude"]));
    assert_eq!(
        one(
            &s,
            "SELECT assignment_ref FROM runtime_nodes WHERE node_id='keep'"
        ),
        "independent-assignment"
    );
    assert_eq!(one(&s, "SELECT json_extract(result_json,'$.report_ref') FROM runtime_nodes WHERE node_id='keep'"), "retained-fixture");
    let plan = active_plan_args(&s)["plan"].clone();
    assert_eq!(plan["verification"], json!([keep_check]));
    assert_eq!(
        s.read(|db| completion::verification_commands(db, &task, &plan))
            .unwrap(),
        vec![vec!["test", "-f", "src/kept"]]
    );
}

#[test]
fn targeted_and_full_steering_report_the_same_outcome_overflow() {
    let (_project, s) = setup();
    let (task, _execution) = started(&s, 301);
    let mut work = node("work", "general", &[]);
    work["delivers"] = json!(["work"]);
    let mut outcomes = vec![json!({"id":"work","statement":"Complete work."})];
    outcomes.extend((1..31).map(|i| {
        json!({"id":format!("later{i}"),
        "statement":format!("Deliver deferred result {i}."),"deferred":"Later work."})
    }));
    begin_plan(
        &s,
        &task,
        &json!({"tasks":[work],"verification":[["cargo","test"]],
        "verification_requires_outcomes":[],"outcomes":outcomes}),
    );
    let active = active_plan_args(&s);
    let at_limit = json!({"expected_plan":active["expected_plan"],"changes":{
        "add_outcomes":[{"id":"last","statement":"Deliver the last result.","deferred":"Later work."}]
    }});
    s.write(|db| plan::amend_active_tx(db, &task, &at_limit))
        .unwrap();

    let mut full = active_plan_args(&s);
    let extra =
        json!({"id":"excess","statement":"Deliver another result.","deferred":"Later work."});
    full["plan"]["outcomes"]
        .as_array_mut()
        .unwrap()
        .push(extra.clone());
    let targeted =
        json!({"expected_plan":full["expected_plan"],"changes":{"add_outcomes":[extra]}});
    for request in [targeted, full] {
        assert!(matches!(
            s.write(|db| plan::amend_active_tx(db, &task, &request)),
            Err(cortex_core::CoreError::PlanOutcomeLimit {
                existing: 32,
                proposed: 33,
                maximum: 32
            })
        ));
    }
}

#[test]
fn active_plan_replaces_only_unclaimed_work_and_locks_verification_routing_and_scope() {
    let (_p, s) = setup();
    let (task, execution) = started(&s, 1);
    let proposed = json!({
        "tasks":[node("claimed", "backend-dev", &[]), node("drop", "frontend-dev", &["claimed"]),
                 node("pending", "fullstack-dev", &["claimed"]), node("previouslyClaimed", "mobile-dev", &["claimed"])],
        "verification":[["cargo","test"]],
    });
    begin_plan(&s, &task, &proposed);
    s.write(|db| {
        db.execute(
            "UPDATE runtime_nodes SET status='running',assignment_ref='a-claimed' WHERE task_id=? AND node_id='claimed'",
            [&task],
        )?;
        // A previously claimed node may look pending again; the retained event still fences it.
        cortex_core::lifecycle::event_tx(db, &task, "ASSIGNMENT_CREATED",
            json!({"node":"previouslyClaimed","revision":1}))?;
        Ok(())
    }).unwrap();
    say(&s, &execution, "deny", "deny-write: private").unwrap();

    let mut next = active_plan_args(&s);
    let tasks = next["plan"]["tasks"].as_array_mut().unwrap();
    tasks.remove(1);
    tasks[1]["objective"] = json!("Refined pending objective");
    tasks.push(node("added", "general", &["pending"]));
    let mut legacy_new = next.clone();
    legacy_new["plan"]["tasks"][3]["role"] = json!("backend-dev");
    assert_amend_refused(&s, &task, &legacy_new, "plan_requires_base_role");
    for index in [0, 2] {
        let mut args = next.clone();
        args["plan"]["tasks"][index]["objective"] = json!("Attempt to change claimed work");
        assert_amend_refused(&s, &task, &args, "active_plan_node_already_claimed");
    }
    let mut args = next.clone();
    args["plan"]["verification"] = json!([["cargo", "check"]]);
    assert_amend_refused(&s, &task, &args, "active_plan_verification_locked");

    let mut args = next.clone();
    args["plan"]["tasks"][1]["complexity"] = json!("high");
    assert_amend_refused(&s, &task, &args, "active_plan_routing_locked");

    let mut args = next.clone();
    args["plan"]["tasks"][3]["scope"] = json!(["private/child"]);
    assert_amend_refused(&s, &task, &args, "write_denied");

    let receipt = s
        .write(|db| plan::amend_active_tx(db, &task, &next))
        .unwrap();
    assert_eq!(receipt["revision"], 1);
    assert_eq!(receipt["changed"], true);
    assert_eq!(active_plan_args(&s)["plan"], next["plan"]);
    assert_eq!(
        active_plan_args(&s)["expected_plan"],
        receipt["plan_digest"]
    );
    assert_eq!(
        one(&s, "SELECT group_concat(node_id || ':' || status, ',') FROM (SELECT * FROM runtime_nodes ORDER BY node_id)"),
        "added:pending,claimed:running,pending:pending,previouslyClaimed:pending"
    );
    assert_eq!(
        one(
            &s,
            "SELECT assignment_ref FROM runtime_nodes WHERE node_id='claimed'"
        ),
        "a-claimed"
    );
    assert_eq!(count(&s, "PLAN_AMENDED"), 1);
    assert_amend_refused(&s, &task, &next, "active_plan_changed");
}

#[test]
fn active_amendment_updates_dependencies_with_live_and_completed_nodes_intact() {
    use cortex_core::scheduler::{policy::NativePolicy, SchedulingPolicy};

    let (_p, s) = setup();
    let (task, _) = started(&s, 1);
    let proposed = json!({
        "tasks": [node("done", "backend-dev", &[]), node("live", "frontend-dev", &["done"]),
                  node("omit", "mobile-dev", &[]), node("finish", "fullstack-dev", &["omit"])],
        "verification": [["cargo", "test"]],
    });
    begin_plan(&s, &task, &proposed);
    s.write(|db| {
        db.execute(
            "UPDATE runtime_nodes SET status='completed',assignment_ref='a-done',result_json=?
             WHERE task_id=? AND node_id='done'",
            (
                r#"{"report_ref":"accepted-report","status":"passed"}"#,
                &task,
            ),
        )?;
        db.execute(
            "UPDATE runtime_nodes SET status='running',assignment_ref='a-live'
             WHERE task_id=? AND node_id='live'",
            [&task],
        )?;
        Ok(())
    })
    .unwrap();
    let mut amendment = active_plan_args(&s);
    let tasks = amendment["plan"]["tasks"].as_array_mut().unwrap();
    tasks.remove(2);
    tasks[2]["dependencies"] = json!(["added"]);
    tasks.push(node("added", "general", &["done"]));
    let mut cyclic = amendment.clone();
    cyclic["plan"]["tasks"][3]["dependencies"] = json!(["finish"]);
    assert_amend_refused(&s, &task, &cyclic, "dependency_cycle");
    let mut too_large = amendment.clone();
    let tasks = too_large["plan"]["tasks"].as_array_mut().unwrap();
    for i in tasks.len()..=cortex_core::lifecycle::MAX_NODES {
        tasks.push(node(&format!("extra{i}"), "backend-dev", &[]));
    }
    assert_amend_refused(&s, &task, &too_large, "invalid_plan_size");

    let receipt = s
        .write(|db| plan::amend_active_tx(db, &task, &amendment))
        .unwrap();
    assert_eq!(
        receipt["nodes"],
        json!({"added":["added"],"changed":["finish"],"cancelled":["omit"]})
    );
    assert_eq!(receipt["revision"], 1);
    assert_eq!(count(&s, "PLAN_ACCEPTED"), 1);
    assert_eq!(count(&s, "PLAN_AMENDED"), 1);
    assert_eq!(
        one(
            &s,
            "SELECT dependencies_json FROM runtime_nodes WHERE node_id='finish'"
        ),
        r#"["added"]"#
    );
    assert_eq!(
        one(
            &s,
            "SELECT assignment_ref FROM runtime_nodes WHERE node_id='live'"
        ),
        "a-live"
    );
    assert_eq!(
        one(
            &s,
            "SELECT result_json FROM runtime_nodes WHERE node_id='done'"
        ),
        r#"{"report_ref":"accepted-report","status":"passed"}"#
    );
    assert_eq!(
        active_plan_args(&s)["plan"]["outcomes"],
        amendment["plan"]["outcomes"]
    );

    // The new node is dependency-ready but its write scope overlaps the live
    // assignment. Normal scheduler policy grants it only after settlement.
    s.write(|db| {
        let policy = NativePolicy::default();
        assert!(!policy.may_claim(db, &task, "added")?);
        db.execute(
            "UPDATE runtime_nodes SET status='completed' WHERE task_id=? AND node_id='live'", [&task],
        )?;
        assert!(policy.may_claim(db, &task, "added")?);
        let snapshot = completion::EvidenceSnapshot::default();
        assert_eq!(completion::add_review_tx(db, &task, &snapshot).unwrap_err().code(), "execution_incomplete");
        db.execute(
            "UPDATE runtime_nodes SET status='completed' WHERE task_id=? AND node_id IN ('added','finish')",
            [&task],
        )?;
        completion::add_review_tx(db, &task, &snapshot)?;
        Ok(())
    }).unwrap();
    let review_deps: Value = serde_json::from_str(&one(
        &s,
        "SELECT dependencies_json FROM runtime_nodes WHERE stage='review'",
    ))
    .unwrap();
    assert!(review_deps.as_array().unwrap().contains(&json!("added")));
    assert_eq!(
        active_plan_args(&s)["plan"]["verification"],
        proposed["verification"]
    );
}

#[test]
fn targeted_steering_keeps_completed_work_consent_and_pending_qualification() {
    use cortex_core::lifecycle::release_qualification::{self, Channel, Policy, Profile};

    let (_p, s) = setup();
    let (task, execution) = started(&s, 1);
    let checked = |id: &str, deps: &[&str], delivers: &str| {
        let mut n = node(
            id,
            if deps.is_empty() {
                "general"
            } else {
                "explorer"
            },
            deps,
        );
        n["delivers"] = json!([delivers]);
        n
    };
    let qualification = Policy {
        profile: Profile::CortexDesktopDebV1,
        channel: Channel::Dev,
    };
    begin_plan(
        &s,
        &task,
        &json!({
            "tasks":[checked("delivered", &[], "prior"), checked("qualify", &["delivered"], "dev")],
            "verification":[["cargo","test"]],
            "outcomes":[{"id":"prior","statement":"Keep the already delivered work."},
                        {"id":"dev","statement":"Run the approved Dev qualification."},
                        {"id":"deferred","statement":"Keep this additional requirement.","deferred":"Later work."}]
        }),
    );
    s.write(|db| {
        release_qualification::bind_tx(db, &task, qualification)?;
        db.execute(
            "INSERT INTO pending_questions(id,task_id,dedup_key,text,options_json,status,
                    answer_text,answer_source,created_at,answered_at)
                    VALUES ('approval',?,'approval','Authorize one Dev check?','[\"Yes\",\"No\"]',
                    'answered','Yes','text','then','then')",
            [&task],
        )?;
        db.execute(
            "UPDATE runtime_nodes SET status='completed',assignment_ref='a-complete',result_json=?
                    WHERE task_id=? AND node_id='delivered'",
            (r#"{"report_ref":"completed-fixture"}"#, &task),
        )?;
        Ok(())
    })
    .unwrap();
    say(&s, &execution, "fence", "deny-write: owner-data").unwrap();
    let approval = || {
        one(
            &s,
            "SELECT json_array(id,status,answer_text,answer_source,answered_at)
        FROM pending_questions WHERE id='approval'",
        )
    };
    let prior_approval = approval();
    let preserved = active_plan_args(&s);
    let mut proposal = json!({
        "expected_plan":preserved["expected_plan"], "source_request":"owner-steer",
        "changes":{
            "upsert_tasks":[checked("steering", &["delivered"], "addition"),
                            checked("follow_up", &["steering"], "deferred"),
                            checked("qualify", &["follow_up"], "dev")],
            "add_outcomes":[{"id":"addition","statement":"Deliver the new owner request."}]
        }
    });
    for node in proposal["changes"]["upsert_tasks"].as_array_mut().unwrap() {
        node.as_object_mut().unwrap().remove("model");
    }
    let mut locked = proposal.clone();
    locked["changes"]["upsert_tasks"][0]["complexity"] = json!("high");
    assert_amend_refused(&s, &task, &locked, "active_plan_routing_locked");
    let mut collision = proposal.clone();
    collision["changes"]["add_outcomes"][0]["id"] = json!("prior");
    assert_amend_refused(&s, &task, &collision, "active_plan_outcome_already_exists");
    let mut cancel = proposal.clone();
    cancel["changes"]["cancel_tasks"] = json!(["qualify"]);
    assert_amend_refused(&s, &task, &cancel, "active_plan_duplicate_change");
    let mut cancel = proposal.clone();
    cancel["changes"]["cancel_tasks"] = json!(["delivered"]);
    for i in [0, 1, 2] {
        cancel["changes"]["upsert_tasks"][i]["dependencies"] = json!([]);
    }
    cancel["changes"]["upsert_tasks"][0]["delivers"] = json!(["addition", "prior"]);
    assert_amend_refused(&s, &task, &cancel, "active_plan_node_already_claimed");

    let receipt = s
        .write(|db| plan::amend_active_tx(db, &task, &proposal))
        .unwrap();
    assert_eq!(
        receipt["nodes"],
        json!({"added":["steering","follow_up"],"changed":["qualify"],"cancelled":[]})
    );
    let current = active_plan_args(&s);
    assert_eq!(
        current["plan"]["verification"],
        preserved["plan"]["verification"]
    );
    assert_eq!(current["plan"]["tasks"][0], preserved["plan"]["tasks"][0]);
    assert!(current["plan"]["tasks"]
        .as_array()
        .unwrap()
        .iter()
        .all(|n| n["model"] == "auto"));
    assert_eq!(
        current["plan"]["outcomes"][0],
        preserved["plan"]["outcomes"][0]
    );
    assert_eq!(
        current["plan"]["outcomes"][1],
        preserved["plan"]["outcomes"][1]
    );
    assert_eq!(
        current["plan"]["outcomes"][2]["statement"],
        preserved["plan"]["outcomes"][2]["statement"]
    );
    assert!(current["plan"]["outcomes"][2].get("deferred").is_none());
    assert_eq!(
        one(
            &s,
            "SELECT result_json FROM runtime_nodes WHERE node_id='delivered'"
        ),
        r#"{"report_ref":"completed-fixture"}"#
    );
    assert_eq!(
        one(
            &s,
            "SELECT status FROM runtime_nodes WHERE node_id='qualify'"
        ),
        "pending"
    );
    assert_eq!(count(&s, "USER_STEERING"), 1);
    s.read(|db| {
        assert_eq!(
            release_qualification::policy_for(db, &task)?,
            Some(qualification)
        );
        assert_eq!(
            release_qualification::status(db, &task, None)?.unwrap()["state"],
            "pending"
        );
        assert_eq!(steering::denials(db, &task)?, vec!["owner-data"]);
        Ok(())
    })
    .unwrap();
    assert_amend_refused(&s, &task, &proposal, "active_plan_changed");
    assert_eq!(approval(), prior_approval);
    assert_eq!(count(&s, "PLAN_AMENDED"), 1);
    assert_eq!(
        s.write(|db| completion::add_review_tx(
            db,
            &task,
            &completion::EvidenceSnapshot::default()
        ))
        .unwrap_err()
        .code(),
        "execution_incomplete"
    );
}

#[test]
fn active_amendment_preserves_dependencies_of_runtime_owned_nodes() {
    let (_p, s) = setup();
    let (task, _) = started(&s, 1);
    begin_plan(
        &s,
        &task,
        &json!({
            "tasks":[node("required", "backend-dev", &[]), node("other", "frontend-dev", &[])],
            "verification":[["cargo","test"]],
        }),
    );
    s.write(|db| {
        db.execute(
            r#"INSERT INTO runtime_nodes VALUES (?,1,'_review_1','worker-code-reviewer',
             'Independent review','["required"]','["."]','review','pending',NULL,NULL)"#,
            [&task],
        )?;
        Ok(())
    })
    .unwrap();

    let mut amendment = active_plan_args(&s);
    amendment["plan"]["tasks"].as_array_mut().unwrap().remove(0);
    assert_amend_refused(&s, &task, &amendment, "unknown_dependency");
    assert_eq!(
        one(
            &s,
            "SELECT dependencies_json FROM runtime_nodes WHERE stage='review'"
        ),
        r#"["required"]"#
    );
}

#[test]
fn active_sprint_planning_amends_read_only_work_with_empty_verification() {
    let (_p, s) = setup();
    let (task, _) = started_with_policy(
        &s,
        1,
        "Plan the sprint",
        Some(NativeExecutionPolicy::SprintPlanning),
    );
    begin_plan(
        &s,
        &task,
        &json!({"tasks":[node("study", "explorer", &[])],"verification":[]}),
    );
    let mut args = active_plan_args(&s);
    args["plan"]["tasks"][0]["objective"] = json!("Include the active sprint");
    let mut writer = args.clone();
    writer["plan"]["tasks"][0]["role"] = json!("backend-dev");
    assert_amend_refused(&s, &task, &writer, "read_only_task_writer_refused");
    let receipt = s
        .write(|db| plan::amend_active_tx(db, &task, &args))
        .unwrap();
    assert_eq!(receipt["changed"], true);
    assert_eq!(active_plan_args(&s)["plan"], args["plan"]);
}

#[test]
fn active_diagnosis_gates_new_work_with_or_without_consultation() {
    use cortex_core::lifecycle::{diagnosis, event_tx};
    for consultation in [false, true] {
        let (_p, s) = setup();
        let (task, _) = started(&s, 1);
        s.write(|db| {
            event_tx(db, &task, diagnosis::REQUIRED, json!({"scenarios":["test repair"]}))?;
            if consultation {
                event_tx(db, &task, "REPLAN_REQUEST_ACCEPTED",
                    json!({"operation":"escalation_request","revision":0,"proposal":{"reason":"Independent advice"}}))?;
            }
            Ok(())
        }).unwrap();
        begin_plan(
            &s,
            &task,
            &json!({"tasks":[node("fix", "general", &[])],"verification":[["cargo","test"]]}),
        );
        let mut args = active_plan_args(&s);
        args["plan"]["tasks"]
            .as_array_mut()
            .unwrap()
            .push(node("new", "explorer", &[]));
        s.write(|db| plan::amend_active_tx(db, &task, &args))
            .unwrap();
        let expected = if consultation {
            json!(["_consultation", diagnosis::NODE])
        } else {
            json!([diagnosis::NODE])
        };
        assert_eq!(
            one(
                &s,
                "SELECT dependencies_json FROM runtime_nodes WHERE node_id='new'"
            ),
            expected.to_string()
        );
        let active: Value =
            serde_json::from_str(&one(&s, "SELECT plan_json FROM runtime_tasks")).unwrap();
        assert_eq!(
            active["tasks"].as_array().unwrap().last().unwrap()["dependencies"],
            expected
        );
    }
}

#[test]
fn active_consultation_plan_preserves_runtime_node_and_gates_new_work() {
    let (_p, s) = setup();
    let (task, _) = started(&s, 1);
    // Record an escalation through its retained input and let plan intake insert the gate.
    s.write(|db| {
        cortex_core::lifecycle::event_tx(db, &task, "REPLAN_REQUEST_ACCEPTED",
            json!({"operation":"escalation_request","revision":0,"proposal":{"reason":"Independent advice"}}))?;
        Ok(())
    }).unwrap();
    let proposed = json!({"tasks":[node("study", "explorer", &[]), node("followup", "general", &["study"])],
        "verification":[["cargo","test"]]});
    begin_plan(&s, &task, &proposed);
    s.write(|db| {
        db.execute("UPDATE runtime_nodes SET status='running',assignment_ref='a-consult' WHERE task_id=? AND node_id='_consultation'", [&task])?;
        Ok(())
    }).unwrap();
    let before: Value =
        serde_json::from_str(&one(&s, "SELECT plan_json FROM runtime_tasks")).unwrap();
    assert_eq!(before["tasks"][0]["id"], "_consultation");
    let mut args = active_plan_args(&s);
    assert_eq!(args["plan"], support::with_goal(&proposed));
    let unchanged = s
        .write(|db| plan::amend_active_tx(db, &task, &args))
        .unwrap();
    assert_eq!(unchanged["changed"], false);
    assert_eq!(count(&s, "PLAN_AMENDED"), 0);

    let mut forged = args.clone();
    forged["plan"]["tasks"][0]["id"] = json!("_consultation");
    assert_amend_refused(&s, &task, &forged, "duplicate_or_invalid_node");
    forged = args.clone();
    forged["plan"]["tasks"][0]["role"] = json!("senior-consultant");
    assert_amend_refused(&s, &task, &forged, "runtime_reserved_role");
    forged = args.clone();
    forged["plan"]["tasks"][0]["dependencies"] = json!(["_consultation"]);
    assert_amend_refused(&s, &task, &forged, "unknown_dependency");

    args["plan"]["tasks"][0]["objective"] = json!("Study the guidance");
    args["plan"]["tasks"]
        .as_array_mut()
        .unwrap()
        .push(node("new", "explorer", &[]));
    let receipt = s
        .write(|db| plan::amend_active_tx(db, &task, &args))
        .unwrap();
    assert_eq!(receipt["changed"], true);
    assert_eq!(active_plan_args(&s)["plan"], args["plan"]);
    let after: Value =
        serde_json::from_str(&one(&s, "SELECT plan_json FROM runtime_tasks")).unwrap();
    assert_eq!(after["tasks"][0], before["tasks"][0]);
    assert_eq!(after["tasks"][1]["dependencies"], json!(["_consultation"]));
    assert_eq!(after["tasks"][2], before["tasks"][2]);
    assert_eq!(after["tasks"][3]["dependencies"], json!(["_consultation"]));
    assert_eq!(one(&s, "SELECT status || ':' || assignment_ref FROM runtime_nodes WHERE node_id='_consultation'"), "running:a-consult");
    assert_eq!(
        one(
            &s,
            "SELECT dependencies_json FROM runtime_nodes WHERE node_id='new'"
        ),
        r#"["_consultation"]"#
    );
    assert_eq!(count(&s, "PLAN_AMENDED"), 1);
}

#[test]
fn coordinator_replan_does_not_cancel_running_work() {
    let (_p, store) = setup();
    let (task, _) = started(&store, 1);
    working(&store, &task, "EXECUTING", "execution");
    let error = store
        .write(|db| {
            domain::propose_replan_tx(
                db,
                &task,
                "coordinator",
                "revise",
                "replan_request",
                &json!({"reason":"Future work has changed"}),
            )
        })
        .unwrap_err();
    assert_eq!(error.code(), "active_plan_node_already_claimed");
    assert_eq!(one(&store, "SELECT state FROM runtime_tasks"), "EXECUTING");
    assert_eq!(
        one(
            &store,
            "SELECT status || ':' || assignment_ref FROM runtime_nodes"
        ),
        "running:a-n"
    );
    assert_eq!(count(&store, "LIVE_ASSIGNMENTS_CANCELLED"), 0);
    assert_eq!(count(&store, "REPLAN_REQUEST_ACCEPTED"), 0);
}

#[test]
fn reopening_one_outcome_preserves_the_original_result_and_links_the_followup() {
    use cortex_core::{channels, lifecycle::event_tx, ownership::OwnerEpoch};
    let (_p, s) = setup();
    let (task, execution) = started(&s, 1);
    let mut producer = node("fix", "general", &[]);
    producer["delivers"] = json!(["issue"]);
    let mut sibling = node("docs", "general", &[]);
    sibling["scope"] = json!(["docs"]);
    sibling["delivers"] = json!(["guide"]);
    begin_plan(
        &s,
        &task,
        &json!({
            "review_policy":{"intermediate":true},
            "tasks":[producer,sibling,node("publish", "general", &["fix"])],
            "verification":[["cargo","test"]],
            "verification_outcomes_by_command":[{"argv":["cargo","test"],"outcomes":["issue"]}],
            "outcomes":[{"id":"issue","statement":"Fix issue 7","ready_action":{"repository":"org/repo","issue":7}},
                        {"id":"guide","statement":"Write the guide"}]
        }),
    );
    s.write(|db| {
        for id in ["fix", "docs"] {
            let digest = "a".repeat(64);
            let result = json!({"report_ref":id,"report_digest":digest,"checks":[]});
            db.execute("INSERT INTO reports VALUES (?,?,'report',?,'now')",
                (id, &task, format!("{id}.md")))?;
            db.execute("INSERT INTO editions(report_id,title,summary,author,updated_at,digest,size_bytes)
                VALUES (?,'Result','Done','worker','now',?,10)", (id, digest))?;
            db.execute("UPDATE runtime_nodes SET status='completed',assignment_ref=?,result_json=?
                WHERE task_id=? AND node_id=?", (id, result.to_string(), &task, id))?;
            event_tx(db, &task, "WORKER_COMPLETED", json!({"assignment_ref":id,"result":result}))?;
        }
        Ok(())
    }).unwrap();
    say(&s, &execution, "owner-steer", "Issue 7 must also handle empty input.").unwrap();
    say(&s, &execution, "other", "What did the guide cover?").unwrap();
    let mut args = active_plan_args(&s);
    args["request_key"] = json!("reopen");
    args["invalidate_outcomes"] = json!([{"outcome":"issue","reason":"Empty input is now required."}]);
    s.write(|db| {
        let owner = db.query_row("SELECT owner_ref,epoch FROM task_owners WHERE task_id=?", [&task],
            |r| Ok(OwnerEpoch { owner:r.get(0)?, epoch:r.get(1)? }))?;
        let credential = channels::issue_tx(db, &task, &owner, channels::Principal::ActiveSteering)?;
        let channel = &credential.channel_id;
        db.execute("UPDATE delegation_provisioning SET step='ready',status='ready',engine_session_ref='fixture-session'
            WHERE channel_id=?", [channel])?;
        let identity = channels::authenticate(db, channel, credential.secret(), true)?;
        let through = steering::active_watermark(db, &task, 0)?.unwrap();
        let (handoff, inputs) = steering::hand_active_tx(db, &task, channel, 0, through)?;
        assert_eq!(inputs.len(), 2);
        let receipt = steering::active_action_tx(db, &identity, channel, "steer_plan", &args)?;
        assert_eq!(receipt["changed"], true);
        assert_ne!(receipt["plan_digest"], args["expected_plan"]);
        assert_eq!(
            steering::active_action_tx(db, &identity, channel, "steer_plan", &args)?,
            receipt
        );
        let spec = cortex_core::lifecycle::outcome_readiness::specs(db, &task)?.remove(0);
        assert_eq!(receipt["nodes"]["added"], json!([spec.node]));
        assert!(cortex_core::lifecycle::outcome_readiness::execution(db, &task, &spec)?.is_none());
        db.execute("INSERT INTO acp_host_sessions(session_id,project_root,task_id,client_info,client_capabilities,mcp_servers,created_at)
            VALUES ('display','/fixture',?,'{\"name\":\"cortex-native\"}','{}','[]','now')", [&task])?;
        db.execute("INSERT INTO host_transcript(session_id,seq,kind,text,message_id,created_at)
            VALUES ('display',0,'agent_message','Reopened issue 7',?,'now')", [format!("{}:reply",identity.attempt)])?;
        let chunk = event_tx(db, &task, "NATIVE_STEERING_REPLY_CHUNK",
            json!({"channel_id":channel,"handoff":handoff,"display_session":"display","seq":0}))?;
        let reply = event_tx(db, &task, "NATIVE_TURN_SETTLED",
            json!({"channel_id":channel,"stop_reason":"end_turn","handoff":handoff,"reply_chunk":chunk}))?;
        assert!(steering::confirm_active_tx(db, &task, channel, reply)?);
        assert!(!steering::confirm_active_tx(db, &task, channel, reply)?);
        let owed = steering::undelivered(db, &task)?;
        assert_eq!(owed.len(), 1);
        assert_eq!(owed[0]["request"], "other");
        Ok(())
    }).unwrap();
    assert_eq!(count(&s, "PLAN_AMENDED"), 1);
    assert_eq!(count(&s, "OUTCOME_EVIDENCE_INVALIDATED"), 1);
    assert_eq!(one(&s, "SELECT status || ':' || assignment_ref || ':' || json_extract(result_json,'$.report_ref') FROM runtime_nodes WHERE node_id='fix'"), "completed:fix:fix");
    let followup = one(&s, "SELECT json_extract(payload_json,'$.followup_node') FROM runtime_events WHERE type='OUTCOME_EVIDENCE_INVALIDATED'");
    assert_eq!(one(&s, "SELECT node_id FROM runtime_nodes WHERE status='pending' AND dependencies_json='[\"fix\"]'"), followup);
    assert_eq!(
        one(
            &s,
            "SELECT dependencies_json FROM runtime_nodes WHERE node_id='publish'"
        ),
        json!(["fix", followup]).to_string()
    );
    let current = active_plan_args(&s);
    assert_eq!(current["plan"]["tasks"][0]["delivers"], json!([]));
    assert_eq!(current["plan"]["tasks"][3]["id"], followup);
    assert_eq!(current["plan"]["tasks"][3]["delivers"], json!(["issue"]));
    assert_eq!(
        one(
            &s,
            "SELECT assignment_ref FROM runtime_nodes WHERE node_id='docs'"
        ),
        "docs"
    );
}

#[test]
fn failed_live_page_does_not_mask_new_input_or_repeat_the_same_turn() {
    use steering::ClaimBoundary::{Full, Refill};
    let (_p, store) = setup();
    let (task, execution) = started(&store, 1);
    working(&store, &task, "EXECUTING", "execution");
    say(&store, &execution, "one", "First guidance").unwrap();
    let failed_through = store
        .read(|db| {
            assert!(steering::defer_claim(db, &task, Refill)?);
            assert!(steering::defer_claim(
                db,
                &task,
                Full { failed_through: 0 }
            )?);
            let last = steering::active_watermark(db, &task, 0)?.unwrap();
            assert!(!steering::defer_claim(
                db,
                &task,
                Full {
                    failed_through: last
                }
            )?);
            assert_eq!(steering::pending(db, &task)?.len(), 1);
            Ok(last)
        })
        .unwrap();
    say(&store, &execution, "two", "New guidance").unwrap();
    store
        .read(|db| {
            assert!(steering::defer_claim(db, &task, Full { failed_through })?);
            assert!(steering::defer_claim(db, &task, Refill)?);
            Ok(())
        })
        .unwrap();
}

#[test]
fn an_unobserved_active_handoff_survives_and_only_its_own_committed_reply_can_confirm() {
    use cortex_core::lifecycle::event_tx;
    let (_p, s) = setup();
    let (task, execution) = started(&s, 1);
    working(&s, &task, "EXECUTING", "execution");
    say(&s, &execution, "one", "First guidance").unwrap();
    say(&s, &execution, "two", "Second guidance").unwrap();
    let abandoned = s
        .write(|db| {
            let watermark = steering::active_watermark(db, &task, 0)?.unwrap();
            let (handoff, handed) = steering::hand_active_tx(db, &task, "lost", 0, watermark)?;
            assert_eq!(
                handed.iter().map(|m| &m["request"]).collect::<Vec<_>>(),
                vec![&json!("one"), &json!("two")]
            );
            assert_eq!(steering::active_watermark(db, &task, 0)?, None);
            assert_eq!(completion::pending_input_tx(db, &task)?.len(), 2);
            Ok(handoff)
        })
        .unwrap();
    say(&s, &execution, "three", "Third guidance").unwrap();
    let (handoff, chunk) = s.write(|db| {
        let channel = "current";
        db.execute("INSERT INTO trusted_channels(channel_id,secret_hash,task_id,principal_thread_id,role,attempt_id,owner_epoch,issued_at)
            VALUES (?,'x',?,'thread','coordinator','fixture-attempt',1,'now')", (channel, &task))?;
        db.execute("INSERT INTO acp_host_sessions(session_id,project_root,task_id,client_info,client_capabilities,mcp_servers,created_at)
            VALUES ('display','/fixture',?,'{\"name\":\"cortex-native\"}','{}','[]','now')", [&task])?;
        event_tx(db, &task, "NATIVE_ACTIVE_STEER_CHANNEL", json!({"channel_id":channel}))?;
        let through = steering::active_watermark(db, &task, 0)?.unwrap();
        let (handoff, handed) = steering::hand_active_tx(db, &task, channel, 0, through)?;
        assert_eq!(handed.iter().map(|m| &m["request"]).collect::<Vec<_>>(), vec![&json!("three")]);
        db.execute("INSERT INTO host_transcript(session_id,seq,kind,text,message_id,created_at)
            VALUES ('display',0,'agent_message','Visible reply','fixture-attempt:reply','now')", [])?;
        let chunk = event_tx(db, &task, "NATIVE_STEERING_REPLY_CHUNK",
            json!({"channel_id":channel,"handoff":handoff,"display_session":"display","seq":0}))?;
        Ok((handoff, chunk))
    }).unwrap();
    say(&s, &execution, "four", "After the handoff").unwrap();
    s.write(|db| {
        let channel = "current";
        for (stop, linked_handoff, receipt) in [
            ("cancelled", handoff, Some(chunk)),
            ("max_tokens", handoff, Some(chunk)),
            ("max_turn_requests", handoff, Some(chunk)),
            ("end_turn", abandoned, Some(chunk)),
            ("end_turn", handoff, None),
            ("end_turn", handoff, Some(chunk + 10_000)),
        ] {
            let reply = event_tx(db, &task, "NATIVE_TURN_SETTLED",
                json!({"channel_id":channel,"stop_reason":stop,"handoff":linked_handoff,"reply_chunk":receipt}))?;
            assert!(!steering::confirm_active_tx(db, &task, channel, reply)?);
        }
        assert_eq!(completion::pending_input_tx(db, &task)?.len(), 4);
        let reply = event_tx(db, &task, "NATIVE_TURN_SETTLED",
            json!({"channel_id":channel,"stop_reason":"end_turn","handoff":handoff,"reply_chunk":chunk}))?;
        assert!(!steering::confirm_active_tx(db, &task, "lost", reply)?);
        assert!(steering::confirm_active_tx(db, &task, channel, reply)?);
        assert!(!steering::confirm_active_tx(db, &task, channel, reply)?);
        assert_eq!(steering::pending(db, &task)?.iter().map(|m| m["request"].as_str().unwrap().to_owned()).collect::<Vec<_>>(),
            vec!["one", "two", "four"]);
        let pending = completion::pending_input_tx(db, &task)?;
        assert_eq!(pending.len(), 4);
        assert_eq!(pending.iter().filter(|item| {
            item["kind"] == "undelivered_steering" && item["message"]["coordination_required"] == true
        }).count(), 1);
        Ok(())
    }).unwrap();
    assert_eq!(count(&s, "STEERING_DELIVERED"), 1);
    // The visible prose reply was delivered, but it did not prove a plan or
    // worker action. It must reach the next ordinary coordinator boundary once.
    assert_eq!(count(&s, "STEERING_APPLIED"), 0);
    assert_eq!(count(&s, "STEERING_COORDINATION_REQUIRED"), 1);
    let ordinary = s.write(|db| hand_ordinary(db, &task)).unwrap();
    assert_eq!(ordinary.len(), 1);
    assert_eq!(ordinary[0]["request"], "three");
    assert_eq!(ordinary[0]["text"], "Third guidance");
    assert_eq!(ordinary[0]["coordination_required"], true);
    assert!(steering::guidance_prompt(&ordinary).contains("delivered history"));
    assert_eq!(confirmed_prompt(&s, &task), 1);
    assert_eq!(count(&s, "STEERING_COORDINATION_DELIVERED"), 1);
    assert!(s.write(|db| hand_ordinary(db, &task)).unwrap().is_empty());
    assert_eq!(one(&s, "SELECT state FROM runtime_tasks"), "EXECUTING");
    assert_eq!(one(&s, "SELECT status FROM runtime_nodes"), "running");
}

#[test]
fn a_message_during_work_review_or_verification_interrupts_nothing() {
    for (n, (state, stage)) in [
        ("EXECUTING", "execution"),
        ("REVIEWING", "review"),
        ("VERIFYING", "execution"),
    ]
    .into_iter()
    .enumerate()
    {
        let (_p, s) = setup();
        let (task, execution) = started(&s, n);
        working(&s, &task, state, stage);
        // Recorded although a worker process is live: nothing needs to settle first.
        let receipt = say(&s, &execution, "steer", "Use the other output").unwrap();
        assert_eq!(receipt["outcome"], "recorded");
        assert_eq!(receipt["state"], state, "{state}: the task state changed");
        assert_eq!(one(&s, "SELECT status FROM runtime_nodes"), "running");
        assert_eq!(
            one(&s, "SELECT state FROM capacity_reservations"),
            "reserved"
        );
        assert_eq!(count(&s, "TURN_INTERRUPTED"), 0, "{state}");
        assert_eq!(count(&s, "LIVE_ASSIGNMENTS_CANCELLED"), 0, "{state}");
        assert_eq!(one(&s, "SELECT json_extract(payload_json,'$.delivery') FROM runtime_events WHERE type='USER_STEERING'"), "boundary");
        // Not a boundary while the node runs: nothing is applied yet.
        assert!(!s.write(|db| steering::apply_pending_tx(db, &task)).unwrap());
        assert_eq!(s.read(|db| steering::pending(db, &task)).unwrap().len(), 1);
        // The same request replays its receipt and is never recorded twice.
        let request = control::canonical_request(
            json!({"projectId":"p","executionId":execution,"requestId":"steer","action":"prompt","text":"Use the other output"}),
            None,
        )
        .unwrap();
        assert_eq!(
            control::replay(&s, "p", "owner", &request).unwrap(),
            Some(receipt)
        );
        assert_eq!(
            say(&s, &execution, "steer", "Use the other output")
                .unwrap_err()
                .code(),
            "native_control_already_recorded"
        );
        assert_eq!(count(&s, "USER_STEERING"), 1);
    }
}

#[test]
fn pending_messages_apply_after_the_work_and_reach_the_coordinator_once_in_order_across_restarts() {
    let (p, s) = setup();
    let (task, execution) = started(&s, 0);
    working(&s, &task, "EXECUTING", "execution");
    say(&s, &execution, "first", "First guidance").unwrap();
    say(&s, &execution, "second", "Second guidance").unwrap();
    // The worker, review and verification finish; the revision reaches reconciliation.
    s.write(|db| {
        db.execute("UPDATE runtime_nodes SET status='completed'", [])?;
        db.execute("UPDATE capacity_reservations SET state='released'", [])?;
        db.execute(
            "UPDATE runtime_tasks SET state='RECONCILING',synthesis='Unconfirmed.' WHERE task_id=?",
            [&task],
        )?;
        Ok(())
    })
    .unwrap();
    // A completion never passes a message still waiting for the coordinator.
    assert_eq!(
        s.write(|db| completion::complete_tx(db, &task, &completion::EvidenceSnapshot::default()))
            .unwrap_err()
            .code(),
        "completion_pending_input"
    );
    // Service restart between record and delivery: the store alone carries them.
    drop(s);
    let s = p.open();
    let delivered = s.write(|db| hand_ordinary(db, &task)).unwrap();
    let texts: Vec<_> = delivered
        .iter()
        .map(|m| m["text"].as_str().unwrap())
        .collect();
    assert_eq!(texts, ["First guidance", "Second guidance"]);
    let prompt = steering::guidance_prompt(&delivered);
    assert!(
        prompt.contains("1. First guidance") && prompt.contains("2. Second guidance"),
        "{prompt}"
    );
    assert_eq!(
        one(
            &s,
            "SELECT state||':'||coalesce(synthesis,'') FROM runtime_tasks"
        ),
        "PLANNING:"
    );
    assert_eq!(count(&s, "STEERING_APPLIED"), 2);
    assert_eq!(
        (
            count(&s, "STEERING_HANDED"),
            count(&s, "STEERING_DELIVERED")
        ),
        (2, 0)
    );
    // The service dies after the hand-over, before the engine replied: the next
    // coordinator turn is handed both again, marked repeated, and nothing is lost.
    drop(s);
    let s = p.open();
    let again = s.write(|db| hand_ordinary(db, &task)).unwrap();
    assert_eq!(again.len(), 2);
    assert!(again.iter().all(|m| m["repeated"] == true));
    assert!(steering::guidance_prompt(&again).contains("1. (repeated) First guidance"));
    // That turn's prompt reply is observed: both are delivered, once each.
    assert_eq!(confirmed_prompt(&s, &task), 2);
    assert_eq!(count(&s, "STEERING_DELIVERED"), 2);
    let states = s.read(|db| steering::message_states(db, &task)).unwrap();
    assert!(
        states
            .iter()
            .all(|m| m["delivery"] == "delivered" && m["deliveredAt"].is_string()),
        "{states:?}"
    );
    // Another restart: a delivered message is never delivered again.
    drop(s);
    let s = p.open();
    assert!(s.write(|db| hand_ordinary(db, &task)).unwrap().is_empty());
    assert_eq!(count(&s, "STEERING_DELIVERED"), 2);
}
fn hand_ordinary(
    db: &rusqlite::Transaction<'_>,
    task: &str,
) -> cortex_core::CoreResult<Vec<Value>> {
    steering::apply_pending_tx(db, task)?;
    db.execute("INSERT OR IGNORE INTO trusted_channels(channel_id,secret_hash,task_id,principal_thread_id,role,owner_epoch,issued_at)
        VALUES ('ch_coordinator','x',?,'thread','coordinator',1,'now')", [task])?;
    Ok(steering::hand_ordinary_tx(db, task, "ch_coordinator")?.1)
}

/// Reply to the most recent fixture handoff on its actual channel.
fn confirmed_prompt(s: &Store, task: &str) -> usize {
    s.write(|db| {
        let handoff: i64 = db.query_row(
            "SELECT max(id) FROM runtime_events WHERE task_id=? AND type='NATIVE_ORDINARY_STEER_HANDOFF'",
            [task], |row| row.get(0),
        )?;
        let reply = cortex_core::lifecycle::event_tx(db, task, "NATIVE_TURN_SETTLED",
            json!({"channel_id":"ch_coordinator","stop_reason":"end_turn","ordinary_handoff":handoff}))?;
        let confirmed = steering::confirm_ordinary_tx(db, task, reply)?;
        assert_eq!(steering::confirm_ordinary_tx(db, task, reply)?, 0);
        Ok(confirmed)
    })
    .unwrap()
}

#[test]
fn ordinary_steering_survives_cancel_refusal_and_unrelated_settlements() {
    use cortex_core::lifecycle::event_tx;
    let (_p, s) = setup();
    let (task, execution) = started(&s, 0);
    say(&s, &execution, "owner-change", "Stop before publication").unwrap();
    s.write(|db| {
        steering::apply_pending_tx(db, &task)?;
        // Historical attempts have only a request ID. They may prove a repeat,
        // but afford no prompt identity for an acknowledgement.
        event_tx(db, &task, "STEERING_HANDED", json!({"request":"owner-change"}))?;
        for channel in ["ordinary", "other"] {
            db.execute("INSERT INTO trusted_channels(channel_id,secret_hash,task_id,principal_thread_id,role,owner_epoch,issued_at)
                VALUES (?,'x',?,'thread','coordinator',1,'now')", (channel, &task))?;
        }
        let settle = |channel, handoff: Option<i64>, reason| {
            let reply = event_tx(db, &task, "NATIVE_TURN_SETTLED", json!({
                "channel_id":channel,"ordinary_handoff":handoff,"stop_reason":reason
            }))?;
            steering::confirm_ordinary_tx(db, &task, reply)
        };
        assert_eq!(settle("ordinary", None, "end_turn")?, 0);
        for reason in ["cancelled", "refusal", "max_tokens"] {
            let (handoff, handed) = steering::hand_ordinary_tx(db, &task, "ordinary")?;
            assert_eq!(handed[0]["repeated"], true);
            assert_eq!(settle("ordinary", handoff, reason)?, 0);
            assert_eq!(settle("ordinary", None, "end_turn")?, 0);
            assert_eq!(settle("ordinary", handoff, "end_turn")?, 0);
            assert_eq!(steering::undelivered(db, &task)?.len(), 1);
        }
        let (handoff, _) = steering::hand_ordinary_tx(db, &task, "ordinary")?;
        assert_eq!(settle("other", handoff, "end_turn")?, 0);
        assert_eq!(settle("ordinary", handoff, "end_turn")?, 1);
        assert!(steering::undelivered(db, &task)?.is_empty());
        Ok(())
    }).unwrap();
    assert_eq!(count(&s, "STEERING_DELIVERED"), 1);
}

#[test]
fn a_message_to_a_task_whose_worker_asked_the_owner_waits_for_the_boundary() {
    let (_p, s) = setup();
    let (task, execution) = started(&s, 0);
    working(&s, &task, "EXECUTING", "execution");
    // The worker's own question (an assignment wait) is open.
    s.write(|db| {
        db.execute("INSERT INTO pending_questions(id,task_id,assignment_ref,dedup_key,text,options_json,status,created_at)
            VALUES ('wq',?,'a-n','wq','Which output?','[\"A\",\"B\"]','open','0')", [&task])?;
        Ok(())
    })
    .unwrap();
    let receipt = say(&s, &execution, "steer", "Prefer the short output").unwrap();
    assert_eq!(receipt["state"], "EXECUTING");
    assert_eq!(count(&s, "TURN_INTERRUPTED"), 0);
    assert_eq!(
        one(&s, "SELECT status FROM pending_questions WHERE id='wq'"),
        "open"
    );
    assert_eq!(one(&s, "SELECT status FROM runtime_nodes"), "running");
    assert_eq!(one(&s, "SELECT json_extract(payload_json,'$.delivery') FROM runtime_events WHERE type='USER_STEERING'"), "boundary");
}

#[test]
fn allow_write_lifts_exactly_the_owners_own_denial() {
    let (_p, s) = setup();
    let (task, execution) = started(&s, 0);
    say(
        &s,
        &execution,
        "deny",
        "deny-write: secrets deny-write: docs/guide.md",
    )
    .unwrap();
    // Lifting a path never denied, or natural language, changes nothing.
    say(
        &s,
        &execution,
        "other",
        "allow-write: src please let it write secrets again",
    )
    .unwrap();
    assert_eq!(
        s.read(|db| steering::denials(db, &task)).unwrap(),
        ["docs/guide.md", "secrets"]
    );
    // A lift of a path inside a denied directory is not that denial: nothing is lifted.
    say(&s, &execution, "inside", "allow-write: secrets/key.txt").unwrap();
    assert_eq!(
        s.read(|db| steering::denials(db, &task)).unwrap(),
        ["docs/guide.md", "secrets"]
    );
    // The exact path, normalized like the denial, is lifted.
    say(&s, &execution, "lift", "ALLOW-WRITE: ./secrets/").unwrap();
    assert_eq!(
        s.read(|db| steering::denials(db, &task)).unwrap(),
        ["docs/guide.md"]
    );
    // One message never both denies and allows a path; an outside path refuses whole.
    assert_eq!(
        say(&s, &execution, "both", "deny-write: a allow-write: a")
            .unwrap_err()
            .code(),
        "write_rule_conflict"
    );
    assert_eq!(
        say(&s, &execution, "out", "allow-write: ../x")
            .unwrap_err()
            .code(),
        "gateway_path_denied"
    );
    // The desktop's Remove control lifts one denial in force, idempotently, and nothing else.
    let lift = |key: &str, path: &str| {
        let request = control::canonical_request(
            json!({"projectId":"p","executionId":execution,"requestId":key,"action":"allow_write","path":path}),
            None,
        )
        .unwrap();
        control::admit_input(&s, "p", "owner", &request, None)
            .and_then(|_| control::finish(&s, "p", "owner", &request, false))
    };
    assert_eq!(
        lift("remove-unknown", "src").unwrap_err().code(),
        "write_denial_unknown"
    );
    lift("remove", "docs/guide.md").unwrap();
    assert!(s
        .read(|db| steering::denials(db, &task))
        .unwrap()
        .is_empty());
    assert_eq!(count(&s, "OWNER_WRITE_ALLOWED"), 1);
    // A later plan touching a lifted path is accepted again.
    let plan = json!({"tasks":[{"id":"n","role":"backend-dev","objective":"Work","dependencies":[],"scope":["secrets"],"model":"auto"}],
        "verification":[["cargo","test"]]});
    s.write(|db| {
        plan::accept_tx(
            db,
            &task,
            "coordinator",
            "after-lift",
            &support::with_goal(&plan),
        )
    })
    .unwrap();
    // The capsule shows the current (empty) set.
    let capsule = s
        .read(|db| cortex_core::recovery_context::snapshot(db, &task))
        .unwrap();
    assert_eq!(capsule["owner_write_denials"]["paths"], json!([]));
}

/// Owner decision 2026-11-23: the project's rule files carry no default write
/// protection; the runtime approves a task's edit of them. Only an explicit owner
/// `deny-write:` protects one, and `allow-write:` lifts that again.
#[test]
fn rule_files_are_writable_unless_the_owner_denies_them() {
    let (_p, s) = setup();
    let (task, execution) = started(&s, 0);
    assert!(s
        .read(|db| steering::rule_file_protections(db, &task))
        .unwrap()
        .is_empty());
    assert!(s
        .read(|db| steering::write_denials(db, &task))
        .unwrap()
        .is_empty());
    let capsule = s
        .read(|db| cortex_core::recovery_context::snapshot(db, &task))
        .unwrap();
    assert_eq!(capsule["rule_file_protection"]["paths"], json!([]));
    say(&s, &execution, "deny", "deny-write: AGENTS.md").unwrap();
    assert_eq!(
        s.read(|db| steering::write_denials(db, &task)).unwrap(),
        ["AGENTS.md"]
    );
    say(&s, &execution, "lift", "allow-write: AGENTS.md").unwrap();
    assert!(s
        .read(|db| steering::write_denials(db, &task))
        .unwrap()
        .is_empty());
}

#[test]
fn a_queued_message_is_taken_only_at_a_boundary() {
    let (_p, s) = setup();
    let (task, execution) = started(&s, 0);
    working(&s, &task, "EXECUTING", "execution");
    let request = control::canonical_request(
        json!({"projectId":"p","executionId":execution,"requestId":"q1","action":"prompt","text":"Queued","queued":true}),
        None,
    )
    .unwrap();
    // A question the coordinator asked the owner: a queued message is never a restart, so it
    // stays queued (nothing is kept). The service takes queued messages only at a boundary.
    s.write(|db| {
        db.execute("UPDATE runtime_tasks SET state='RECONCILING' WHERE task_id=?", [&task])?;
        db.execute("INSERT INTO pending_questions(id,task_id,dedup_key,text,options_json,status,created_at)
            VALUES ('cq',?,'cq','How?','[\"A\"]','open','0')", [&task])?;
        Ok(())
    })
    .unwrap();
    assert_eq!(
        control::admit_input(&s, "p", "owner", &request, None)
            .err()
            .unwrap()
            .code(),
        "queued_message_not_at_boundary"
    );
    s.write(|db| {
        db.execute("UPDATE pending_questions SET status='answered'", [])?;
        db.execute("UPDATE runtime_nodes SET status='completed'", [])?;
        db.execute("UPDATE capacity_reservations SET state='released'", [])?;
        Ok(())
    })
    .unwrap();
    control::admit_input(&s, "p", "owner", &request, None).unwrap();
    control::finish(&s, "p", "owner", &request, false).unwrap();
    assert_eq!(one(&s, "SELECT json_extract(payload_json,'$.delivery') FROM runtime_events WHERE type='USER_STEERING'"), "boundary");
    assert_eq!(s.write(|db| hand_ordinary(db, &task)).unwrap().len(), 1);
}

#[test]
fn direct_answer_defers_unseen_steering_but_accepts_the_handed_prompt() {
    let (_p, s) = setup();
    let (task, execution) = started(&s, 0);
    let answer = |key: &str, text: &str| {
        s.write(|db| {
            cortex_core::lifecycle::reconciliation::submit_answer_tx(
                db,
                &task,
                "ch_coordinator",
                key,
                &json!({"text":text,"informational":true,"informational_reason":"A date only."}),
                None,
            )
        })
        .unwrap()
    };
    say(&s, &execution, "date", "Also give the release date").unwrap();
    let deferred = answer("first", "The release is scheduled.");
    assert_eq!(deferred["recorded"], false);
    assert_eq!(deferred["state"], "PLANNING");
    assert_eq!(count(&s, "ANSWER_SUBMITTED"), 0);
    assert_eq!(count(&s, "TASK_ANSWERED"), 0);
    assert_eq!(one(&s, "SELECT synthesis FROM runtime_tasks"), "");
    assert_eq!(
        one(
            &s,
            "SELECT count(*) FROM host_transcript WHERE message_id LIKE 'answer:%'"
        ),
        "0"
    );
    let handed = s.write(|db| hand_ordinary(db, &task)).unwrap();
    assert_eq!(handed[0]["request"], "date");
    assert_eq!(answer("first", "The release is scheduled."), deferred);
    assert_eq!(
        answer("updated", "The release is on Monday.")["answered"],
        true
    );
    assert_eq!(confirmed_prompt(&s, &task), 1);
    assert_eq!(count(&s, "TASK_ANSWERED"), 1);
    assert_eq!(count(&s, "TURN_INTERRUPTED"), 0);
}

#[test]
fn direct_answer_queue_never_reopens_a_question_wait() {
    let (_p, s) = setup();
    let (task, execution) = started(&s, 0);
    let request = control::canonical_request(
        json!({"projectId":"p","executionId":execution,"requestId":"queued","action":"prompt",
            "text":"Also give the release date","queued":true}),
        None,
    )
    .unwrap();
    s.write(|db| {
        db.execute(
            "UPDATE runtime_tasks SET state='WAITING_USER',blocker='question' WHERE task_id=?",
            [&task],
        )?;
        Ok(())
    })
    .unwrap();
    assert_eq!(
        control::admit_input(&s, "p", "owner", &request, None)
            .err()
            .unwrap()
            .code(),
        "queued_message_not_at_boundary"
    );
    assert_eq!(one(&s, "SELECT blocker FROM runtime_tasks"), "question");
    assert_eq!(count(&s, "USER_STEERING"), 0);
}

#[test]
fn a_message_during_planning_returns_an_unstarted_plan_to_the_coordinator() {
    let (_p, s) = setup();
    let (task, execution) = started(&s, 0);
    assert_eq!(one(&s, "SELECT state FROM runtime_tasks"), "PLANNING");
    // Sent while the coordinator's planning turn runs.
    say(&s, &execution, "steer", "Also cover the docs").unwrap();
    assert_eq!(one(&s, "SELECT state FROM runtime_tasks"), "PLANNING");
    s.write(|db| {
        db.execute("UPDATE runtime_tasks SET state='PLAN_READY',revision=1 WHERE task_id=?", [&task])?;
        db.execute("INSERT INTO runtime_nodes VALUES (?,1,'n','worker-backend-dev','Work','[]','[\"src\"]','execution','pending',NULL,NULL)", [&task])?;
        Ok(())
    })
    .unwrap();
    assert!(s.write(|db| steering::apply_pending_tx(db, &task)).unwrap());
    assert_eq!(one(&s, "SELECT state FROM runtime_tasks"), "PLANNING");
    assert_eq!(one(&s, "SELECT status FROM runtime_nodes"), "cancelled");
    assert_eq!(s.write(|db| hand_ordinary(db, &task)).unwrap().len(), 1);
}

#[test]
fn a_message_to_a_task_waiting_for_the_owner_keeps_its_restart_delivery() {
    let (_p, s) = setup();
    let (task, execution) = started(&s, 0);
    s.write(|db| {
        db.execute("UPDATE runtime_tasks SET state='EXECUTING',revision=1 WHERE task_id=?", [&task])?;
        db.execute("INSERT INTO pending_questions(id,task_id,dedup_key,text,options_json,status,created_at)
            VALUES ('q',?,'q','Which output?','[\"A\",\"B\"]','open','0')", [&task])?;
        Ok(())
    })
    .unwrap();
    let receipt = say(&s, &execution, "steer", "Neither").unwrap();
    assert_eq!(receipt["state"], "PLANNING");
    assert_eq!(
        count(&s, "TURN_INTERRUPTED"),
        2,
        "admission and the relaunch interrupt, as before"
    );
    assert_eq!(one(&s, "SELECT json_extract(payload_json,'$.delivery') FROM runtime_events WHERE type='USER_STEERING'"), "restart");
    assert!(s
        .read(|db| steering::pending(db, &task))
        .unwrap()
        .is_empty());
    // Applied at once, and handed to the relaunched coordinator like any message.
    let handed = s.write(|db| hand_ordinary(db, &task)).unwrap();
    assert_eq!(handed.len(), 1);
    assert!(steering::guidance_prompt(&handed).starts_with("Owner input"));
}

#[test]
fn a_deny_write_rule_is_recorded_and_enforced() {
    let (_p, s) = setup();
    let (task, execution) = started(&s, 0);
    say(
        &s,
        &execution,
        "deny",
        "Keep going. deny-write: ./secrets//key.txt and DENY-WRITE: `docs`.",
    )
    .unwrap();
    assert_eq!(
        one(&s, "SELECT json_extract(payload_json,'$.deny_write') FROM runtime_events WHERE type='USER_STEERING'"),
        r#"["docs","secrets/key.txt"]"#
    );
    // Natural language and a made-up "allow" form neither add nor lift a denial.
    say(
        &s,
        &execution,
        "plain",
        "do not modify src; you may write docs again",
    )
    .unwrap();
    assert_eq!(
        s.read(|db| steering::denials(db, &task)).unwrap(),
        ["docs", "secrets/key.txt"]
    );
    // The coordinator sees the rule in its capsule.
    let capsule = s
        .read(|db| cortex_core::recovery_context::snapshot(db, &task))
        .unwrap();
    assert_eq!(
        capsule["owner_write_denials"]["paths"],
        json!(["docs", "secrets/key.txt"])
    );
    // A later plan touching a denied path is refused; a disjoint one is accepted.
    let plan = |scope: Value| {
        json!({"tasks":[{"id":"n","role":"backend-dev","objective":"Work","dependencies":[],"scope":scope,"model":"auto"}],
        "verification":[["cargo","test"]]})
    };
    assert_eq!(
        s.write(|db| plan::accept_tx(
            db,
            &task,
            "coordinator",
            "denied",
            &support::with_goal(&plan(json!(["secrets"])))
        ))
        .unwrap_err()
        .code(),
        "write_denied"
    );
    assert_eq!(
        s.write(|db| plan::accept_tx(
            db,
            &task,
            "coordinator",
            "docs-file",
            &support::with_goal(&plan(json!(["docs/guide.md"])))
        ))
        .unwrap_err()
        .code(),
        "write_denied"
    );
    s.write(|db| {
        plan::accept_tx(
            db,
            &task,
            "coordinator",
            "allowed",
            &support::with_goal(&plan(json!(["src"]))),
        )
    })
    .unwrap();
    // A worker's request for more scope on a denied path is refused too.
    s.write(|db| {
        db.execute(
            "UPDATE runtime_tasks SET state='EXECUTING' WHERE task_id=?",
            [&task],
        )?;
        Ok(())
    })
    .unwrap();
    assert_eq!(
        s.write(|db| domain::propose_replan_tx(
            db,
            &task,
            "worker",
            "scope",
            "scope_request",
            &json!({"scope":["secrets/key.txt"],"reason":"needed"})
        ))
        .unwrap_err()
        .code(),
        "scope_conflicts_with_user_policy"
    );
    // Another task carries no denial of this one.
    let (other, _) = started(&s, 1);
    assert!(s
        .read(|db| steering::denials(db, &other))
        .unwrap()
        .is_empty());
}

#[test]
fn a_denial_outside_the_project_refuses_the_whole_message() {
    let (_p, s) = setup();
    let (_task, execution) = started(&s, 0);
    let before = (
        count(&s, "USER_STEERING"),
        one(&s, "SELECT count(*) FROM host_transcript"),
    );
    for (n, text) in [
        "deny-write: ../outside",
        "deny-write: /etc/passwd",
        "deny-write: .git/hooks",
    ]
    .into_iter()
    .enumerate()
    {
        assert_eq!(
            say(&s, &execution, &format!("outside-{n}"), text)
                .unwrap_err()
                .code(),
            "gateway_path_denied",
            "{text}"
        );
    }
    assert_eq!(
        (
            count(&s, "USER_STEERING"),
            one(&s, "SELECT count(*) FROM host_transcript")
        ),
        before
    );
    assert_eq!(
        one(
            &s,
            "SELECT count(*) FROM runtime_requests WHERE request_key LIKE 'outside-%'"
        ),
        "0"
    );
}

#[test]
fn legacy_active_plan_accepts_only_unchanged_verification_contract_in_targeted_amendment() {
    let (_p, s) = setup();
    let (task, _) = started(&s, 1);
    let mut work = node("prepare", "general", &[]);
    work["delivers"] = json!(["prepare"]);
    begin_plan(
        &s,
        &task,
        &json!({
            "tasks":[work], "verification":[["cargo","test"]],
            "verification_requires_outcomes":["prepare"],
            "outcomes":[{"id":"prepare","statement":"Prepare"},
                {"id":"publish","statement":"Publish", "deferred":"After checks", "after_verification":true}]
        }),
    );
    // Simulate an already accepted plan from before the declaration existed.
    s.write(|db| {
        db.execute("UPDATE runtime_tasks SET plan_json=json_remove(plan_json,'$.verification_requires_outcomes') WHERE task_id=?", [&task])?;
        Ok(())
    }).unwrap();
    let original = active_plan_args(&s);
    let mut full = original.clone();
    full["plan"]["tasks"][0]["objective"] = json!("Refine preparation");
    assert_amend_refused(&s, &task, &full, "verification_outcomes_required");
    let mut changed_check = full.clone();
    changed_check["plan"]["verification"] = json!([["cargo", "check"]]);
    changed_check["plan"]["verification_requires_outcomes"] = json!([]);
    assert_amend_refused(&s, &task, &changed_check, "active_plan_verification_locked");
    full["plan"]["verification_requires_outcomes"] = json!(["prepare"]);
    let receipt = s
        .write(|db| plan::amend_active_tx(db, &task, &full))
        .unwrap();
    assert_eq!(receipt["changed"], true);
    let stored = active_plan_args(&s);
    assert_eq!(
        stored["plan"]["verification_requires_outcomes"],
        json!(["prepare"])
    );
    let mut erased = stored.clone();
    erased["plan"]["verification_requires_outcomes"] = json!([]);
    assert_amend_refused(
        &s,
        &task,
        &erased,
        "active_plan_verification_outcomes_locked",
    );
    let original = stored;
    let mut updated_node = original["plan"]["tasks"][0].clone();
    updated_node["objective"] = json!("Refine preparation again");
    let amendment = json!({"expected_plan": original["expected_plan"], "source_request":"owner-steer",
        "changes":{"upsert_tasks":[updated_node]}});
    let receipt = s
        .write(|db| plan::amend_active_tx(db, &task, &amendment))
        .unwrap();
    assert_eq!(receipt["changed"], true);
    assert_eq!(
        active_plan_args(&s)["plan"]["verification_requires_outcomes"],
        json!(["prepare"])
    );
}

fn owner_scope_fixture(message: &str) -> (support::Project, cortex_core::Store, String) {
    let (project, s) = setup();
    let (task, execution) = started(&s, 303);
    let mut retained = node("keep", "frontend-dev", &["exclude"]);
    retained["delivers"] = json!(["keep"]);
    let mut excluded = node("exclude", "general", &[]);
    excluded["delivers"] = json!(["exclude"]);
    let keep_check = json!(["test", "-f", "src/kept"]);
    let old_check = json!(["test", "-f", "src/excluded"]);
    begin_plan(
        &s,
        &task,
        &json!({
            "tasks":[excluded, retained],
            "outcomes":[{"id":"keep","statement":"Perform and verify the kept action."},
                        {"id":"exclude","statement":"Perform the excluded action."}],
            "verification":[keep_check, old_check],
            "verification_requires_outcomes":["keep","exclude"],
            "verification_outcomes_by_command":[
                {"argv":keep_check,"outcomes":["keep"]},
                {"argv":old_check,"outcomes":["exclude"]}
            ]
        }),
    );
    say(&s, &execution, "narrow", message).unwrap();
    s.write(|db| {
        db.execute(
            "UPDATE runtime_tasks SET state='PLANNING' WHERE task_id=?",
            [&task],
        )?;
        assert!(steering::apply_pending_tx(db, &task)?);
        Ok(())
    })
    .unwrap();
    (project, s, task)
}

#[test]
fn an_owner_message_with_removal_intent_confirms_the_scope_reduction_without_a_question() {
    use cortex_core::lifecycle::{scope_reduction, skill_proposals};
    let (project, s, task) = owner_scope_fixture(
        "Удали excluded action, не используй старые пробы. Perform and verify the kept action.",
    );
    let form =
        json!({"scope_reduction":{"source_request":"narrow","exclude_outcomes":["exclude"]}});
    let receipt = s
        .write(|db| skill_proposals::request(db, &project.0, &task, "coordinator", "auto", &form))
        .unwrap();
    assert_eq!(receipt["scope_reduction"], "confirmed_by_owner_steering");
    let summary = s
        .read(|db| scope_reduction::summary(db, &task))
        .unwrap()
        .unwrap();
    assert_eq!(summary["confirmed_by"], "owner_steering");
    assert!(summary["owner_text"].as_str().unwrap().contains("Удали"));
    assert_eq!(
        summary["retired_verification"],
        json!([["test", "-f", "src/excluded"]])
    );
    assert_eq!(count(&s, "OWNER_SCOPE_REDUCTION_CONFIRMED"), 1);
}

#[test]
fn scope_reduction_needs_explicit_intent_for_each_named_outcome() {
    use cortex_core::lifecycle::{scope_reduction, skill_proposals};
    for text in [
        "Please run tests/delete.sh and keep exclude",
        "remove keep and keep exclude",
        "Удали keep, не удаляй excluded action.",
        "Never delete exclude.",
        "Если надо, remove exclude.",
        "He wrote «удали excluded action».",
        "remove excluded action but keep exclude",
        "remove excluded action temporarily",
    ] {
        let (project, s, task) = owner_scope_fixture(text);
        let form =
            json!({"scope_reduction":{"source_request":"narrow","exclude_outcomes":["exclude"]}});
        let reply = s
            .write(|db| {
                skill_proposals::request(db, &project.0, &task, "coordinator", "ask", &form)
            })
            .unwrap();
        assert!(reply["question_id"].is_string(), "{text}");
        assert!(
            s.read(|db| scope_reduction::summary(db, &task))
                .unwrap()
                .is_none(),
            "{text}"
        );
        assert_eq!(count(&s, "OWNER_SCOPE_REDUCTION_CONFIRMED"), 0);
    }
}

#[test]
fn an_owner_message_without_removal_intent_still_asks_the_owner() {
    use cortex_core::lifecycle::{scope_reduction, skill_proposals};
    let (project, s, task) = owner_scope_fixture("Also check the kept action again, please.");
    let form =
        json!({"scope_reduction":{"source_request":"narrow","exclude_outcomes":["exclude"]}});
    let q = s
        .write(|db| skill_proposals::request(db, &project.0, &task, "coordinator", "ask", &form))
        .unwrap();
    assert!(q["question_id"].is_string());
    assert!(s
        .read(|db| scope_reduction::summary(db, &task))
        .unwrap()
        .is_none());
    assert_eq!(count(&s, "OWNER_SCOPE_REDUCTION_CONFIRMED"), 0);
}

#[test]
fn a_result_for_the_original_goal_cannot_close_the_task_after_steering() {
    use cortex_core::{lifecycle::reconciliation, TaskState};

    let (_project, s) = setup();
    let (task, execution) = started_with(&s, 610, "Export the summary as CSV.");
    let mut csv = node("csv", "general", &[]);
    csv["delivers"] = json!(["csv"]);
    let mut plan = json!({
        "tasks":[csv],
        "outcomes":[{"id":"csv","statement":"Export the summary as CSV."}],
        "verification":[["cargo","test"]],
    });
    begin_plan(&s, &task, &plan);
    let previous = json!({
        "text":"The CSV export is ready.",
        "outcomes":[{"id":"csv","status":"done","evidence":"CSV export report"}],
    });
    s.write(|db| {
        db.execute(
            "UPDATE runtime_nodes SET status='completed',assignment_ref='csv-assignment',result_json=?
             WHERE task_id=? AND node_id='csv'",
            (r#"{"report_ref":"csv-report"}"#, &task),
        )?;
        // Model the completed execution and verification before the final
        // result is submitted through the normal reconciliation API.
        db.execute(
            "UPDATE runtime_tasks SET state='RECONCILING' WHERE task_id=?",
            [&task],
        )?;
        assert!(reconciliation::goal_met(db, &task, &previous)?);
        assert_eq!(reconciliation::submit_synthesis_tx(db, &task, &previous)?["recorded"], true);
        Ok(())
    })
    .unwrap();

    const ADDED_OUTCOME: &str = "Also export the summary as JSON.";
    say(&s, &execution, "add-json", ADDED_OUTCOME).unwrap();
    s.write(|db| {
        assert!(steering::apply_pending_tx(db, &task)?);
        assert!(!steering::apply_pending_tx(db, &task)?);
        assert_eq!(domain::task_tx(db, &task)?, (TaskState::Planning, 1));
        let synthesis: Option<String> = db.query_row(
            "SELECT synthesis FROM runtime_tasks WHERE task_id=?",
            [&task],
            |r| r.get(0),
        )?;
        assert_eq!(synthesis, None);
        Ok(())
    })
    .unwrap();
    let mut json_export = node("json", "general", &[]);
    json_export["delivers"] = json!(["json"]);
    plan["tasks"].as_array_mut().unwrap().push(json_export);
    plan["outcomes"].as_array_mut().unwrap().push(json!({
        "id":"json","statement":ADDED_OUTCOME
    }));
    s.write(|db| plan::accept_tx(db, &task, "coordinator", "revised-plan", &plan))
        .unwrap();
    s.write(|db| {
        assert_eq!(domain::task_tx(db, &task)?, (TaskState::PlanReady, 2));
        assert!(!reconciliation::goal_met(db, &task, &previous)?);
        assert_eq!(
            reconciliation::unmet_outcomes(db, &task, &previous["outcomes"])?,
            vec![json!({"id":"json","statement":ADDED_OUTCOME})]
        );
        // Exercise the completion guard even if the old text comes back at
        // reconciliation. Its retained submission is from the prior plan.
        db.execute(
            "UPDATE runtime_tasks SET state='RECONCILING',synthesis=? WHERE task_id=?",
            (previous["text"].as_str(), &task),
        )?;
        Ok(())
    })
    .unwrap();
    assert_eq!(
        s.write(|db| reconciliation::submit_synthesis_tx(db, &task, &previous))
            .unwrap_err()
            .code(),
        "final_outcomes_required"
    );
    assert_eq!(
        s.write(|db| completion::complete_tx(db, &task, &completion::EvidenceSnapshot::default()))
            .unwrap_err()
            .code(),
        "completion_goal_not_met"
    );
    assert_eq!(one(&s, "SELECT state FROM runtime_tasks"), "RECONCILING");
    assert_eq!(count(&s, "SYNTHESIS_SUBMITTED"), 1);
    assert_eq!(count(&s, "USER_STEERING"), 1);
    assert_eq!(count(&s, "STEERING_APPLIED"), 1);
}

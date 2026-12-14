//! A read-only sprint planning task on the production SQLite writer: bound at
//! Start, plans only read-only specialists and records its plan through the runtime.
mod support;
use cortex_core::{
    lifecycle::{automatic, event_tx, plan, sprint_planning},
    workspace::{self, NativeExecutionPolicy},
    OpenMode, Store,
};
use serde_json::{json, Value};
use support::Project;

fn draft(s: &Store, p: &Project) -> Value {
    draft_with_description(s, p, "Sprint planning (read-only). Plan the sprint.")
}

fn draft_with_description(s: &Store, p: &Project, description: &str) -> Value {
    s.write(|db| {
        db.execute(
            "INSERT INTO workspace_projects VALUES ('p',?,'owner','now',1)",
            [p.0.to_str()],
        )?;
        Ok(())
    })
    .unwrap();
    let draft = workspace::create_draft(
        s,
        "p",
        "owner",
        &json!({
            "protocol":{"major":1,"minor":8},"requestId":"draft","projectId":"p","actorId":"owner",
            "operation":"tasks.create","target":"p","expectedVersion":"0","ownerEpoch":null,
            "payload":{"description":description,"checkout":{"kind":"main"}}
        }),
    )
    .unwrap()
    .receipt;
    json!({
        "protocol":{"major":1,"minor":8},"requestId":"start","projectId":"p","actorId":"owner",
        "operation":"tasks.start","target":draft["target"],"expectedVersion":draft["entityVersion"],
        "ownerEpoch":null,"payload":{}
    })
}

fn start(policy: Option<NativeExecutionPolicy>) -> (Project, Store, String, Value) {
    let p = Project::new();
    let s = p.open();
    let start = draft(&s, &p);
    let receipt =
        workspace::start_native_input_with_policy(&s, "p", "owner", &start, None, None, policy)
            .unwrap();
    (p, s, receipt["task"].as_str().unwrap().into(), start)
}

fn plan_with(role: &str) -> Value {
    json!({"tasks":[{"id":"study","role":role,"objective":"Study the project",
        "dependencies":[],"scope":["src"]}],"verification":[["cargo","test"]]})
}

#[test]
fn four_growing_sprint_parts_and_final_submission_reset_the_continuation_budget() {
    let (_p, store, task, _) = start(Some(NativeExecutionPolicy::SprintPlanning));
    let items = |part| {
        json!([{"key":format!("item-{part}"),"title":"Plan item",
        "description":"Inspect the project","dependsOn":[]}])
    };
    for part in 1..=4 {
        store
            .write(|db| {
                assert_eq!(automatic::coordinator_continuations(db, &task)?, 0);
                event_tx(db, &task, "NATIVE_COORDINATOR_CONTINUED", json!({}))?;
                let result = sprint_planning::record_part_tx(
                    db,
                    &task,
                    "coordinator",
                    &format!("part-{part}"),
                    &json!({"part":part}),
                    part,
                    &items(part),
                )?;
                assert_eq!(result["tasks"], part);
                Ok(())
            })
            .unwrap();
    }
    store
        .write(|db| {
            assert_eq!(automatic::coordinator_continuations(db, &task)?, 0);
            event_tx(db, &task, "NATIVE_COORDINATOR_CONTINUED", json!({}))?;
            let (_, assembled) = sprint_planning::draft(db, &task)?;
            let result = sprint_planning::submit_tx(
                db,
                &task,
                "coordinator",
                "final",
                &json!({"final":true}),
                &json!(assembled),
            )?;
            assert_eq!(result["review"], "scheduled");
            assert_eq!(automatic::coordinator_continuations(db, &task)?, 0);
            Ok(())
        })
        .unwrap();
}

#[test]
fn repeated_replayed_and_refused_sprint_parts_do_not_reset_the_continuation_budget() {
    let (_p, store, task, _) = start(Some(NativeExecutionPolicy::SprintPlanning));
    let items =
        json!([{"key":"study","title":"Study","description":"Inspect the project","dependsOn":[]}]);
    let args = json!({"part":1});
    store
        .write(|db| {
            sprint_planning::record_part_tx(
                db,
                &task,
                "coordinator",
                "original",
                &args,
                1,
                &items,
            )?;
            Ok(())
        })
        .unwrap();
    for request in ["original", "repeat-1", "repeat-2"] {
        store
            .write(|db| {
                event_tx(db, &task, "NATIVE_COORDINATOR_CONTINUED", json!({}))?;
                sprint_planning::record_part_tx(
                    db,
                    &task,
                    "coordinator",
                    request,
                    &args,
                    1,
                    &items,
                )?;
                Ok(())
            })
            .unwrap();
    }
    let error = store
        .write(|db| {
            sprint_planning::record_part_tx(
                db,
                &task,
                "coordinator",
                "out-of-order",
                &json!({"part":4}),
                4,
                &items,
            )
        })
        .unwrap_err();
    assert_eq!(error.code(), "sprint_plan_part_out_of_order");
    // At three continuations without progress the driver refuses a fourth.
    assert_eq!(
        store
            .read(|db| automatic::coordinator_continuations(db, &task))
            .unwrap(),
        3
    );
}

#[test]
fn planning_language_uses_owner_description_and_explicit_selection() {
    for (selection, policy, expected) in [
        (
            "the language of the description",
            Some(NativeExecutionPolicy::SprintPlanning),
            "ru",
        ),
        ("English", Some(NativeExecutionPolicy::SprintPlanning), "en"),
        ("Russian", Some(NativeExecutionPolicy::SprintPlanning), "ru"),
        ("Russian", None, "en"),
    ] {
        let p = Project::new();
        let s = p.open();
        let prompt = format!("{} {}\n- Write in {selection}.{}Проверь работу очереди.{}Owner answer: Keep the queue working.",
            sprint_planning::PROMPT_PREFIX, "Read the project. ".repeat(40),
            sprint_planning::DESCRIPTION_HEADER, sprint_planning::HISTORY_HEADER);
        let cmd = draft_with_description(&s, &p, &prompt);
        let receipt =
            workspace::start_native_input_with_policy(&s, "p", "owner", &cmd, None, None, policy)
                .unwrap();
        let task = receipt["task"].as_str().unwrap();
        assert_eq!(
            s.read(|db| cortex_core::lifecycle::domain::task_language_tx(db, task))
                .unwrap(),
            expected
        );
    }
}

#[test]
fn sprint_planning_is_bound_at_start_and_bound_to_its_replay() {
    let (p, s, task, cmd) = start(Some(NativeExecutionPolicy::SprintPlanning));
    assert!(s.read(|db| sprint_planning::enabled(db, &task)).unwrap());
    assert!(workspace::replay_native_start_with_policy(
        &s,
        "p",
        "owner",
        &cmd,
        Some(NativeExecutionPolicy::SprintPlanning)
    )
    .unwrap()
    .is_some());
    // The same Start without the policy is a different request, never a silent unbinding.
    assert_eq!(
        workspace::replay_native_start(&s, "p", "owner", &cmd)
            .unwrap_err()
            .code(),
        "payload_conflict"
    );
    drop(s);
    // The binding is an event: an immutable open reads it without any migration.
    let s = Store::open(p.key(), OpenMode::InspectImmutable).unwrap();
    assert!(s.read(|db| sprint_planning::enabled(db, &task)).unwrap());
}

#[test]
fn a_planning_task_plans_only_read_only_specialists() {
    let (_p, s, task, _) = start(Some(NativeExecutionPolicy::SprintPlanning));
    let refused = s
        .write(|db| {
            plan::accept_tx(
                db,
                &task,
                "coordinator",
                "writer",
                &support::with_goal(&plan_with("backend-dev")),
            )
        })
        .unwrap_err();
    assert_eq!(refused.code(), "read_only_task_writer_refused");
    s.write(|db| {
        plan::accept_tx(
            db,
            &task,
            "coordinator",
            "study",
            &support::with_goal(&plan_with("explorer")),
        )
    })
    .unwrap();
    // An ordinary task keeps its writing roles.
    let (_p, s, task, _) = start(None);
    assert!(!s.read(|db| sprint_planning::enabled(db, &task)).unwrap());
    s.write(|db| {
        plan::accept_tx(
            db,
            &task,
            "coordinator",
            "writer",
            &support::with_goal(&plan_with("backend-dev")),
        )
    })
    .unwrap();
}

#[test]
fn the_plan_is_recorded_only_for_a_planning_task_and_replays_exactly() {
    let tasks = json!([{"key":"t1","title":"First","description":"Do it","dependsOn":[]}]);
    let args = json!({"tasks":tasks,"request_key":"plan-1"});
    let (_p, s, task, _) = start(None);
    assert_eq!(
        s.write(|db| sprint_planning::submit_tx(db, &task, "c", "plan-1", &args, &tasks))
            .unwrap_err()
            .code(),
        "sprint_plan_not_expected"
    );
    let (_p, s, task, _) = start(Some(NativeExecutionPolicy::SprintPlanning));
    let receipt = s
        .write(|db| sprint_planning::submit_tx(db, &task, "c", "plan-1", &args, &tasks))
        .unwrap();
    assert_eq!(
        receipt,
        json!({"recorded":true,"tasks":1,"review":"scheduled"})
    );
    // An exact retry returns the same receipt and records nothing more.
    assert_eq!(
        s.write(|db| sprint_planning::submit_tx(db, &task, "c", "plan-1", &args, &tasks))
            .unwrap(),
        receipt
    );
    let other = json!({"tasks":tasks,"request_key":"plan-1","x":1});
    assert_eq!(
        s.write(|db| sprint_planning::submit_tx(db, &task, "c", "plan-1", &other, &tasks))
            .unwrap_err()
            .code(),
        "payload_conflict"
    );
    let (_, saved) = s
        .read(|db| sprint_planning::latest(db, &task))
        .unwrap()
        .unwrap();
    assert_eq!(saved, tasks);
    // While its review runs, no other plan is taken: the coordinator submits at its own turn.
    let revised = json!([{"key":"t1","title":"First","description":"Do it better","dependsOn":[]}]);
    let args = json!({"tasks":revised,"request_key":"plan-2"});
    assert_eq!(
        s.write(|db| sprint_planning::submit_tx(db, &task, "c", "plan-2", &args, &revised))
            .unwrap_err()
            .code(),
        "sprint_plan_not_expected"
    );
    // Neither while a study worker runs.
    let (_p, s, task, _) = start(Some(NativeExecutionPolicy::SprintPlanning));
    s.write(|db| {
        plan::accept_tx(
            db,
            &task,
            "coordinator",
            "study",
            &support::with_goal(&plan_with("explorer")),
        )
    })
    .unwrap();
    let args = json!({"tasks":revised,"request_key":"plan-3"});
    assert_eq!(
        s.write(|db| sprint_planning::submit_tx(db, &task, "c", "plan-3", &args, &revised))
            .unwrap_err()
            .code(),
        "sprint_plan_not_expected"
    );
}

fn state(s: &Store, task: &str) -> String {
    s.read(|db| {
        Ok(db.query_row(
            "SELECT state FROM runtime_tasks WHERE task_id=?",
            [task],
            |r| r.get(0),
        )?)
    })
    .unwrap()
}

#[test]
fn plan_review_finding_validates_the_bound_plan_key_without_a_file() {
    let (_p, s, task, _) = start(Some(NativeExecutionPolicy::SprintPlanning));
    let tasks = json!([{"key":"t3","title":"Verify","description":"Check it","dependsOn":[]}]);
    let args = json!({"tasks":tasks,"request_key":"plan"});
    s.write(|db| {
        sprint_planning::submit_tx(db, &task, "c", "plan", &args, &tasks)?;
        db.execute(
            "UPDATE runtime_nodes SET assignment_ref='review' WHERE task_id=? AND node_id='_plan_review_1'",
            [&task],
        )?;
        cortex_core::lifecycle::event_tx(
            db, &task, sprint_planning::SUBMITTED,
            json!({"tasks":[{"key":"other"}]}),
        )?;
        let empty = cortex_core::lifecycle::review::finding_scope_errors(db, &task, "review", &[], true)?;
        assert!(empty.sprint_findings_required);
        let valid = cortex_core::lifecycle::review::finding_scope_errors(
            db, &task, "review",
            &[json!({"node":"t3","files":[],"fix":"Name the acceptance criteria"})], true,
        )?;
        assert!(valid.references.is_empty() && valid.files.is_empty());
        let invalid = cortex_core::lifecycle::review::finding_scope_errors(
            db, &task, "review",
            &[json!({"node":"other","files":[],"fix":"Name the acceptance criteria"})], true,
        )?;
        assert_eq!(invalid.references.len(), 1);
        for finding in [
            json!({"node":"t3","files":["../outside"],"fix":"Name the acceptance criteria"}),
            json!({"node":"t3","files":[],"fix":"  "}),
        ] {
            let invalid = cortex_core::lifecycle::review::finding_scope_errors(
                db, &task, "review", &[finding], true,
            )?;
            assert_eq!(invalid.references.len(), 1);
            assert!(invalid.files.is_empty());
        }
        Ok(())
    }).unwrap();
}

/// A reviewer's completed result for the pending plan review, as the result path records it.
fn reviewed(s: &Store, task: &str, node: &str, result: Value) {
    s.write(|db| {
        let assignment = format!("assignment-{node}");
        db.execute(
            "UPDATE runtime_nodes SET status='completed',result_json=?,assignment_ref=? WHERE task_id=? AND node_id=?",
            (result.to_string(), &assignment, task, node),
        )?;
        cortex_core::lifecycle::event_tx(
            db,
            task,
            "WORKER_COMPLETED",
            json!({"assignment_ref":assignment,"result":result}),
        )?;
        Ok(())
    })
    .unwrap();
}

#[test]
fn a_submitted_plan_is_independently_reviewed_and_verified_by_the_runtime() {
    use cortex_core::lifecycle::review;
    let (_p, s, task, _) = start(Some(NativeExecutionPolicy::SprintPlanning));
    let first = json!([{"key":"t3","title":"First","description":"Do it","dependsOn":[]}]);
    let args = json!({"tasks":first,"request_key":"p1"});
    let receipt = s
        .write(|db| sprint_planning::submit_tx(db, &task, "c", "p1", &args, &first))
        .unwrap();
    assert_eq!(receipt["review"], "scheduled");
    assert_eq!(state(&s, &task), "REVIEWING");
    let objective: String = s
        .read(|db| Ok(db.query_row("SELECT objective FROM runtime_nodes WHERE task_id=? AND node_id='_plan_review_1' AND stage='review' AND role='worker-code-reviewer'", [&task], |r| r.get(0))?))
        .unwrap();
    assert!(
        objective.contains("Independently review the submitted sprint plan")
            && objective.contains("\"Do it\"")
    );
    // Findings return the plan to its coordinator.
    let digest = "a".repeat(64);
    reviewed(
        &s,
        &task,
        "_plan_review_1",
        json!({"verdict":"REQUEST_CHANGES","report_ref":"r_aaaaaaaaaaaa",
        "project_digest":digest,"findings":[{"node":"t3","files":[],"fix":"Name the acceptance criteria"}]}),
    );
    s.write(|db| review::advance_tx(db, &task)).unwrap();
    assert_eq!(state(&s, &task), "RECOVERING");
    let returned: i64 = s.read(|db| Ok(db.query_row("SELECT count(*) FROM runtime_events WHERE task_id=? AND type IN ('SPRINT_PLAN_CHANGES_REQUESTED','RETURNED_TO_COORDINATOR')", [&task], |r| r.get(0))?)).unwrap();
    assert_eq!(returned, 2);
    // The relaunched coordinator revises; an unchanged plan is never reviewed again.
    s.write(|db| {
        db.execute(
            "UPDATE runtime_tasks SET state='PLANNING' WHERE task_id=?",
            [&task],
        )?;
        Ok(())
    })
    .unwrap();
    let same = json!({"tasks":first,"request_key":"p2"});
    assert_eq!(
        s.write(|db| sprint_planning::submit_tx(db, &task, "c", "p2", &same, &first))
            .unwrap_err()
            .code(),
        "sprint_plan_unchanged"
    );
    let revised = json!([{"key":"t3","title":"First","description":"Do it; acceptance: it works","dependsOn":[]}]);
    let args = json!({"tasks":revised,"request_key":"p3"});
    s.write(|db| sprint_planning::submit_tx(db, &task, "c", "p3", &args, &revised))
        .unwrap();
    assert_eq!(state(&s, &task), "REVIEWING");
    let objective: String = s
        .read(|db| {
            Ok(db.query_row(
                "SELECT objective FROM runtime_nodes WHERE task_id=? AND node_id='_plan_review_2'",
                [&task],
                |r| r.get(0),
            )?)
        })
        .unwrap();
    assert!(objective.contains("\"node\":\"t3\""));
    assert!(objective.contains("Name the acceptance criteria"));
    // The same project files are expected: only the plan changed, so the round proceeds.
    reviewed(
        &s,
        &task,
        "_plan_review_2",
        json!({"verdict":"APPROVE","report_ref":"r_bbbbbbbbbbbb",
        "project_digest":digest,"findings":[]}),
    );
    s.write(|db| review::advance_tx(db, &task)).unwrap();
    assert_eq!(state(&s, &task), "VERIFYING");
    assert!(s
        .read(|db| sprint_planning::verified_latest(db, &task))
        .unwrap()
        .is_none());
    // The runtime verifies the reviewed plan itself: no model-declared command.
    assert!(s.write(|db| sprint_planning::verify_tx(db, &task)).unwrap());
    assert_eq!(state(&s, &task), "RECONCILING");
    let (kind, payload): (String, String) = s.read(|db| Ok(db.query_row("SELECT type,payload_json FROM runtime_events WHERE task_id=? AND type LIKE 'VERIFICATION_%' ORDER BY id DESC LIMIT 1", [&task], |r| Ok((r.get(0)?, r.get(1)?)))?)).unwrap();
    assert_eq!(kind, "VERIFICATION_PASSED");
    let payload: Value = serde_json::from_str(&payload).unwrap();
    assert_eq!(payload["runtime"], "sprint_plan");
    assert_eq!(payload["revision_digest"], digest.as_str());
    let (latest, _) = s
        .read(|db| sprint_planning::latest(db, &task))
        .unwrap()
        .unwrap();
    assert_eq!(payload["plan_event"], latest);
    assert_eq!(
        s.read(|db| sprint_planning::verified_latest(db, &task))
            .unwrap(),
        Some((latest, revised))
    );
    let pending =
        json!([{"key":"t1","title":"First","description":"An unreviewed revision","dependsOn":[]}]);
    let args = json!({"tasks":pending,"request_key":"pending"});
    s.write(|db| sprint_planning::submit_tx(db, &task, "c", "pending", &args, &pending))
        .unwrap();
    assert!(s
        .read(|db| sprint_planning::verified_latest(db, &task))
        .unwrap()
        .is_none());
}

#[test]
fn a_planning_study_names_no_verification_and_other_plans_still_must() {
    let study = json!({"tasks":[{"id":"study","role":"explorer","objective":"Study the project",
        "dependencies":[],"scope":["src"]}],"verification":[]});
    let (_p, s, task, _) = start(Some(NativeExecutionPolicy::SprintPlanning));
    let accepted = s
        .write(|db| {
            plan::accept_tx(
                db,
                &task,
                "coordinator",
                "study",
                &support::with_goal(&study),
            )
        })
        .unwrap();
    assert!(accepted.is_object(), "{accepted}");
    let (_p, s, task, _) = start(None);
    assert_eq!(
        s.write(|db| plan::accept_tx(
            db,
            &task,
            "coordinator",
            "study",
            &support::with_goal(&study)
        ))
        .unwrap_err()
        .code(),
        "verification_required"
    );
}

/// Production stores: the first review-cycle stop of a planning task goes to its
/// coordinator (`ASK_USER_REQUIRED` with the blocker, no blocked state), which asks
/// the owner. The owner's "continue" did not renew the budget, so every later round
/// stopped again after one review. An answer after that stop now grants a fresh
/// budget at the next submission; a resubmission with no answer does not.
#[test]
fn a_review_cycle_continuation_renews_the_plan_budget() {
    use cortex_core::lifecycle::{automatic, review};
    for resumed in [true, false] {
        let (_p, s, task, _) = start(Some(NativeExecutionPolicy::SprintPlanning));
        let first = json!([{"key":"t1","title":"First","description":"Do it","dependsOn":[]}]);
        let args = json!({"tasks":first,"request_key":"p1"});
        s.write(|db| sprint_planning::submit_tx(db, &task, "c", "p1", &args, &first))
            .unwrap();
        // The budget is used up: the third review asks for changes again.
        s.write(|db| {
            db.execute(
                "UPDATE runtime_tasks SET review_cycle=3 WHERE task_id=?",
                [&task],
            )?;
            Ok(())
        })
        .unwrap();
        reviewed(
            &s,
            &task,
            "_plan_review_1",
            json!({"verdict":"REQUEST_CHANGES","report_ref":"r_aaaaaaaaaaaa",
            "project_digest":"a".repeat(64),"findings":[{"node":"t1","files":[],"fix":"Name the acceptance criteria"}]}),
        );
        s.write(|db| review::advance_tx(db, &task)).unwrap();
        assert_eq!(state(&s, &task), "RECOVERING");
        // No-stop policy: a continuation, never a question for the owner.
        let owed = s.read(|db| automatic::owed(db, &task)).unwrap().unwrap();
        assert_eq!(owed.evidence["reason"], "review_cycle_limit");
        let asked: i64 = s
            .read(|db| {
                Ok(db.query_row(
                    "SELECT count(*) FROM runtime_events WHERE task_id=? AND type IN ('ASK_USER_REQUIRED','USER_QUESTION_REQUESTED')",
                    [&task],
                    |r| r.get(0),
                )?)
            })
            .unwrap();
        assert_eq!(asked, 0);
        s.write(|db| {
            if resumed {
                support::coordinator_selects_strategy(
                    db,
                    &task,
                    "repair",
                    "Specify measurable criteria",
                )?;
                let next = automatic::owed(db, &task)?.unwrap();
                automatic::resume_tx(db, &task, next.event)?.unwrap();
            } else {
                db.execute(
                    "UPDATE runtime_tasks SET state='PLANNING',blocker=NULL WHERE task_id=?",
                    [&task],
                )?;
            }
            Ok(())
        })
        .unwrap();
        let revised = json!([{"key":"t1","title":"First","description":"Do it; acceptance: it works","dependsOn":[]}]);
        let args = json!({"tasks":revised,"request_key":"p2"});
        let receipt = s
            .write(|db| sprint_planning::submit_tx(db, &task, "c", "p2", &args, &revised))
            .unwrap();
        assert_eq!(receipt["review"], "scheduled");
        let cycle: i64 = s
            .read(|db| {
                Ok(db.query_row(
                    "SELECT review_cycle FROM runtime_tasks WHERE task_id=?",
                    [&task],
                    |r| r.get(0),
                )?)
            })
            .unwrap();
        assert_eq!(cycle, if resumed { 1 } else { 4 }, "resumed: {resumed}");
    }
}

#[test]
fn plan_re_review_is_a_delta_and_rejecting_verdicts_at_the_limit_continue_without_approval() {
    use cortex_core::{
        lifecycle::{automatic, domain, review},
        TaskState,
    };
    for verdict in ["REQUEST_CHANGES", "BLOCK"] {
        let (_p, s, task, _) = start(Some(NativeExecutionPolicy::SprintPlanning));
        let digest = "a".repeat(64);
        for round in 1..=5 {
            let plan = json!([{"key":"t1","title":"First","description":format!("Do it v{round}"),"dependsOn":[]}]);
            let key = format!("p{round}");
            let args = json!({"tasks":plan,"request_key":key});
            s.write(|db| sprint_planning::submit_tx(db, &task, "c", &key, &args, &plan))
                .unwrap();
            let node = format!("_plan_review_{round}");
            let objective: String = s
                .read(|db| {
                    Ok(db.query_row(
                        "SELECT objective FROM runtime_nodes WHERE task_id=? AND node_id=?",
                        (&task, &node),
                        |r| r.get(0),
                    )?)
                })
                .unwrap();
            assert_eq!(
                objective.contains("DELTA re-review"),
                round > 1,
                "round {round}"
            );
            if round == 4 {
                assert!(objective.contains("New finding 3"));
            }
            let findings = if round == 5 {
                Vec::new()
            } else {
                (1..=6)
                    .map(|finding| {
                        json!({"node":"t1","files":[],
                    "fix":format!("New finding {round}.{finding}")})
                    })
                    .collect()
            };
            reviewed(
                &s,
                &task,
                &node,
                json!({"verdict":if round==5 {"APPROVE"} else {verdict},"report_ref":format!("review-{round}"),
                "project_digest":digest,"findings":findings}),
            );
            s.write(|db| review::advance_tx(db, &task)).unwrap();
            if round <= 4 {
                assert_eq!(state(&s, &task), "RECOVERING", "{verdict}, round {round}");
                let premature: bool = s.read(|db| Ok(db.query_row(
                    "SELECT EXISTS(SELECT 1 FROM runtime_events WHERE task_id=? AND
                         (type='VERIFICATION_PASSED' OR type='TASK_PROGRESS' AND json_extract(payload_json,'$.kind')='review_passed'))",
                    [&task], |r| r.get(0),
                )?)).unwrap();
                assert!(!premature);
                if round == 3 {
                    let owed = s.read(|db| automatic::owed(db, &task)).unwrap().unwrap();
                    assert_eq!(owed.evidence["reason"], "review_cycle_limit");
                    s.write(|db| {
                        support::coordinator_selects_strategy(
                            db,
                            &task,
                            "repair",
                            "Rework the acceptance criteria",
                        )?;
                        let next = automatic::owed(db, &task)?.unwrap();
                        automatic::resume_tx(db, &task, next.event)
                    })
                    .unwrap()
                    .unwrap();
                } else {
                    s.write(|db| domain::settle_recovery_tx(db, &task, TaskState::Planning))
                        .unwrap();
                }
            }
        }
        assert_eq!(state(&s, &task), "VERIFYING");
        let (rejects, approvals) = s.read(|db| {
            let rejects: i64 = db.query_row(
                "SELECT count(*) FROM runtime_events WHERE task_id=? AND type='SPRINT_PLAN_CHANGES_REQUESTED'
                  AND json_extract(payload_json,'$.verdict')=?
                  AND json_array_length(payload_json,'$.findings')=6",
                (&task, verdict), |r| r.get(0),
            )?;
            let approvals = db.prepare(
                "SELECT json_extract(payload_json,'$.node') FROM runtime_events
                 WHERE task_id=? AND type='TASK_PROGRESS' AND json_extract(payload_json,'$.kind')='review_passed'
                 ORDER BY id",
            )?.query_map([&task], |r| r.get::<_, String>(0))?.collect::<Result<Vec<_>, _>>()?;
            Ok((rejects, approvals))
        }).unwrap();
        assert_eq!(rejects, 4);
        assert_eq!(approvals, ["_plan_review_5"]);
        assert!(s.write(|db| sprint_planning::verify_tx(db, &task)).unwrap());
        assert_eq!(
            s.read(|db| sprint_planning::verified_latest(db, &task))
                .unwrap(),
            s.read(|db| sprint_planning::latest(db, &task)).unwrap(),
        );
    }
}

#[test]
fn auxiliary_command_receipts_verify_only_the_exact_approved_sprint_plan() {
    use cortex_core::{
        lifecycle::{
            completion::{self, EvidenceSnapshot},
            review,
        },
        ownership::OwnerEpoch,
        ports::CommandObservation,
    };
    for replace_submission in [false, true] {
        let (_p, s, task, _) = start(Some(NativeExecutionPolicy::SprintPlanning));
        s.write(|db| {
            plan::accept_tx(
                db,
                &task,
                "coordinator",
                "study",
                &support::with_goal(&plan_with("explorer")),
            )
        })
        .unwrap();
        s.write(|db| {
            db.execute(
                "UPDATE runtime_nodes SET status='completed' WHERE task_id=? AND stage='execution'",
                [&task],
            )?;
            db.execute(
                "UPDATE runtime_tasks SET state='RECONCILING' WHERE task_id=?",
                [&task],
            )?;
            Ok(())
        })
        .unwrap();
        let tasks = json!([{"key":"t1","title":"First","description":"Do it","dependsOn":[]}]);
        let args = json!({"tasks":tasks,"request_key":"p1"});
        s.write(|db| sprint_planning::submit_tx(db, &task, "c", "p1", &args, &tasks))
            .unwrap();
        let digest = "a".repeat(64);
        reviewed(
            &s,
            &task,
            "_plan_review_1",
            json!({
                "verdict":"APPROVE","report_ref":"review","project_digest":digest,"findings":[],
            }),
        );
        s.write(|db| {
            // A report reference alone cannot identify the approval.
            cortex_core::lifecycle::event_tx(
                db,
                &task,
                "WORKER_COMPLETED",
                json!({"assignment_ref":"other-assignment","result":{"report_ref":"review"}}),
            )?;
            review::advance_tx(db, &task)
        })
        .unwrap();
        assert_eq!(
            s.write(|db| sprint_planning::verify_tx(db, &task))
                .unwrap_err()
                .code(),
            "verification_not_expected",
        );
        let owner = OwnerEpoch {
            owner: "owner".into(),
            epoch: 1,
        };
        let evidence = EvidenceSnapshot {
            project_digest: Some(digest),
            ..Default::default()
        };
        let argv = ["cargo".into(), "test".into()];
        let check = s
            .write(|db| {
                completion::retain_check_tx(
                    db,
                    &task,
                    &owner,
                    "check",
                    &argv,
                    &CommandObservation {
                        complete: true,
                        exit_code: Some(0),
                        receipt_ref: "check".into(),
                    },
                    &evidence,
                )
            })
            .unwrap();
        assert_eq!(
            s.read(|db| {
                Ok(db.query_row(
            "SELECT json_extract(payload_json,'$.assignment_ref') FROM runtime_events WHERE id=?",
            [check["review_event"].as_i64()], |r| r.get::<_, String>(0),
        )?)
            })
            .unwrap(),
            "assignment-_plan_review_1"
        );
        if replace_submission {
            s.write(|db| {
                cortex_core::lifecycle::event_tx(
                    db,
                    &task,
                    "SPRINT_PLAN_SUBMITTED",
                    json!({"revision":1,"tasks":[{"key":"t2"}]}),
                )?;
                Ok(())
            })
            .unwrap();
        }
        let passed = s.write(|db| {
            completion::record_verification_tx(db, &task, &["check".into()], &evidence)
        });
        let verified = s
            .read(|db| sprint_planning::verified_latest(db, &task))
            .unwrap();
        if replace_submission {
            assert_eq!(passed.unwrap_err().code(), "completion_review_missing");
            assert!(verified.is_none());
        } else {
            assert!(passed.unwrap());
            assert_eq!(
                verified,
                s.read(|db| sprint_planning::latest(db, &task)).unwrap()
            );
        }
    }
}

#[test]
fn a_plan_review_never_waits_for_another_tasks_writer() {
    use cortex_core::{lifecycle::TaskMachine, scheduler::policy};
    let (_p, s, task, _) = start(Some(NativeExecutionPolicy::SprintPlanning));
    let first = json!([{"key":"t1","title":"First","description":"Do it","dependsOn":[]}]);
    let args = json!({"tasks":first,"request_key":"p1"});
    s.write(|db| sprint_planning::submit_tx(db, &task, "c", "p1", &args, &first))
        .unwrap();
    assert_eq!(state(&s, &task), "REVIEWING");
    TaskMachine::new(&s)
        .create("u", "other work", "owner")
        .unwrap();
    s.write(|db| {
        db.execute("UPDATE runtime_tasks SET state='EXECUTING',revision=1 WHERE task_id='u'", [])?;
        db.execute(
            "INSERT INTO runtime_nodes(task_id,revision,node_id,role,objective,dependencies_json,scope_json,stage,status)
             VALUES ('u',1,'w','worker-backend-dev','o','[]','[\"src/**\"]','execution','running')",
            [],
        )?;
        assert!(policy::write_conflict_tx(db, &task)?.is_none());
        let obstacles = policy::claim_obstacles_tx(db, &task, 0.0)?;
        assert_eq!(obstacles[0]["reason"], "claimable");
        Ok(())
    })
    .unwrap();
}

#[test]
fn verified_study_cannot_complete_sprint_planning_without_a_reviewed_submission() {
    use cortex_core::{
        lifecycle::{
            completion::{self, EvidenceSnapshot},
            reconciliation,
        },
        ownership::OwnerEpoch,
        ports::CommandObservation,
    };
    for unreviewed_plan in [false, true] {
        let (_p, s, task, _) = start(Some(NativeExecutionPolicy::SprintPlanning));
        let owner = OwnerEpoch {
            owner: "owner".into(),
            epoch: 1,
        };
        let digest = "a".repeat(64);
        let evidence = EvidenceSnapshot {
            project_digest: Some(digest.clone()),
            ..Default::default()
        };
        let argv = ["test".into(), "-f".into(), "README.md".into()];
        s.write(|db| {
            db.execute(
                "UPDATE runtime_tasks SET state='VERIFYING',revision=1,plan_json=? WHERE task_id=?",
                (json!({"verification":[argv]}).to_string(), &task),
            )?;
            cortex_core::lifecycle::event_tx(
                db,
                &task,
                "REVIEW_NOT_REQUIRED",
                json!({"revision":1,"revision_digest":digest}),
            )?;
            if unreviewed_plan {
                cortex_core::lifecycle::event_tx(
                    db,
                    &task,
                    "SPRINT_PLAN_SUBMITTED",
                    json!({"revision":1,"tasks":[{"key":"unreviewed"}]}),
                )?;
            }
            completion::retain_check_tx(
                db,
                &task,
                &owner,
                "study-check",
                &argv,
                &CommandObservation {
                    complete: true,
                    exit_code: Some(0),
                    receipt_ref: "study-check".into(),
                },
                &evidence,
            )?;
            assert!(completion::record_verification_tx(
                db,
                &task,
                &["study-check".into()],
                &evidence
            )?);
            assert!(reconciliation::compose_runtime_synthesis_tx(db, &task, None, None)?.is_none());
            Ok(())
        })
        .unwrap();
        assert_eq!(state(&s, &task), "RECONCILING");
        assert_eq!(
            s.write(|db| reconciliation::submit_synthesis_tx(
                db,
                &task,
                &json!({"text":"Study complete"})
            ))
            .unwrap_err()
            .code(),
            "sprint_plan_completion_required",
        );
        assert_eq!(
            s.write(|db| completion::complete_tx(db, &task, &evidence))
                .unwrap_err()
                .code(),
            "sprint_plan_completion_required",
        );
        assert!(s
            .read(|db| sprint_planning::verified_latest(db, &task))
            .unwrap()
            .is_none());
    }
}

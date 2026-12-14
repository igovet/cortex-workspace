//! A request whose deliverable is an answer is planned as an answer plan: read-only workers,
//! no review, verification or synthesis, and an open, idle end state instead of completion.
mod support;
use cortex_core::{
    lifecycle::{
        self, completion::EvidenceSnapshot, domain, plan, reconciliation, steering, TaskMachine,
    },
    scheduler::policy,
    Store, TaskState,
};
use serde_json::{json, Value};
use support::Project;

fn answer_plan() -> Value {
    json!({"deliverable":"answer","verification":[],
        "outcomes":[{"id":"reply","statement":"The owner gets the reply text"}],
        "tasks":[{"id":"look","role":"explorer","objective":"Read the stage server state over read-only commands",
            "dependencies":[],"scope":["."],"model":"auto","delivers":["reply"],
            "competencies":[],"base_sufficiency_reason":"Only reads and reports."}]})
}
fn changes_plan() -> Value {
    json!({"verification":[["cargo","test"]],
        "outcomes":[{"id":"work","statement":"The work is done"}],
        "tasks":[{"id":"edit","role":"general","objective":"Change the code","dependencies":[],
            "scope":["src"],"model":"auto","delivers":["work"],"competencies":["backend"]}]})
}
fn task() -> (Project, Store) {
    let p = Project::new();
    let s = p.open();
    TaskMachine::new(&s)
        .create("t", "Compose a reply about the stage server", "owner")
        .unwrap();
    planning(&s);
    (p, s)
}
fn planning(s: &Store) {
    s.write(|db| {
        db.execute(
            "UPDATE runtime_tasks SET state='PLANNING',blocker=NULL WHERE task_id='t'",
            [],
        )?;
        Ok(())
    })
    .unwrap();
}
fn stored_plan(db: &rusqlite::Connection) -> Value {
    let raw: String = db
        .query_row(
            "SELECT plan_json FROM runtime_tasks WHERE task_id='t'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    serde_json::from_str(&raw).unwrap()
}
fn accept(s: &Store, key: &str, plan: &Value) -> Result<Value, cortex_core::CoreError> {
    s.write(|db| plan::accept_tx(db, "t", "c", key, plan))
}
/// The plan's workers ran: a report exists for each and the runtime moves on as the driver would.
fn finish_workers(s: &Store) {
    s.write(|db| {
        let revision = domain::task_tx(db, "t")?.1;
        db.execute("UPDATE runtime_tasks SET state='EXECUTING' WHERE task_id='t'", [])?;
        db.execute(
            "INSERT OR IGNORE INTO reports VALUES (?,'t','report','r.md','now')",
            [format!("r{revision}")],
        )?;
        db.execute(
            "UPDATE runtime_nodes SET status='completed',assignment_ref='a'||revision,result_json=? WHERE task_id='t' AND revision=?",
            (
                json!({"report_ref":format!("r{revision}"),"report_digest":"f".repeat(64),"summary":"Found it","checks":[]}).to_string(),
                revision,
            ),
        )?;
        lifecycle::completion::add_review_tx(db, "t", &EvidenceSnapshot::default())?;
        Ok(())
    })
    .unwrap();
}
fn resume_planning(s: &Store) {
    s.write(|db| domain::settle_recovery_tx(db, "t", TaskState::Planning))
        .unwrap();
}
fn answer(s: &Store, key: &str, extra: Value) -> Result<Value, cortex_core::CoreError> {
    let mut args = json!({"text":"The stage server runs the expected build.","request_key":key});
    for (name, value) in extra.as_object().into_iter().flatten() {
        args[name] = value.clone();
    }
    s.write(|db| reconciliation::submit_answer_tx(db, "t", "c", key, &args, None))
}
fn state(s: &Store) -> (TaskState, Option<String>) {
    s.read(|db| {
        let blocker = db.query_row(
            "SELECT blocker FROM runtime_tasks WHERE task_id='t'",
            [],
            |r| r.get(0),
        )?;
        Ok((domain::task_tx(db, "t")?.0, blocker))
    })
    .unwrap()
}
fn events(s: &Store, kind: &str) -> i64 {
    s.read(|db| {
        Ok(db.query_row(
            "SELECT count(*) FROM runtime_events WHERE task_id='t' AND type=?",
            [kind],
            |r| r.get(0),
        )?)
    })
    .unwrap()
}

#[test]
fn an_answer_plan_needs_no_verification_and_its_workers_are_read_only() {
    let (_p, s) = task();
    accept(&s, "k1", &answer_plan()).unwrap();
    s.read(|db| {
        let stored = stored_plan(db);
        assert_eq!(stored["deliverable"], "answer");
        assert_eq!(stored["verification"], json!([]));
        assert_eq!(stored["tasks"][0]["read_only"], true);
        assert!(plan::answer_plan(db, "t")?);
        // The node is read-only for scheduling and channel authority alike, even for a
        // role that would otherwise implement.
        assert!(policy::node_read_only(
            db,
            "t",
            1,
            "look",
            "worker-explorer",
            "execution"
        )?);
        assert!(lifecycle::reconciliation::investigation_only(db, "t")?);
        Ok(())
    })
    .unwrap();

    // An implementing role named in an answer plan is made read-only by the runtime.
    let (_p, s) = task();
    let mut writer = answer_plan();
    writer["tasks"][0]["role"] = json!("general");
    writer["tasks"][0]["competencies"] = json!(["backend"]);
    writer["tasks"][0]
        .as_object_mut()
        .unwrap()
        .remove("base_sufficiency_reason");
    accept(&s, "k1", &writer).unwrap();
    s.read(|db| {
        assert!(policy::node_read_only(
            db,
            "t",
            1,
            "look",
            "worker-general",
            "execution"
        )?);
        Ok(())
    })
    .unwrap();

    // A plan for changes keeps requiring verification, and its nodes keep their access.
    let (_p, s) = task();
    let mut missing = changes_plan();
    missing["verification"] = json!([]);
    assert_eq!(
        accept(&s, "k1", &missing).unwrap_err().code(),
        "verification_required"
    );
    let mut stray = answer_plan();
    stray["verification"] = json!([["cargo", "test"]]);
    assert_eq!(
        accept(&s, "k2", &stray).unwrap_err().code(),
        "answer_plan_verification_unexpected"
    );
    let mut unknown = changes_plan();
    unknown["deliverable"] = json!("report");
    assert_eq!(
        accept(&s, "k3", &unknown).unwrap_err().code(),
        "invalid_plan_deliverable"
    );
    let mut piece = changes_plan();
    piece["missing_piece"] = json!("something");
    assert_eq!(
        accept(&s, "k4", &piece).unwrap_err().code(),
        "plan_missing_piece_unexpected"
    );
    piece["deliverable"] = json!("changes");
    assert_eq!(
        accept(&s, "k4-explicit", &piece).unwrap_err().code(),
        "plan_missing_piece_unexpected"
    );
    let mut explicit = changes_plan();
    explicit["deliverable"] = json!("changes");
    accept(&s, "k5", &explicit).unwrap();
    s.read(|db| {
        assert!(!plan::answer_plan(db, "t")?);
        assert!(!policy::node_read_only(
            db,
            "t",
            1,
            "edit",
            "worker-general",
            "execution"
        )?);
        Ok(())
    })
    .unwrap();
}

#[test]
fn finished_workers_continue_the_coordinator_without_review_or_verification() {
    let (_p, s) = task();
    accept(&s, "k1", &answer_plan()).unwrap();
    // Not yet: the worker has not finished.
    assert_eq!(
        answer(&s, "early", json!({})).unwrap_err().code(),
        "direct_answer_not_allowed"
    );
    finish_workers(&s);
    assert_eq!(state(&s).0, TaskState::Recovering);
    assert_eq!(events(&s, plan::ANSWER_PLAN_FINISHED), 1);
    assert_eq!(events(&s, "RETURNED_TO_COORDINATOR"), 1);
    assert_eq!(events(&s, "REVIEW_STARTED"), 0);
    s.read(|db| {
        let review_nodes: i64 = db.query_row(
            "SELECT count(*) FROM runtime_nodes WHERE task_id='t' AND stage!='execution'",
            [],
            |r| r.get(0),
        )?;
        assert_eq!(review_nodes, 0);
        Ok(())
    })
    .unwrap();
    resume_planning(&s);
    assert_eq!(state(&s).0, TaskState::Planning);
}

#[test]
fn an_accepted_answer_leaves_the_task_open_and_waiting_for_the_owner() {
    let (_p, s) = task();
    accept(&s, "k1", &answer_plan()).unwrap();
    finish_workers(&s);
    resume_planning(&s);
    let receipt = answer(&s, "ans", json!({})).unwrap();
    assert_eq!(receipt["state"], "WAITING_USER");
    assert_eq!(
        state(&s),
        (
            TaskState::WaitingUser,
            Some(reconciliation::ANSWERED.into())
        )
    );
    assert_eq!(events(&s, reconciliation::TASK_ANSWERED), 1);
    assert_eq!(events(&s, "ANSWER_SUBMITTED"), 1);
    // Nothing was certified or closed.
    assert_eq!(events(&s, "REVIEW_NOT_REQUIRED"), 0);
    assert_eq!(events(&s, "VERIFICATION_PASSED"), 0);
    s.read(|db| {
        assert!(reconciliation::answered(db, "t")?);
        let synthesis: String =
            db.query_row("SELECT synthesis FROM runtime_tasks WHERE task_id='t'", [], |r| r.get(0))?;
        assert!(synthesis.contains("expected build"));
        let completed: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM runtime_events WHERE task_id='t' AND type='TASK_STATE_CHANGED'
             AND json_extract(payload_json,'$.state') IN ('COMPLETED','ANSWER_READY'))",
            [],
            |r| r.get(0),
        )?;
        assert!(!completed);
        Ok(())
    })
    .unwrap();
    // An exact retry returns the same receipt and records nothing again.
    assert_eq!(answer(&s, "ans", json!({})).unwrap(), receipt);
    assert_eq!(events(&s, reconciliation::TASK_ANSWERED), 1);
}

#[test]
fn a_direct_answer_also_stays_open() {
    let (_p, s) = task();
    let refused = answer(&s, "direct", json!({})).unwrap_err();
    assert_eq!(
        refused.code(),
        "direct_answer_informational_signal_required"
    );
    let receipt = answer(
        &s,
        "direct",
        json!({"informational":true,"informational_reason":"It only asks what the build is."}),
    )
    .unwrap();
    assert_eq!(receipt["state"], "WAITING_USER");
    assert_eq!(
        state(&s),
        (
            TaskState::WaitingUser,
            Some(reconciliation::ANSWERED.into())
        )
    );
}

#[test]
fn a_second_answer_plan_needs_a_missing_piece_and_a_third_is_refused() {
    let (_p, s) = task();
    let mut premature = answer_plan();
    premature["missing_piece"] = json!("premature");
    assert_eq!(
        accept(&s, "premature", &premature).unwrap_err().code(),
        "plan_missing_piece_unexpected"
    );
    accept(&s, "k1", &answer_plan()).unwrap();
    finish_workers(&s);
    resume_planning(&s);
    assert_eq!(
        accept(&s, "k2", &answer_plan()).unwrap_err().code(),
        "answer_plan_missing_piece_required"
    );
    let mut second = answer_plan();
    for invalid in [
        json!(" \t\n"),
        json!("x".repeat(plan::MISSING_PIECE_MAX + 1)),
    ] {
        second["missing_piece"] = invalid;
        assert_eq!(
            accept(&s, "invalid-gap", &second).unwrap_err().code(),
            "invalid_plan_missing_piece"
        );
    }
    second["missing_piece"] = json!("The deployed build id on the stage server");
    accept(&s, "k3", &second).unwrap();
    finish_workers(&s);
    resume_planning(&s);
    let mut third = second.clone();
    third["missing_piece"] = json!("Another thing");
    assert_eq!(
        accept(&s, "k4", &third).unwrap_err().code(),
        "answer_plan_replan_limit"
    );
    // The coordinator can still answer from what is known.
    let receipt = answer(&s, "ans", json!({})).unwrap();
    assert_eq!(receipt["state"], "WAITING_USER");
}

#[test]
fn the_owners_next_message_continues_the_same_task_and_changes_get_a_full_plan() {
    let (_p, s) = task();
    accept(&s, "k1", &answer_plan()).unwrap();
    finish_workers(&s);
    resume_planning(&s);
    answer(&s, "ans", json!({})).unwrap();
    s.write(|db| {
        // An answered task is not a boundary: the owner's message restarts the coordinator
        // with the message, as for any task that waits for the owner.
        assert!(!steering::boundary_tx(db, "t", TaskState::WaitingUser)?);
        domain::interrupt_tx(db, "t")?;
        lifecycle::event_tx(
            db,
            "t",
            "USER_STEERING",
            json!({"text":"Is the build the one from Monday?","request":"m1","delivery":"restart"}),
        )?;
        lifecycle::event_tx(
            db,
            "t",
            "STEERING_APPLIED",
            json!({"request":"m1","state":"WAITING_USER"}),
        )?;
        Ok(())
    })
    .unwrap();
    assert_eq!(state(&s).0, TaskState::Recovering);
    resume_planning(&s);
    assert_eq!(state(&s), (TaskState::Planning, None));
    s.read(|db| {
        assert!(!reconciliation::answered(db, "t")?);
        // A follow-up question may be answered from the earlier findings, with the signal.
        assert_eq!(
            reconciliation::answer_grounds(db, "t")?,
            Some("answered_followup")
        );
        Ok(())
    })
    .unwrap();
    // A follow-up that asks for changes gets a fresh plan with every gate.
    accept(&s, "k5", &changes_plan()).unwrap();
    s.read(|db| {
        assert!(!plan::answer_plan(db, "t")?);
        assert_eq!(domain::task_tx(db, "t")?, (TaskState::PlanReady, 2));
        assert_eq!(stored_plan(db)["verification"], json!([["cargo", "test"]]));
        Ok(())
    })
    .unwrap();
}

#[test]
fn a_followup_answer_after_an_answer_needs_the_informational_signal() {
    let (_p, s) = task();
    accept(&s, "k1", &answer_plan()).unwrap();
    finish_workers(&s);
    resume_planning(&s);
    answer(&s, "ans", json!({})).unwrap();
    s.write(|db| {
        domain::interrupt_tx(db, "t")?;
        lifecycle::event_tx(
            db,
            "t",
            "USER_STEERING",
            json!({"text":"And the date?","request":"m1","delivery":"restart"}),
        )?;
        Ok(())
    })
    .unwrap();
    resume_planning(&s);
    assert_eq!(
        answer(&s, "again", json!({})).unwrap_err().code(),
        "direct_answer_informational_signal_required"
    );
    let receipt = answer(
        &s,
        "again",
        json!({"informational":true,"informational_reason":"It only asks for a date."}),
    )
    .unwrap();
    assert_eq!(receipt["state"], "WAITING_USER");
}

/// The read-only worker failed instead of finishing: the runtime hands the plan back to the
/// coordinator, who is planning again with the node failed.
fn fail_workers(s: &Store) {
    s.write(|db| {
        let revision = domain::task_tx(db, "t")?.1;
        db.execute(
            "UPDATE runtime_nodes SET status='failed',assignment_ref='a'||revision WHERE task_id='t' AND revision=?",
            [revision],
        )?;
        Ok(())
    })
    .unwrap();
    planning(s);
}

/// Dead end of the second answer plan: its read-only worker failed, a third answer plan
/// is refused and a direct answer used to be refused too. The coordinator may answer from
/// what the retained reports establish when it lists the failed part as not verified.
#[test]
fn a_failed_node_of_the_last_answer_plan_allows_an_answer_that_lists_the_failed_part() {
    let (_p, s) = task();
    accept(&s, "k1", &answer_plan()).unwrap();
    finish_workers(&s);
    resume_planning(&s);
    let mut second = answer_plan();
    second["missing_piece"] = json!("The deployed build id on the stage server");
    accept(&s, "k2", &second).unwrap();
    fail_workers(&s);
    let mut third = second.clone();
    third["missing_piece"] = json!("Another thing");
    assert_eq!(
        accept(&s, "k3", &third).unwrap_err().code(),
        "answer_plan_replan_limit"
    );
    // The failed part must be disclosed; an undisclosed one is refused with its name.
    let refused = answer(&s, "ans0", json!({})).unwrap_err();
    assert_eq!(refused.code(), "synthesis_gaps_undisclosed", "{refused:?}");
    let receipt = answer(
        &s,
        "ans",
        json!({"not_verified":[{"item":"look","blocker":"The stage server could not be reached"}]}),
    )
    .unwrap();
    assert_eq!(receipt["state"], "WAITING_USER");
    assert_eq!(
        state(&s),
        (
            TaskState::WaitingUser,
            Some(reconciliation::ANSWERED.into())
        )
    );
    s.read(|db| {
        let text: String = db.query_row(
            "SELECT synthesis FROM runtime_tasks WHERE task_id='t'",
            [],
            |r| r.get(0),
        )?;
        assert!(
            text.contains("Not verified") && text.contains("could not be reached"),
            "{text}"
        );
        Ok(())
    })
    .unwrap();
}

/// A failure in the first answer plan still has the ordinary way on (a second plan), so the
/// direct answer stays unavailable there.
#[test]
fn a_failed_node_of_the_first_answer_plan_keeps_the_direct_answer_closed() {
    let (_p, s) = task();
    accept(&s, "k1", &answer_plan()).unwrap();
    fail_workers(&s);
    let refused = answer(
        &s,
        "ans",
        json!({"not_verified":[{"item":"look","blocker":"unreachable"}]}),
    )
    .unwrap_err();
    assert_eq!(refused.code(), "direct_answer_not_allowed");
    let mut second = answer_plan();
    second["missing_piece"] = json!("The deployed build id on the stage server");
    accept(&s, "k2", &second).unwrap();
}

#[test]
fn automatic_tasks_reject_an_answer_plan_before_scheduling() {
    let (_p, s) = task();
    s.write(|db| {
        lifecycle::event_tx(
            db,
            "t",
            "AUTOMATIC_POLICY_BOUND",
            json!({"policy":lifecycle::automatic::POLICY}),
        )?;
        Ok(())
    })
    .unwrap();
    assert_eq!(
        accept(&s, "k1", &answer_plan()).unwrap_err().code(),
        "automatic_answer_plan_not_allowed"
    );
    assert_eq!(events(&s, "PLAN_ACCEPTED"), 0);
    accept(&s, "k2", &changes_plan()).unwrap();
}

fn restart_after_answer(s: &Store, text: &str) {
    s.write(|db| {
        domain::interrupt_tx(db, "t")?;
        lifecycle::event_tx(
            db,
            "t",
            "USER_STEERING",
            json!({"text":text,"request":"m1","delivery":"restart"}),
        )?;
        Ok(())
    })
    .unwrap();
    resume_planning(s);
}

#[test]
fn a_partial_answer_keeps_inherited_changes_until_the_owner_excludes_them() {
    for exclude in [false, true] {
        let (_p, s) = task();
        accept(&s, "initial", &changes_plan()).unwrap();
        fail_workers(&s);
        let mut investigation = answer_plan();
        investigation["outcomes"].as_array_mut().unwrap().push(
            json!({"id":"work","deferred":"Resume the implementation after the investigation."}),
        );
        accept(&s, "first", &investigation).unwrap();
        finish_workers(&s);
        resume_planning(&s);
        investigation["missing_piece"] = json!("The deployed build id");
        accept(&s, "second", &investigation).unwrap();
        fail_workers(&s);
        answer(
            &s,
            "ans",
            json!({"not_verified":[{"item":"look","blocker":"Unreachable"}]}),
        )
        .unwrap();
        restart_after_answer(
            &s,
            if exclude {
                "exclude-outcome: work"
            } else {
                "Resume"
            },
        );
        let mut other = changes_plan();
        other["outcomes"][0] = json!({"id":"other","statement":"The other work is done"});
        other["tasks"][0]["delivers"] = json!(["other"]);
        if exclude {
            accept(&s, "new", &other).unwrap();
        } else {
            assert_eq!(
                accept(&s, "new", &other).unwrap_err().code(),
                "plan_outcome_dropped"
            );
            accept(&s, "resume", &changes_plan()).unwrap();
        }
    }
}

fn failed_answer_with_cancelled_dependents<'a>(
    ids: impl IntoIterator<Item = &'a str>,
) -> (Project, Store) {
    let (p, s) = task();
    accept(&s, "first", &answer_plan()).unwrap();
    finish_workers(&s);
    resume_planning(&s);
    let mut second = answer_plan();
    second["missing_piece"] = json!("Compare the deployed build to the release");
    for id in ids {
        let mut dependent = second["tasks"][0].clone();
        dependent["id"] = json!(id);
        dependent["objective"] = json!(format!("Compare the build to release {id}"));
        dependent["dependencies"] = json!(["look"]);
        dependent["delivers"] = json!(["comparison"]);
        second["tasks"].as_array_mut().unwrap().push(dependent);
    }
    second["outcomes"]
        .as_array_mut()
        .unwrap()
        .push(json!({"id":"comparison","statement":"The owner gets the release comparison"}));
    accept(&s, "second", &second).unwrap();
    s.write(|db| {
        db.execute(
            "UPDATE runtime_tasks SET state='EXECUTING' WHERE task_id='t'",
            [],
        )?;
        db.execute(
            "UPDATE runtime_nodes SET status='failed',assignment_ref='a2'
             WHERE task_id='t' AND revision=2 AND node_id='look'",
            [],
        )?;
        assert!(domain::return_to_coordinator_tx(db, "t", "worker_failed")?);
        Ok(())
    })
    .unwrap();
    resume_planning(&s);
    (p, s)
}

#[test]
fn a_partial_answer_must_disclose_cancelled_dependents_as_well_as_failures() {
    let (_p, s) = failed_answer_with_cancelled_dependents(["compare"]);
    let mut gaps = json!({"not_verified":[{"item":"look","blocker":"Unreachable"}]});
    assert_eq!(
        answer(&s, "incomplete", gaps.clone()).unwrap_err().code(),
        "synthesis_gaps_undisclosed"
    );
    gaps["not_verified"]
        .as_array_mut()
        .unwrap()
        .push(json!({"item":"compare","blocker":"No deployed build id to compare"}));
    assert_eq!(answer(&s, "ans", gaps).unwrap()["state"], "WAITING_USER");
}

#[test]
fn partial_answers_and_followups_require_each_case_sensitive_node_id() {
    let (_p, s) = failed_answer_with_cancelled_dependents(["Look"]);
    for followup in [false, true] {
        let mut args = json!({"not_verified":[{"item":"look","blocker":"Unreachable"}]});
        if followup {
            restart_after_answer(&s, "What could you compare?");
            args["informational"] = json!(true);
            args["informational_reason"] = json!("A question about the earlier findings.");
        }
        let key = if followup { "again" } else { "ans" };
        let error = answer(&s, key, args.clone()).unwrap_err();
        assert_eq!(error.code(), "synthesis_gaps_undisclosed");
        let cortex_core::CoreError::SynthesisCheckNames { missing, .. } = error else {
            panic!("expected the missing node ID");
        };
        assert_eq!(missing, ["Look"]);
        args["not_verified"]
            .as_array_mut()
            .unwrap()
            .push(json!({"item":"Look","blocker":"No deployed build id to compare"}));
        assert_eq!(answer(&s, key, args).unwrap()["state"], "WAITING_USER");
    }
}

#[test]
fn partial_answer_discloses_a_full_plan_and_matching_check_names_separately() {
    let ids = (1..lifecycle::MAX_NODES)
        .map(|n| format!("compare{n}"))
        .collect::<Vec<_>>();
    let (_p, s) = failed_answer_with_cancelled_dependents(ids.iter().map(String::as_str));
    s.write(|db| {
        lifecycle::event_tx(
            db,
            "t",
            "LOOP_BROKEN",
            json!({"limits":[{"name":"LOOK","outcome":"not_run"}]}),
        )?;
        Ok(())
    })
    .unwrap();
    let mut entries = vec![json!({"item":"look","blocker":"Unreachable"})];
    entries.extend(
        ids.iter()
            .map(|id| json!({"item":id,"blocker":"Build unavailable"})),
    );
    let error = answer(&s, "ans", json!({"not_verified":entries})).unwrap_err();
    let cortex_core::CoreError::SynthesisCheckNames { missing, .. } = error else {
        panic!("expected the runtime check to remain undisclosed");
    };
    assert_eq!(missing, ["LOOK"]);
    entries.push(json!({"item":"Look","blocker":"The check needs access"}));
    let receipt = answer(&s, "ans", json!({"not_verified":entries})).unwrap();
    assert_eq!(receipt["state"], "WAITING_USER");
}

#[test]
fn a_partial_answer_followup_requires_the_signal_and_original_disclosures() {
    let (_p, s) = task();
    accept(&s, "first", &answer_plan()).unwrap();
    finish_workers(&s);
    resume_planning(&s);
    let mut second = answer_plan();
    second["missing_piece"] = json!("The deployed build id");
    accept(&s, "second", &second).unwrap();
    fail_workers(&s);
    let gaps = json!({"not_verified":[{"item":"look","blocker":"Unreachable"}]});
    answer(&s, "ans", gaps.clone()).unwrap();
    restart_after_answer(&s, "And the date?");
    assert_eq!(
        answer(&s, "again", gaps.clone()).unwrap_err().code(),
        "direct_answer_informational_signal_required"
    );
    let mut followup = json!({"informational":true,"informational_reason":"The date only."});
    assert_eq!(
        answer(&s, "again", followup.clone()).unwrap_err().code(),
        "synthesis_gaps_undisclosed"
    );
    followup["not_verified"] = gaps["not_verified"].clone();
    assert_eq!(
        answer(&s, "again", followup).unwrap()["state"],
        "WAITING_USER"
    );
}

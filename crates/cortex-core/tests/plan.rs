mod support;
use cortex_core::lifecycle::{plan, TaskMachine};
use serde_json::{json, Value};
use sha2::Digest;
use support::Project;
fn proposal() -> Value {
    json!({"tasks":[{"id":"n","role":"backend-dev","objective":"Work","dependencies":[],"scope":["./src//","src"],"model":"auto","delivers":["work"],"competencies":["backend"]}],
        "verification":[["cargo","test"]],"outcomes":[{"id":"work","statement":"The work is done"}]})
}

#[test]
fn required_report_refuses_an_indirect_dependency_at_its_index() {
    let mut plan = proposal();
    let mut source = plan["tasks"][0].clone();
    source["id"] = json!("source");
    let mut middle = source.clone();
    middle["id"] = json!("middle");
    middle["dependencies"] = json!(["source"]);
    let mut consumer = source.clone();
    consumer["id"] = json!("consumer");
    consumer["dependencies"] = json!(["middle"]);
    consumer["required_reports"] = json!([{"from_node":"middle"}, {"from_node":"source"}]);
    plan["tasks"] = json!([source, middle, consumer]);
    assert!(matches!(
        plan::validate(&plan),
        Err(cortex_core::CoreError::IndirectRequiredReport { node: 2, entry: 1 })
    ));
    plan["tasks"][2]["dependencies"] = json!(["middle", "source"]);
    assert!(plan::validate(&plan).is_ok());
}

#[test]
fn sixty_four_external_steps_are_admitted_but_sixty_five_are_refused() {
    let mut plan = proposal();
    let tasks = (0..64)
        .map(|i| {
            json!({
                "id": format!("step{i}"),
                "role": "backend-dev",
                "objective": "Work",
                "dependencies": [],
                "scope": ["src"],
                "model": "auto",
                "delivers": ["work"],
                "competencies": ["backend"]
            })
        })
        .collect::<Vec<_>>();
    plan["tasks"] = json!(tasks);
    assert!(plan::validate(&plan).is_ok());
    plan["tasks"].as_array_mut().unwrap().push(json!({
        "id": "step64",
        "role": "backend-dev",
        "objective": "Work",
        "dependencies": [],
        "scope": ["src"],
        "model": "auto",
        "delivers": ["work"],
        "competencies": ["backend"]
    }));
    assert_eq!(
        plan::validate(&plan).unwrap_err().code(),
        "invalid_plan_size"
    );
}
fn planning(s: &cortex_core::Store) {
    s.write(|db| {
        db.execute(
            "UPDATE runtime_tasks SET state='PLANNING' WHERE task_id='t'",
            [],
        )?;
        Ok(())
    })
    .unwrap();
}

fn expanded_plan(statement: &str) -> Value {
    let mut next = proposal();
    next["outcomes"] = json!([{"id":"work"},{"id":"extra","statement":statement}]);
    next["tasks"][0]["delivers"] = json!(["work", "extra"]);
    next
}

#[test]
fn replan_scope_rejects_repair_growth_and_accepts_the_same_work_under_the_existing_goal() {
    let p = Project::new();
    let s = p.open();
    TaskMachine::new(&s)
        .create("t", "Finish the work and publish the guide.", "owner")
        .unwrap();
    planning(&s);
    s.write(|db| plan::accept_tx(db, "t", "c", "initial", &proposal()))
        .unwrap();
    planning(&s);
    let mut repair = expanded_plan("Repair the UI timeout and collect memory pressure evidence.");
    repair["tasks"][0]["objective"] = repair["outcomes"][1]["statement"].clone();
    for candidate in [&repair, &expanded_plan("The work is done")] {
        assert_eq!(
            s.write(|db| plan::accept_tx(db, "t", "c", "repair", candidate))
                .unwrap_err()
                .code(),
            "plan_outcome_owner_source_required"
        );
    }
    assert_eq!(
        s.read(|db| plan::task_outcomes(db, "t"))
            .unwrap()
            .unwrap()
            .len(),
        1
    );
    repair["outcomes"] = json!([{"id":"work"}]);
    repair["tasks"][0]["delivers"] = json!(["work"]);
    s.write(|db| plan::accept_tx(db, "t", "c", "repair", &repair))
        .unwrap();
    planning(&s);
    s.write(|db| {
        plan::accept_tx(
            db,
            "t",
            "c",
            "omission",
            &expanded_plan("publish the guide"),
        )
    })
    .unwrap();
}

#[test]
fn replan_scope_keeps_new_owner_input_and_prior_messages_available() {
    for event in [
        "USER_STEERING",
        "USER_ANSWER_RECEIVED",
        "WORKER_USER_ANSWER_RECEIVED",
    ] {
        let p = Project::new();
        let s = p.open();
        TaskMachine::new(&s)
            .create("t", "Do the work", "owner")
            .unwrap();
        planning(&s);
        s.write(|db| plan::accept_tx(db, "t", "c", "initial", &proposal()))
            .unwrap();
        planning(&s);
        s.write(|db| {
            let payload = if event == "USER_STEERING" {
                json!({"text":"Добавь пример и переведи справку"})
            } else {
                db.execute("INSERT INTO pending_questions(id,task_id,dedup_key,text,status,answer_text,answer_source,created_at)
                    VALUES ('q','t','q','What else?','answered','Добавь пример и переведи справку','text','now')", [])?;
                json!({"question_id":"q","answer_source":"text"})
            };
            cortex_core::lifecycle::event_tx(db, "t", event, payload)?;
            plan::accept_tx(db, "t", "c", "new", &expanded_plan("Add an example"))
        }).unwrap();
        planning(&s);
        let mut next = expanded_plan("Add an example");
        next["outcomes"]
            .as_array_mut()
            .unwrap()
            .push(json!({"id":"guide","statement":"Repair the test","deferred":"Later"}));
        assert_eq!(
            s.write(|db| plan::accept_tx(db, "t", "c", "later", &next))
                .unwrap_err()
                .code(),
            "plan_outcome_owner_source_required"
        );
        next["outcomes"][2]["statement"] = json!("переведи справку");
        s.write(|db| plan::accept_tx(db, "t", "c", "later", &next))
            .unwrap();
    }
}

#[test]
fn replan_scope_checks_whole_verified_owner_text_attachment_only() {
    use cortex_core::input::{retain_for_answer, Block, Capture};
    let p = Project::new();
    let s = p.open();
    let placeholder = "See the attached file pasted-text-1.txt.";
    TaskMachine::new(&s)
        .create("t", placeholder, "owner")
        .unwrap();
    let text = format!("{} 日本語の説明を追加し、実例を含める。", "x".repeat(65534));
    let capture = Capture {
        blocks: vec![Block {
            index: 0,
            kind: "resource".into(),
            mime: Some("text/plain".into()),
            name: Some("pasted-text-1.txt".into()),
            uri: None,
            availability: "stored".into(),
            reason: None,
            body: Some(text.into_bytes()),
        }],
    };
    let source = retain_for_answer(&s, "t", "session", placeholder, &capture).unwrap();
    planning(&s);
    s.write(|db| plan::accept_tx(db, "t", "c", "initial", &proposal()))
        .unwrap();
    planning(&s);
    for invalid in [
        placeholder,
        "pasted-text-1.txt",
        source[0]["source_ref"].as_str().unwrap(),
    ] {
        assert_eq!(
            s.write(|db| plan::accept_tx(db, "t", "c", "new", &expanded_plan(invalid)))
                .unwrap_err()
                .code(),
            "plan_outcome_owner_source_required"
        );
    }
    let next = expanded_plan("日本語の説明を追加し、実例を含める");
    assert_eq!(
        s.write(|db| {
            db.execute(
                "UPDATE source_blocks SET sha256='wrong' WHERE task_id='t'",
                [],
            )?;
            plan::accept_tx(db, "t", "c", "new", &next)
        })
        .unwrap_err()
        .code(),
        "plan_outcome_owner_source_required"
    );
    s.write(|db| plan::accept_tx(db, "t", "c", "new", &next))
        .unwrap();
}

#[test]
fn new_and_replanned_nodes_keep_explicit_choices_visible_to_review() {
    let p = Project::new();
    let s = p.open();
    TaskMachine::new(&s)
        .create("t", "Check the manifest", "owner")
        .unwrap();
    planning(&s);
    let reason = "Compare the two checked-in fields to the fixed manifest using project reads.";
    let mut proposed = proposal();
    proposed["tasks"][0]["role"] = json!("explorer");
    proposed["tasks"][0]
        .as_object_mut()
        .unwrap()
        .remove("competencies");
    let err = |plan: &Value| {
        s.write(|db| plan::accept_tx(db, "t", "c", "attempt", plan))
            .unwrap_err()
            .code()
    };
    assert_eq!(err(&proposed), "plan_competencies_required");
    proposed["tasks"][0]["competencies"] = json!([]);
    assert_eq!(err(&proposed), "plan_base_sufficiency_reason_required");
    proposed["tasks"][0]["base_sufficiency_reason"] = json!("  ");
    assert_eq!(err(&proposed), "invalid_plan_base_sufficiency_reason");
    proposed["tasks"][0]["base_sufficiency_reason"] = json!(reason);
    s.write(|db| plan::accept_tx(db, "t", "c", "base", &proposed))
        .unwrap();
    s.read(|db| {
        let brief =
            cortex_core::assignment_brief::extras(db, "t", "n", "worker-explorer", "execution")?;
        assert_eq!(
            brief["competency_decision"],
            json!({"competencies":[],"base_sufficiency_reason":reason})
        );
        let packet = cortex_core::lifecycle::reconciliation::review_packet_tx(
            db,
            "t",
            "_review_1",
            None,
            None,
            &Default::default(),
        )?;
        assert_eq!(
            packet["competency_decisions"],
            json!([{"node":"n","role":"worker-explorer",
            "competencies":[],"base_sufficiency_reason":reason,"objective_excerpt":"Work"}])
        );
        Ok(())
    })
    .unwrap();
    planning(&s);
    let stored_legacy = proposal();
    s.write(|db| {
        let mut legacy = stored_legacy.clone();
        legacy["tasks"][0].as_object_mut().unwrap().remove("competencies");
        db.execute("UPDATE runtime_tasks SET plan_json=? WHERE task_id='t'", [legacy.to_string()])?;
        db.execute("UPDATE runtime_nodes SET role='worker-backend-dev',assignment_ref='retained' WHERE task_id='t' AND node_id='n'", [])?;
        assert_eq!(plan::assignment_competencies(db, "t", "retained")?, ["backend"]);
        Ok(())
    }).unwrap();
    proposed["tasks"][0]
        .as_object_mut()
        .unwrap()
        .remove("base_sufficiency_reason");
    proposed["tasks"][0]["competencies"] = json!(["database"]);
    s.write(|db| plan::accept_tx(db, "t", "c", "replan", &proposed))
        .unwrap();
    s.read(|db| {
        let brief =
            cortex_core::assignment_brief::extras(db, "t", "n", "worker-explorer", "execution")?;
        assert_eq!(
            brief["competency_decision"],
            json!({"competencies":["database"]})
        );
        Ok(())
    })
    .unwrap();
}
#[test]
fn competencies_are_bounded_and_bound_to_the_exact_execution_assignment() {
    let mut plan = proposal();
    for invalid in [
        json!(null),
        json!(["unknown"]),
        json!(["backend", "backend"]),
        json!([
            "accessibility",
            "database",
            "debugging",
            "frontend",
            "performance"
        ]),
    ] {
        plan["tasks"][0]["competencies"] = invalid;
        assert_eq!(
            plan::validate(&plan).unwrap_err().code(),
            "invalid_plan_competencies"
        );
    }
    plan["tasks"][0]["competencies"] = json!([]);
    assert_eq!(
        plan::validate(&plan).unwrap()["tasks"][0]["competencies"],
        json!([])
    );
    plan["tasks"][0]["role"] = json!("explorer");
    plan["tasks"][0]["competencies"] = json!(["security", "backend"]);
    let normalized = plan::validate(&plan).unwrap();
    assert_eq!(
        normalized["tasks"][0]["competencies"],
        json!(["backend", "security"])
    );
    assert_eq!(normalized["tasks"][0]["role"], "worker-explorer");

    let project = Project::new();
    let store = project.open();
    TaskMachine::new(&store)
        .create("t", "goal", "owner")
        .unwrap();
    planning(&store);
    store
        .write(|db| {
            plan::accept_tx(db, "t", "c", "k", &plan)?;
            db.execute(
                "UPDATE runtime_nodes SET assignment_ref='exact' WHERE task_id='t' AND node_id='n'",
                [],
            )?;
            assert_eq!(
                plan::assignment_competencies(db, "t", "exact")?,
                ["backend", "security"]
            );
            assert!(plan::assignment_competencies(db, "t", "other")?.is_empty());
            assert!(plan::assignment_competencies(db, "other", "exact")?.is_empty());
            Ok(())
        })
        .unwrap();
}
#[test]
fn plan_retains_long_descriptions_and_reasons() {
    let mut submitted = proposal();
    submitted["tasks"][0]["model"] = json!("owner-selected");
    submitted["tasks"][0]["model_reason"] = json!("я".repeat(301));
    submitted["tasks"][0]["objective"] = json!("文".repeat(8001));
    submitted["tasks"][0]["competencies"] = json!([]);
    submitted["tasks"][0]["base_sufficiency_reason"] = json!("я".repeat(601));
    submitted["outcomes"][0]["statement"] = json!("文".repeat(1001));
    submitted["outcomes"].as_array_mut().unwrap().push(json!({
        "id": "push",
        "statement": "Publish the changes.",
        "deferred": "я".repeat(1001)
    }));

    let validated = plan::validate(&submitted).unwrap();
    for field in ["model_reason", "objective", "base_sufficiency_reason"] {
        assert_eq!(validated["tasks"][0][field], submitted["tasks"][0][field]);
    }
    assert_eq!(validated["outcomes"], submitted["outcomes"]);
    assert_eq!(
        plan::outcome_diagnosis(&validated)["deferral_reason_missing"],
        json!([])
    );

    for (field, code) in [
        ("model_reason", "model_reason_required"),
        ("objective", "invalid_node_objective"),
    ] {
        let mut invalid = submitted.clone();
        invalid["tasks"][0][field] = json!(" \t\n");
        assert_eq!(plan::validate(&invalid).unwrap_err().code(), code);
    }
}

#[test]
fn every_goal_outcome_is_delivered_or_deferred_with_a_reason() {
    let base = proposal();
    let refused = |p: &Value| plan::validate(p).unwrap_err().code();
    let mut p = base.clone();
    p.as_object_mut().unwrap().remove("outcomes");
    assert_eq!(refused(&p), "plan_outcomes_required");
    p["outcomes"] = json!([]);
    assert_eq!(refused(&p), "plan_outcomes_required");
    // An outcome no task delivers and nobody deferred.
    let mut p = base.clone();
    p["outcomes"] = json!([{"id":"work","statement":"The work is done"},{"id":"push","statement":"The changes are pushed"}]);
    assert_eq!(refused(&p), "plan_outcome_uncovered");
    // Deferred without a reason, then with one.
    p["outcomes"][1]["deferred"] = json!("  ");
    assert_eq!(refused(&p), "plan_outcome_deferral_reason_required");
    p["outcomes"][1]["deferred"] = json!("Needs the prepared branch first");
    assert!(plan::validate(&p).is_ok());
    // Delivered and deferred at once, an unknown id, a duplicate outcome.
    p["tasks"][0]["delivers"] = json!(["work", "push"]);
    assert_eq!(refused(&p), "plan_outcome_deferral_conflict");
    p["tasks"][0]["delivers"] = json!(["work", "other"]);
    assert_eq!(refused(&p), "plan_outcome_unknown");
    let mut p = base.clone();
    p["outcomes"] = json!([{"id":"work","statement":"a"},{"id":"work","statement":"b"}]);
    assert_eq!(refused(&p), "invalid_plan_outcome");
}
#[test]
fn outcomes_survive_replans_and_steering_and_may_grow() {
    let p = Project::new();
    let s = p.open();
    TaskMachine::new(&s).create("t", "goal", "owner").unwrap();
    planning(&s);
    let mut first = proposal();
    first["outcomes"] = json!([{"id":"work","statement":"The work is done"},{"id":"push","statement":"The changes are pushed to GitHub","deferred":"After the work"}]);
    s.write(|db| plan::accept_tx(db, "t", "c", "k1", &first))
        .unwrap();
    // Steering keeps the outcomes: the editable plan carries them and an amendment
    // that drops one is refused.
    s.write(|db| {
        db.execute(
            "UPDATE runtime_tasks SET state='EXECUTING' WHERE task_id='t'",
            [],
        )?;
        Ok(())
    })
    .unwrap();
    let (raw, stored): (String, Value) = s
        .read(|db| {
            let raw: String = db.query_row(
                "SELECT plan_json FROM runtime_tasks WHERE task_id='t'",
                [],
                |r| r.get(0),
            )?;
            Ok((raw.clone(), serde_json::from_str(&raw)?))
        })
        .unwrap();
    let mut editable = plan::steerable_plan(&stored).unwrap();
    assert_eq!(editable["outcomes"], first["outcomes"]);
    editable["outcomes"] = json!([{"id":"work","statement":"The work is done"}]);
    let amend = json!({"expected_plan":format!("{:x}", sha2::Sha256::digest(raw.as_bytes())),"plan":editable});
    assert_eq!(
        s.write(|db| plan::amend_active_tx(db, "t", &amend))
            .unwrap_err()
            .code(),
        "plan_outcome_dropped"
    );
    // A replan that drops or rewords an outcome is refused; one that keeps both
    // and adds an owner's new outcome is accepted.
    planning(&s);
    let mut narrowed = proposal();
    narrowed["tasks"][0]["id"] = json!("prep");
    assert_eq!(
        s.write(|db| plan::accept_tx(db, "t", "c", "k2", &narrowed))
            .unwrap_err()
            .code(),
        "plan_outcome_dropped"
    );
    let mut reworded = first.clone();
    reworded["outcomes"][1] =
        json!({"id":"push","statement":"The push is prepared","deferred":"Later"});
    assert_eq!(
        s.write(|db| plan::accept_tx(db, "t", "c", "k3", &reworded))
            .unwrap_err()
            .code(),
        "plan_outcome_dropped"
    );
    let mut next = first.clone();
    next["outcomes"][1] = json!({"id":"push","statement":"The changes are pushed to  GitHub"});
    next["outcomes"]
        .as_array_mut()
        .unwrap()
        .push(json!({"id":"notes","statement":"Release notes are written"}));
    next["tasks"][0]["delivers"] = json!(["work", "push", "notes"]);
    assert_eq!(
        s.write(|db| plan::accept_tx(db, "t", "c", "k4", &next))
            .unwrap_err()
            .code(),
        "plan_outcome_owner_source_required"
    );
    s.write(|db| {
        cortex_core::lifecycle::event_tx(
            db,
            "t",
            "USER_STEERING",
            json!({"request":"notes","text":"Also write release notes."}),
        )
    })
    .unwrap();
    s.write(|db| plan::accept_tx(db, "t", "c", "k4", &next))
        .unwrap();
    let kept = s.read(|db| plan::task_outcomes(db, "t")).unwrap().unwrap();
    assert_eq!(kept.len(), 3);
}
#[test]
fn plan_receipt_nodes_events_and_state_are_atomic() {
    let p = Project::new();
    let s = p.open();
    TaskMachine::new(&s).create("t", "goal", "owner").unwrap();
    s.write(|db| {
        db.execute(
            "UPDATE runtime_tasks SET state='PLANNING' WHERE task_id='t'",
            [],
        )?;
        Ok(())
    })
    .unwrap();
    let plan = proposal();
    s.write(|db|{db.execute_batch("CREATE TRIGGER fail_plan BEFORE INSERT ON runtime_requests WHEN NEW.operation='plan_submit' BEGIN SELECT RAISE(ABORT,'fixture'); END")?;Ok(())}).unwrap();
    assert!(s
        .write(|db| plan::accept_tx(db, "t", "channel", "key", &plan))
        .is_err());
    s.read(|db| {
        assert_eq!(
            db.query_row(
                "SELECT revision FROM runtime_tasks WHERE task_id='t'",
                [],
                |r| r.get::<_, i64>(0)
            )?,
            0
        );
        assert_eq!(
            db.query_row("SELECT count(*) FROM runtime_nodes", [], |r| r
                .get::<_, i64>(0))?,
            0
        );
        Ok(())
    })
    .unwrap();
    s.write(|db| {
        db.execute_batch("DROP TRIGGER fail_plan")?;
        Ok(())
    })
    .unwrap();
    let first = s
        .write(|db| plan::accept_tx(db, "t", "channel", "key", &plan))
        .unwrap();
    assert_eq!(
        first,
        s.write(|db| plan::accept_tx(db, "t", "channel", "key", &plan))
            .unwrap()
    );
    let mut conflict = plan.clone();
    conflict["verification"] = json!([["false"]]);
    assert!(s
        .write(|db| plan::accept_tx(db, "t", "channel", "key", &conflict))
        .is_err());
    s.read(|db| {
        let (role, scope): (String, String) =
            db.query_row("SELECT role,scope_json FROM runtime_nodes", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })?;
        assert_eq!(role, "worker-backend-dev");
        assert_eq!(scope, "[\"src\"]");
        Ok(())
    })
    .unwrap();
}
#[test]
fn routing_previews_are_retained_not_recomputed_on_exact_replay() {
    let p = Project::new();
    let s = p.open();
    TaskMachine::new(&s).create("t", "goal", "owner").unwrap();
    s.write(|db| {
        db.execute("UPDATE runtime_tasks SET state='PLANNING'", [])?;
        Ok(())
    })
    .unwrap();
    let plan = proposal();
    let hints = json!([{"node":"n","model":"auto","tier_now":"standard","work_kind":"implementation_backend","preview_status":"auto"}]);
    let first = s
        .write(|db| plan::accept_routed_tx(db, "t", "channel", "key", &plan, &hints))
        .unwrap();
    assert_eq!(first["model_hints"], hints);
    let replay = s
        .write(|db| plan::accept_routed_tx(db, "t", "channel", "key", &plan, &json!([])))
        .unwrap();
    assert_eq!(first, replay);
    let mut conflict = plan.clone();
    conflict["tasks"][0]["objective"] = json!("Other work");
    assert!(s
        .write(|db| plan::accept_routed_tx(db, "t", "channel", "key", &conflict, &hints))
        .is_err());
}
#[test]
fn graph_scope_roles_and_argv_reject_unsafe_or_incomplete_plans() {
    let base = proposal();
    for field in ["id", "role", "objective", "scope", "dependencies"] {
        let mut p = base.clone();
        p["tasks"][0].as_object_mut().unwrap().remove(field);
        assert!(plan::validate(&p).is_err(), "{field}");
    }
    for scope in ["/tmp", "../x", "x/../y", "x\\y"] {
        let mut p = base.clone();
        p["tasks"][0]["scope"] = json!([scope]);
        assert!(plan::validate(&p).is_err(), "{scope}");
    }
    // Cortex private state, Git control files and credential files may be named
    // (owner decision 2026-11-25): a scope grants no write there; each write is
    // decided by the runtime.
    for scope in [
        ".cortex/x",
        ".cortex-dev/x",
        ".git/qa-note",
        ".cortex-dev-owner.json",
        ".env",
    ] {
        let mut p = base.clone();
        p["tasks"][0]["scope"] = json!([scope]);
        assert!(plan::validate(&p).is_ok(), "{scope}");
    }
    for role in [
        "code-reviewer",
        "build-verification",
        "senior-consultant",
        "not-a-role",
    ] {
        let mut p = base.clone();
        p["tasks"][0]["role"] = json!(role);
        assert!(plan::validate(&p).is_err(), "{role}");
    }
    let mut model = base.clone();
    model["tasks"][0]["model"] = json!("codex-acp/example");
    assert!(plan::validate(&model).is_err());
    model["tasks"][0]["model_reason"] = json!("Advisory recommendation only.");
    assert!(plan::validate(&model).is_ok());
    let mut p = base.clone();
    p["tasks"][0]["dependencies"] = json!(["missing"]);
    assert!(plan::validate(&p).is_err());
    p["tasks"][0]["dependencies"] = json!(["n"]);
    assert!(plan::validate(&p).is_err());
    p = base.clone();
    let duplicate = p["tasks"][0].clone();
    p["tasks"].as_array_mut().unwrap().push(duplicate);
    assert!(plan::validate(&p).is_err());
    for argv in [
        json!([]),
        json!(["true", "&&", "false"]),
        json!(["echo", "$(x)"]),
        json!(["echo", "x\0y"]),
        json!("true"),
        json!([1]),
    ] {
        assert!(plan::verification(&json!([argv])).is_err());
    }
    assert!(plan::verification(&json!([])).is_err());
    assert!(plan::verification(&json!([["env", "A=value", "true"]])).is_ok());
}

#[test]
fn plan_admission_checks_structure_without_judging_relevance_to_the_goal() {
    let project = Project::new();
    let store = project.open();
    TaskMachine::new(&store)
        .create("t", "Implement stable sorting for the API results", "owner")
        .unwrap();
    planning(&store);
    let mut submitted = proposal();
    let objective = "Rewrite the example greeting in the project notes";
    submitted["tasks"][0]["objective"] = json!(objective);
    submitted["tasks"][0]["scope"] = json!(["notes/greeting.md"]);
    submitted["verification"] = json!([["test", "-f", "notes/greeting.md"]]);

    let mut missing_dependency = submitted.clone();
    missing_dependency["tasks"][0]["dependencies"] = json!(["missing"]);
    assert!(store
        .write(|db| plan::accept_tx(db, "t", "c", "missing", &missing_dependency))
        .is_err());
    let mut invalid_tools = submitted.clone();
    invalid_tools["tasks"][0]["required_tools"] = json!(["project_read", "project_read"]);
    assert_eq!(
        store
            .write(|db| plan::accept_tx(db, "t", "c", "invalid-tools", &invalid_tools))
            .unwrap_err()
            .code(),
        "invalid_required_tools"
    );
    assert_eq!(node_count(&store), 0);
    assert_eq!(event_count(&store, "PLAN_ACCEPTED"), 0);
    let reply = store
        .write(|db| plan::accept_tx(db, "t", "c", "accepted", &submitted))
        .unwrap();
    assert_eq!(reply["state"], "PLAN_READY");
    let recorded: String = store
        .read(|db| {
            Ok(db.query_row(
                "SELECT objective FROM runtime_nodes WHERE task_id='t' AND node_id='n'",
                [],
                |row| row.get(0),
            )?)
        })
        .unwrap();
    assert_eq!(recorded, objective);
}

#[test]
fn verification_refusal_names_all_independent_entries_without_arguments() {
    let mut p = proposal();
    p["verification"] = json!([
        ["test", "-f", "private-path"],
        ["grep", "-q", "private-pattern", "private-path"],
        ["sh", "-c", "cargo test && cargo check"],
        ["echo", "private-value"],
        ["echo", "$(private-command)"]
    ]);
    let error = plan::validate(&p).unwrap_err();
    assert_eq!(error.code(), "verification_shell_syntax");
    match error {
        cortex_core::CoreError::VerificationEntries { entries, .. } => assert_eq!(
            entries,
            vec![
                (2, "verification_compound_command"),
                (3, "verification_trivial_command"),
                (4, "verification_shell_syntax")
            ]
        ),
        other => panic!("missing indexed detail: {other:?}"),
    }
    p["verification"] = json!([["test", "-f", "x"], ["grep", "-q", "x", "y"]]);
    assert!(plan::validate(&p).is_ok());
    let error = plan::verification(&json!([
        ["test", "-f", "x"],
        ["echo", "$(secret)"],
        ["x", "|", "y"]
    ]))
    .unwrap_err();
    assert!(
        matches!(error, cortex_core::CoreError::VerificationEntries { entries, .. } if entries == vec![(1, "verification_shell_syntax"), (2, "verification_shell_syntax")])
    );
}

#[test]
fn a_plan_whose_verification_checks_nothing_is_refused() {
    let base = proposal();
    assert!(plan::validate(&base).is_ok());
    for argv in [
        json!(["true"]),
        json!([":"]),
        json!(["echo", "ok"]),
        json!(["sh", "-c", "exit 0"]),
        json!(["env", "A=1", "true"]),
    ] {
        let mut p = base.clone();
        p["verification"] = json!([argv]);
        assert_eq!(
            plan::validate(&p).unwrap_err().code(),
            "verification_trivial_command",
            "{argv}"
        );
        // One real command does not excuse another that checks nothing.
        p["verification"] = json!([["cargo", "test"], argv]);
        assert_eq!(
            plan::validate(&p).unwrap_err().code(),
            "verification_trivial_command",
            "{argv}"
        );
    }
}
/// Several checks chained in one inline shell script cannot be one verification
/// command (one receipt verifies one check): the plan is refused with its own code
/// naming the split, and one check behind setup commands is still accepted.
#[test]
fn a_plan_verification_that_chains_several_checks_is_refused_as_compound() {
    let base = proposal();
    for argv in [
        json!(["sh", "-c", "npx tsc --noEmit && npx vitest run"]),
        json!(["bash", "-c", "umask 022; cargo check; cargo test"]),
        json!(["bash", "-c", "cargo test | tee out.log"]),
        json!(["bash", "-c", "cargo fmt --check || cargo test"]),
    ] {
        let mut p = base.clone();
        p["verification"] = json!([argv]);
        assert_eq!(
            plan::validate(&p).unwrap_err().code(),
            "verification_compound_command",
            "{argv}"
        );
    }
    let mut p = base.clone();
    p["verification"] = json!([["bash", "-c", "umask 022 && cargo test"]]);
    assert!(plan::validate(&p).is_ok());
    // A single trivial command keeps the generic refusal.
    p["verification"] = json!([["sh", "-c", "echo ok"]]);
    assert_eq!(
        plan::validate(&p).unwrap_err().code(),
        "verification_trivial_command"
    );
}
/// A read-only assertion is a real check for a plan that creates files: a file
/// test or a quiet search exits nonzero when the result is wrong.
#[test]
fn a_plan_may_verify_with_file_tests_and_quiet_searches() {
    let mut p = proposal();
    p["verification"] = json!([
        ["test", "-f", "notes/a.txt"],
        ["grep", "-qx", "alpha", "notes/a.txt"]
    ]);
    assert!(plan::validate(&p).is_ok());
    p["verification"] = json!([["grep", "alpha", "notes/a.txt"]]);
    assert_eq!(
        plan::validate(&p).unwrap_err().code(),
        "verification_trivial_command"
    );
}
#[test]
fn a_replan_keeps_outcomes_by_id_and_sees_them_verbatim() {
    let p = Project::new();
    let s = p.open();
    TaskMachine::new(&s).create("t", "goal", "owner").unwrap();
    planning(&s);
    let mut first = proposal();
    first["outcomes"] = json!([{"id":"work","statement":"The work is done"},
        {"id":"push","statement":"The changes are pushed to GitHub","deferred":"After the work"}]);
    s.write(|db| plan::accept_tx(db, "t", "c", "k1", &first))
        .unwrap();
    // The recovery capsule (and so task_get_context) lists the outcomes in force verbatim.
    let capsule = s
        .read(|db| cortex_core::recovery_context::snapshot(db, "t"))
        .unwrap();
    assert_eq!(capsule["plan_summary"]["outcomes"], first["outcomes"]);
    assert!(capsule["plan_summary"]["outcomes_note"]
        .as_str()
        .unwrap()
        .contains("only {\"id\""));
    // A replan that names the kept outcomes by id alone is accepted with the recorded statements.
    planning(&s);
    let mut by_id = proposal();
    by_id["outcomes"] = json!([{"id":"work"},{"id":"push","deferred":"Still after the work"}]);
    assert!(plan::validate(&by_id).is_ok());
    s.write(|db| plan::accept_tx(db, "t", "c", "k2", &by_id))
        .unwrap();
    let kept = s.read(|db| plan::task_outcomes(db, "t")).unwrap().unwrap();
    assert_eq!(kept[0]["statement"], "The work is done");
    assert_eq!(kept[1]["statement"], "The changes are pushed to GitHub");
    assert_eq!(kept[1]["deferred"], "Still after the work");
    // A dropped or reworded outcome is refused, and the missing ones are named verbatim.
    planning(&s);
    let mut reworded = proposal();
    reworded["outcomes"] =
        json!([{"id":"work"},{"id":"push","statement":"The push is prepared","deferred":"Later"}]);
    assert_eq!(
        s.write(|db| plan::accept_tx(db, "t", "c", "k3", &reworded))
            .unwrap_err()
            .code(),
        "plan_outcome_dropped"
    );
    let stored = s
        .read(|db| {
            let raw: String = db.query_row(
                "SELECT plan_json FROM runtime_tasks WHERE task_id='t'",
                [],
                |r| r.get(0),
            )?;
            Ok(serde_json::from_str::<Value>(&raw)?)
        })
        .unwrap();
    assert_eq!(
        plan::dropped_outcomes(&stored, &reworded),
        vec![
            json!({"id":"push","statement":"The changes are pushed to GitHub","deferred":"Still after the work"})
        ]
    );
    // An id-only entry that names no outcome in force is refused.
    let mut unknown = by_id.clone();
    unknown["outcomes"] =
        json!([{"id":"work"},{"id":"push","deferred":"Later"},{"id":"docs","deferred":"Later"}]);
    assert_eq!(
        s.write(|db| plan::accept_tx(db, "t", "c", "k4", &unknown))
            .unwrap_err()
            .code(),
        "plan_outcome_statement_required"
    );
    assert_eq!(
        plan::unknown_references(Some(&stored), &unknown),
        vec![json!("docs")]
    );
    // A first plan has nothing to refer to: an id-only outcome is refused.
    TaskMachine::new(&s).create("u", "goal", "owner").unwrap();
    s.write(|db| {
        db.execute(
            "UPDATE runtime_tasks SET state='PLANNING' WHERE task_id='u'",
            [],
        )?;
        Ok(())
    })
    .unwrap();
    let mut fresh = proposal();
    fresh["outcomes"] = json!([{"id":"work"}]);
    assert_eq!(
        s.write(|db| plan::accept_tx(db, "u", "c", "k1", &fresh))
            .unwrap_err()
            .code(),
        "plan_outcome_statement_required"
    );
    // A steering amendment may also keep an outcome by id alone.
    s.write(|db| {
        db.execute(
            "UPDATE runtime_tasks SET state='EXECUTING' WHERE task_id='t'",
            [],
        )?;
        Ok(())
    })
    .unwrap();
    let raw: String = s
        .read(|db| {
            Ok(db.query_row(
                "SELECT plan_json FROM runtime_tasks WHERE task_id='t'",
                [],
                |r| r.get(0),
            )?)
        })
        .unwrap();
    let mut editable = plan::steerable_plan(&serde_json::from_str(&raw).unwrap()).unwrap();
    editable["outcomes"] = json!([{"id":"work"},{"id":"push","deferred":"Still after the work"}]);
    let amend = json!({"expected_plan":format!("{:x}", sha2::Sha256::digest(raw.as_bytes())),"plan":editable});
    s.write(|db| plan::amend_active_tx(db, "t", &amend))
        .unwrap();
    let kept = s.read(|db| plan::task_outcomes(db, "t")).unwrap().unwrap();
    assert_eq!(kept[0]["statement"], "The work is done");
}
#[test]
fn repeated_identical_outcome_refusals_are_kept_by_the_runtime_instead_of_spinning() {
    let p = Project::new();
    let s = p.open();
    TaskMachine::new(&s).create("t", "goal", "owner").unwrap();
    planning(&s);
    let mut first = proposal();
    first["outcomes"] = json!([{"id":"work","statement":"The work is done"},
        {"id":"push","statement":"The changes are pushed to GitHub","deferred":"After the work"}]);
    s.write(|db| plan::accept_tx(db, "t", "c", "k1", &first))
        .unwrap();
    planning(&s);
    // The coordinator keeps dropping `push`.
    let narrowed = proposal();
    for attempt in 1..=plan::OUTCOME_REFUSAL_LIMIT {
        let key = format!("r{attempt}");
        assert_eq!(
            s.write(|db| plan::accept_tx(db, "t", "c", &key, &narrowed))
                .unwrap_err()
                .code(),
            "plan_outcome_dropped"
        );
        let relieved = s
            .write(|db| plan::refused_outcomes_tx(db, "t", "c", &key, &narrowed))
            .unwrap();
        if attempt < plan::OUTCOME_REFUSAL_LIMIT {
            assert!(relieved.is_none(), "attempt {attempt}");
        } else {
            let relieved = relieved.unwrap();
            assert_eq!(relieved["state"], "PLAN_READY");
            assert_eq!(relieved["outcomes_kept_by_runtime"], json!(["push"]));
        }
    }
    // The kept outcome stays owed, verbatim, and the loop break is recorded.
    let kept = s.read(|db| plan::task_outcomes(db, "t")).unwrap().unwrap();
    let push = kept.iter().find(|o| o["id"] == "push").unwrap();
    assert_eq!(push["statement"], "The changes are pushed to GitHub");
    assert!(push["deferred"]
        .as_str()
        .unwrap()
        .starts_with("Kept by the runtime"));
    assert_eq!(push["deferred_by"], "runtime");
    let capsule = s
        .read(|db| cortex_core::recovery_context::snapshot(db, "t"))
        .unwrap();
    let shown = capsule["plan_summary"]["outcomes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|o| o["id"] == "push")
        .cloned()
        .unwrap();
    assert_eq!(shown["deferred_by"], "runtime");
    // A runtime-deferred outcome still blocks completion: a final result that leaves it
    // not done or out is refused; only the owner's close as is lets it stay not done.
    use cortex_core::lifecycle::reconciliation::{final_outcomes, goal_met};
    let not_done = json!([{"id":"work","status":"done","evidence":"report r1"},{"id":"push","status":"not_done"}]);
    let without = json!([{"id":"work","status":"done","evidence":"report r1"}]);
    s.read(|db| {
        assert_eq!(
            final_outcomes(db, "t", &not_done, false)
                .unwrap_err()
                .code(),
            "completion_goal_not_met"
        );
        assert_eq!(
            final_outcomes(db, "t", &without, false).unwrap_err().code(),
            "final_outcomes_required"
        );
        assert!(final_outcomes(db, "t", &not_done, true).is_ok());
        assert!(!goal_met(db, "t", &json!({"outcomes":not_done}))?);
        assert!(goal_met(
            db,
            "t",
            &json!({"outcomes":not_done,"owner_closed_as_is":true})
        )?);
        Ok(())
    })
    .unwrap();
    // A later plan that still defers it keeps the runtime mark; a copied mark is ignored.
    planning(&s);
    let mut later = proposal();
    later["outcomes"] =
        json!([{"id":"work"},{"id":"push","deferred":"Next stage","deferred_by":"runtime"}]);
    s.write(|db| plan::accept_tx(db, "t", "c", "later", &later))
        .unwrap();
    let kept = s.read(|db| plan::task_outcomes(db, "t")).unwrap().unwrap();
    assert_eq!(
        kept.iter().find(|o| o["id"] == "push").unwrap()["deferred_by"],
        "runtime"
    );
    assert!(kept
        .iter()
        .find(|o| o["id"] == "work")
        .unwrap()
        .get("deferred_by")
        .is_none());
    let broken: i64 = s
        .read(|db| {
            Ok(db.query_row(
                "SELECT count(*) FROM runtime_events WHERE task_id='t' AND type='LOOP_BROKEN'
            AND json_extract(payload_json,'$.kind')='plan_outcome_refusal'",
                [],
                |r| r.get(0),
            )?)
        })
        .unwrap();
    assert_eq!(broken, 1);
}
#[test]
fn a_refused_outcome_plan_names_each_item_to_fix() {
    let mut p = proposal();
    p["outcomes"] = json!([{"id":"work","statement":"The work is done"},{"id":"push","statement":"Pushed"},
        {"id":"docs","statement":"Docs","deferred":" "},{"id":"both","statement":"Both","deferred":"later"}]);
    p["tasks"][0]["delivers"] = json!(["work", "both", "ghost"]);
    let d = plan::outcome_diagnosis(&p);
    assert_eq!(d["uncovered"], json!(["push"]));
    assert_eq!(d["unknown_delivers"], json!([{"task":"n","id":"ghost"}]));
    assert_eq!(d["delivered_and_deferred"], json!(["both"]));
    assert_eq!(d["deferral_reason_missing"], json!(["docs"]));
    assert_eq!(
        d["defined_outcome_ids"],
        json!(["work", "push", "docs", "both"])
    );
}
#[test]
fn owed_verification_is_visible_and_appended_by_the_runtime_never_refused() {
    let p = Project::new();
    let s = p.open();
    TaskMachine::new(&s).create("t", "goal", "owner").unwrap();
    planning(&s);
    s.write(|db| plan::accept_tx(db, "t", "c", "k1", &proposal()))
        .unwrap();
    let argv = json!(["cargo", "test", "-p", "owed"]);
    s.write(|db| {
        cortex_core::lifecycle::event_tx(
            db,
            "t",
            "VERIFICATION_FAILED",
            json!({"revision":1,
            "commands":[argv],"unresolved_commands":[argv],
            "checks":[{"argv":argv,"exit_code":101,"complete":true,"receipt_ref":"r1"}]}),
        )?;
        db.execute(
            "UPDATE runtime_tasks SET state='PLANNING' WHERE task_id='t'",
            [],
        )?;
        Ok(())
    })
    .unwrap();
    // The coordinator reads the owed argv verbatim in the capsule's plan summary.
    let capsule = s
        .read(|db| cortex_core::recovery_context::snapshot(db, "t"))
        .unwrap();
    assert_eq!(
        capsule["plan_summary"]["required_verification"],
        json!([{"argv":argv,"reason":"failed_check"}])
    );
    assert!(capsule["plan_summary"]["required_verification_note"]
        .as_str()
        .unwrap()
        .contains("appends"));
    // A plan that leaves it out is accepted with the command appended and the event recorded.
    let accepted = s
        .write(|db| plan::accept_tx(db, "t", "c", "k2", &proposal()))
        .unwrap();
    assert_eq!(
        accepted["verification_kept_by_runtime"],
        json!([{"argv":argv,"reason":"failed_check"}])
    );
    let (stored, events): (String, i64) = s
        .read(|db| Ok((
            db.query_row("SELECT json_extract(plan_json,'$.verification') FROM runtime_tasks WHERE task_id='t'", [], |r| r.get(0))?,
            db.query_row("SELECT count(*) FROM runtime_events WHERE task_id='t' AND type='PLAN_VERIFICATION_KEPT'", [], |r| r.get(0))?,
        )))
        .unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&stored).unwrap(),
        json!([["cargo", "test"], argv])
    );
    assert_eq!(events, 1);
}

/// A published, approved independent review of `revision` with the given goal coverage.
fn approved_review(
    s: &cortex_core::Store,
    node: &str,
    revision: i64,
    verdict: &str,
    coverage: Value,
) {
    let digest = "d".repeat(64);
    s.write(|db| {
        db.execute(
            "INSERT OR IGNORE INTO reports VALUES ('r_aaaaaaaaaaaa','t','report','review.md','now')",
            [],
        )?;
        db.execute(
            "INSERT OR IGNORE INTO editions(report_id,title,summary,author,updated_at,digest,size_bytes)
             SELECT 'r_aaaaaaaaaaaa','Review','s','a','now',?,1
             WHERE NOT EXISTS(SELECT 1 FROM editions WHERE report_id='r_aaaaaaaaaaaa')",
            [&digest],
        )?;
        let result = json!({"verdict":verdict,"report_ref":"r_aaaaaaaaaaaa","report_digest":digest,
            "goal_coverage":coverage,"checks":[]});
        db.execute(
            "INSERT INTO runtime_nodes VALUES ('t',?,?,'worker-code-reviewer','Review','[]','[]','review','completed',?,?)",
            (revision, node, format!("assignment-{node}"), result.to_string()),
        )?;
        Ok(())
    })
    .unwrap();
}

fn two_outcomes() -> Value {
    json!([{"id":"a","statement":"A is done"},{"id":"b","statement":"B is done"}])
}

/// A repair plan carries forward only outcomes whose delivery the latest independent
/// review of the plan in force approved, bound to that review's exact retained report;
/// everything else still needs a delivering task.
#[test]
fn a_repair_plan_carries_forward_only_outcomes_an_approved_review_delivered() {
    let p = Project::new();
    let s = p.open();
    TaskMachine::new(&s).create("t", "goal", "owner").unwrap();
    planning(&s);
    let mut first = proposal();
    first["outcomes"] = two_outcomes();
    first["tasks"][0]["delivers"] = json!(["a", "b"]);
    s.write(|db| plan::accept_tx(db, "t", "c", "k1", &first))
        .unwrap();
    let repair = |carried: Value, delivers: Value| {
        let mut next = proposal();
        next["outcomes"] = json!([{"id":"a"},{"id":"b"}]);
        next["tasks"][0]["delivers"] = delivers;
        next["carried_outcomes"] = carried;
        next
    };
    let entry = |id: &str, report: &str| json!({"id":id,"report_ref":report});
    let code = |plan: &Value, key: &str| {
        s.write(|db| plan::accept_tx(db, "t", "c", key, plan))
            .map(|_| "accepted")
            .unwrap_or_else(|e| e.code())
    };
    planning(&s);
    // No review of the plan in force: nothing is carried on trust.
    assert!(s
        .read(|db| plan::carry_forward_candidates(db, "t"))
        .unwrap()
        .is_empty());
    let carry_a = repair(json!([entry("a", "r_aaaaaaaaaaaa")]), json!(["b"]));
    assert_eq!(code(&carry_a, "k2"), "plan_carry_forward_unbound");
    // Without carrying, the uncovered outcome is still refused; the structure is checked.
    assert_eq!(
        code(&repair(json!([]), json!(["b"])), "k3"),
        "plan_outcome_uncovered"
    );
    assert_eq!(
        plan::validate(&repair(
            json!([entry("ghost", "r_aaaaaaaaaaaa")]),
            json!(["b"])
        ))
        .unwrap_err()
        .code(),
        "plan_outcome_unknown"
    );
    for bad in [
        json!([{"id":"a","report_ref":"review"}]),
        json!([entry("a", "r_aaaaaaaaaaaa"), entry("a", "r_aaaaaaaaaaaa")]),
        json!([{"id":"a","report_ref":"r_aaaaaaaaaaaa","extra":1}]),
    ] {
        assert_eq!(
            plan::validate(&repair(bad, json!(["b"])))
                .unwrap_err()
                .code(),
            "invalid_plan_carry_forward"
        );
    }
    // A review that did not approve carries nothing.
    let delivered = json!([{"id":"a","delivered":true},{"id":"b","delivered":false}]);
    approved_review(&s, "_review_1", 1, "REQUEST_CHANGES", delivered.clone());
    assert!(s
        .read(|db| plan::carry_forward_candidates(db, "t"))
        .unwrap()
        .is_empty());
    assert_eq!(code(&carry_a, "k4"), "plan_carry_forward_unbound");
    // The latest review approves: only the outcome it reported delivered is available.
    approved_review(&s, "_review_2", 1, "APPROVE", delivered);
    let available = s
        .read(|db| plan::carry_forward_candidates(db, "t"))
        .unwrap();
    assert_eq!(available.len(), 1);
    assert_eq!(available[0]["id"], "a");
    assert_eq!(available[0]["report_ref"], "r_aaaaaaaaaaaa");
    let capsule = s
        .read(|db| cortex_core::recovery_context::snapshot(db, "t"))
        .unwrap();
    assert_eq!(
        capsule["plan_summary"]["carry_forward_available"],
        json!([{"id":"a","report_ref":"r_aaaaaaaaaaaa"}])
    );
    // Another report, an outcome the review did not deliver, and a task that also
    // delivers (or defers) the carried outcome are all refused.
    assert_eq!(
        code(
            &repair(json!([entry("b", "r_bbbbbbbbbbbb")]), json!(["a"])),
            "k5"
        ),
        "plan_carry_forward_unbound"
    );
    assert_eq!(
        code(
            &repair(
                json!([entry("a", "r_aaaaaaaaaaaa"), entry("b", "r_aaaaaaaaaaaa")]),
                json!([])
            ),
            "k6"
        ),
        "plan_carry_forward_unbound"
    );
    assert_eq!(
        code(
            &repair(json!([entry("a", "r_aaaaaaaaaaaa")]), json!(["a", "b"])),
            "k7"
        ),
        "plan_carry_forward_conflict"
    );
    // The diagnosis of an uncovered plan does not list a carried outcome as uncovered.
    let diagnosis =
        plan::outcome_diagnosis(&repair(json!([entry("a", "r_aaaaaaaaaaaa")]), json!([])));
    assert_eq!(diagnosis["uncovered"], json!(["b"]));
    // The exact approved outcome is carried: only the new work delivers.
    assert_eq!(code(&carry_a, "k8"), "accepted");
    let stored: Value = s
        .read(|db| {
            let raw: String = db.query_row(
                "SELECT plan_json FROM runtime_tasks WHERE task_id='t'",
                [],
                |r| r.get(0),
            )?;
            Ok(serde_json::from_str(&raw)?)
        })
        .unwrap();
    let carried = &stored["carried_outcomes"][0];
    assert_eq!(carried["id"], "a");
    assert_eq!(carried["report_ref"], "r_aaaaaaaaaaaa");
    assert_eq!(carried["report_digest"], "d".repeat(64));
    assert_eq!(carried["review_node"], "_review_2");
    assert_eq!(carried["plan_revision"], 1);
    assert_eq!(stored["tasks"][0]["delivers"], json!(["b"]));
    assert_eq!(stored["outcomes"][0]["statement"], "A is done");
    // The new revision has no review of its own yet: the outcome it carried stays
    // carryable, bound to the original approving review (owner store 2026-12-11: ten
    // `plan_carry_forward_unbound` refusals after a replan of an unreviewed plan).
    planning(&s);
    let inherited = s
        .read(|db| plan::carry_forward_candidates(db, "t"))
        .unwrap();
    assert_eq!(inherited.len(), 1, "{inherited:?}");
    assert_eq!(inherited[0]["id"], "a");
    assert_eq!(inherited[0]["review_node"], "_review_2");
    assert_eq!(inherited[0]["plan_revision"], 1);
    // Only the inherited outcome: b still needs a delivering task.
    assert_eq!(
        code(
            &repair(json!([entry("b", "r_aaaaaaaaaaaa")]), json!(["a"])),
            "k9"
        ),
        "plan_carry_forward_unbound"
    );
    assert_eq!(code(&carry_a, "k10"), "accepted");
    let stored: Value = s
        .read(|db| {
            let raw: String = db.query_row(
                "SELECT plan_json FROM runtime_tasks WHERE task_id='t'",
                [],
                |r| r.get(0),
            )?;
            Ok(serde_json::from_str(&raw)?)
        })
        .unwrap();
    assert_eq!(stored["carried_outcomes"][0]["review_node"], "_review_2");
    assert_eq!(stored["carried_outcomes"][0]["plan_revision"], 1);
    // A review of the plan in force that judges the carried outcome not delivered ends
    // its carry: it needs a delivering task again.
    approved_review(
        &s,
        "_review_3",
        3,
        "REQUEST_CHANGES",
        json!([{"id":"a","delivered":false},{"id":"b","delivered":false}]),
    );
    planning(&s);
    assert!(s
        .read(|db| plan::carry_forward_candidates(db, "t"))
        .unwrap()
        .is_empty());
    assert_eq!(code(&carry_a, "k11"), "plan_carry_forward_unbound");
}

/// A carried outcome that names the exact approved outcome id but a stale, foreign or
/// missing report is bound by the runtime to its own record of the approving review:
/// the id is unambiguous, so the mechanical mismatch no longer refuses the plan.
#[test]
fn a_carried_outcome_with_a_wrong_or_missing_report_ref_is_bound_by_the_runtime() {
    for entry in [
        json!({"id":"a","report_ref":"r_bbbbbbbbbbbb"}),
        json!({"id":"a"}),
    ] {
        let p = Project::new();
        let s = p.open();
        TaskMachine::new(&s).create("t", "goal", "owner").unwrap();
        planning(&s);
        let mut first = proposal();
        first["outcomes"] = two_outcomes();
        first["tasks"][0]["delivers"] = json!(["a", "b"]);
        s.write(|db| plan::accept_tx(db, "t", "c", "k1", &first))
            .unwrap();
        approved_review(
            &s,
            "_review_1",
            1,
            "APPROVE",
            json!([{"id":"a","delivered":true},{"id":"b","delivered":false}]),
        );
        let mut next = proposal();
        next["outcomes"] = json!([{"id":"a"},{"id":"b"}]);
        next["tasks"][0]["delivers"] = json!(["b"]);
        next["carried_outcomes"] = json!([entry]);
        planning(&s);
        s.write(|db| plan::accept_tx(db, "t", "c", "k2", &next))
            .expect("a unique approved id is bound by the runtime");
        let stored: Value = s
            .read(|db| {
                let raw: String = db.query_row(
                    "SELECT plan_json FROM runtime_tasks WHERE task_id='t'",
                    [],
                    |r| r.get(0),
                )?;
                Ok(serde_json::from_str(&raw)?)
            })
            .unwrap();
        assert_eq!(stored["carried_outcomes"][0]["id"], "a");
        assert_eq!(
            stored["carried_outcomes"][0]["report_ref"],
            "r_aaaaaaaaaaaa"
        );
        assert_eq!(stored["carried_outcomes"][0]["review_node"], "_review_1");
    }
}

/// An amendment of an active plan keeps or releases a carried outcome, never adds one.
#[test]
fn an_amendment_keeps_or_releases_carried_outcomes_but_never_adds_one() {
    let p = Project::new();
    let s = p.open();
    TaskMachine::new(&s).create("t", "goal", "owner").unwrap();
    planning(&s);
    let mut first = proposal();
    first["outcomes"] = two_outcomes();
    first["tasks"][0]["delivers"] = json!(["a", "b"]);
    s.write(|db| plan::accept_tx(db, "t", "c", "k1", &first))
        .unwrap();
    planning(&s);
    approved_review(
        &s,
        "_review_1",
        1,
        "APPROVE",
        json!([{"id":"a","delivered":true},{"id":"b","delivered":false}]),
    );
    let mut repair = proposal();
    repair["outcomes"] = json!([{"id":"a"},{"id":"b"}]);
    repair["tasks"][0]["delivers"] = json!(["b"]);
    repair["carried_outcomes"] = json!([{"id":"a","report_ref":"r_aaaaaaaaaaaa"}]);
    s.write(|db| plan::accept_tx(db, "t", "c", "k2", &repair))
        .unwrap();
    let stored = || -> Value {
        s.read(|db| {
            let raw: String = db.query_row(
                "SELECT plan_json FROM runtime_tasks WHERE task_id='t'",
                [],
                |r| r.get(0),
            )?;
            Ok(serde_json::from_str(&raw)?)
        })
        .unwrap()
    };
    let amend = |plan: Value| {
        let raw: String = s
            .read(|db| {
                Ok(db.query_row(
                    "SELECT plan_json FROM runtime_tasks WHERE task_id='t'",
                    [],
                    |r| r.get(0),
                )?)
            })
            .unwrap();
        let args = json!({"expected_plan":format!("{:x}", sha2::Sha256::digest(raw.as_bytes())),"plan":plan});
        s.write(|db| plan::amend_active_tx(db, "t", &args))
            .map(|_| ())
            .map_err(|e| e.code())
    };
    s.write(|db| {
        db.execute(
            "UPDATE runtime_tasks SET state='EXECUTING' WHERE task_id='t'",
            [],
        )?;
        Ok(())
    })
    .unwrap();
    // The editable view carries the entry, so a plain amendment stays covered.
    let mut editable = plan::steerable_plan(&stored()).unwrap();
    assert_eq!(editable["carried_outcomes"][0]["id"], "a");
    editable["tasks"][0]["objective"] = json!("Work, refined");
    assert_eq!(amend(editable.clone()), Ok(()));
    assert_eq!(stored()["carried_outcomes"][0]["review_node"], "_review_1");
    // A full replacement that says nothing about carried outcomes keeps them.
    let mut silent = editable.clone();
    silent.as_object_mut().unwrap().remove("carried_outcomes");
    silent["tasks"][0]["objective"] = json!("Work, refined again");
    assert_eq!(amend(silent), Ok(()));
    assert_eq!(stored()["carried_outcomes"][0]["id"], "a");
    // A task that now delivers the carried outcome releases it explicitly.
    let mut released = editable.clone();
    released["carried_outcomes"] = json!([]);
    released["tasks"][0]["delivers"] = json!(["a", "b"]);
    assert_eq!(amend(released), Ok(()));
    assert!(stored().get("carried_outcomes").is_none());
    // An amendment cannot add a carried outcome: acceptance of a plan binds it.
    let mut added = plan::steerable_plan(&stored()).unwrap();
    added["tasks"][0]["delivers"] = json!(["b"]);
    added["carried_outcomes"] = json!([{"id":"a","report_ref":"r_aaaaaaaaaaaa"}]);
    assert_eq!(amend(added), Err("plan_carry_forward_not_amendable"));
}

#[test]
fn node_context_is_accepted_within_bounds_and_refused_with_exact_limits() {
    let mut plan = proposal();
    plan["tasks"][0]["context"] = json!({
        "files":[{"path":"crates/a/src/lib.rs","lines":"10-40","why":"entry point"}],
        "facts":["The parser is in lib.rs"],"decisions":["Keep the public API"],"avoid":["docs/"]});
    assert!(plan::validate(&plan).is_ok());
    let refused = |context: Value| {
        let mut plan = proposal();
        plan["tasks"][0]["context"] = context;
        plan::validate(&plan)
    };
    for field in ["facts","decisions","avoid"] {
        assert!(refused(json!({(field):(0..20).map(|i|format!("{i}{}", "я".repeat(900))).collect::<Vec<_>>()})).is_ok());
        assert!(refused(json!({(field):[" "]})).is_err());
    }
    assert!(refused(json!({"files":[{"path":"file","why":"x".repeat(7000)}]})).is_ok());
    assert!(matches!(refused(json!({"files":(0..13).map(|n| json!({"path":format!("f{n}")})).collect::<Vec<_>>()})),
        Err(cortex_core::CoreError::PlanContextLimit { limit:12,actual:13,.. })));
    assert!(refused(json!({"files":[{"path":"x".repeat(513)}]})).is_err());
    assert!(refused(json!({"facts":["я".repeat(417), "文".repeat(24000)]})).is_ok());
    assert!(refused(json!({"facts":["  "]})).is_err());
    assert!(refused(json!({"facts":[17]})).is_err());
    let first = json!({"facts":["я".repeat(417)]});
    let second = json!({"facts":["文".repeat(24000)]});
    let merged = cortex_core::plan_context::union(&first,&second).unwrap().unwrap();
    assert_eq!(merged["facts"],json!([first["facts"][0],second["facts"][0]]));
    assert!(refused(json!({"unknown":[]})).is_err());
    assert!(refused(json!({"files":[{"why":"no path"}]})).is_err());
}

fn chain() -> Value {
    let mut plan = proposal();
    let mut pin = plan["tasks"][0].clone();
    pin["id"] = json!("pin");
    pin["objective"] = json!("Pin the updated change");
    let mut bind = pin.clone();
    bind["id"] = json!("bind");
    bind["objective"] = json!("Bind the candidate verification");
    bind["dependencies"] = json!(["pin"]);
    plan["tasks"] = json!([pin, bind]);
    plan
}

fn event_count(s: &cortex_core::Store, kind: &str) -> i64 {
    s.read(|db| {
        Ok(db.query_row(
            "SELECT count(*) FROM runtime_events WHERE task_id='t' AND type=?",
            [kind],
            |r| r.get::<_, i64>(0),
        )?)
    })
    .unwrap()
}

fn node_count(s: &cortex_core::Store) -> i64 {
    s.read(|db| Ok(db.query_row("SELECT count(*) FROM runtime_nodes", [], |r| r.get(0))?))
        .unwrap()
}

#[test]
fn a_small_dependency_chain_is_fused_at_acceptance_and_stays_mapped() {
    let p = Project::new();
    let s = p.open();
    TaskMachine::new(&s).create("t", "goal", "owner").unwrap();
    planning(&s);
    let mut submitted = chain();
    submitted["runtime_fusion"] = json!(true);
    submitted["tasks"][1]["objective"] = json!("Update the polling interval in the client");
    let reply = s
        .write(|db| plan::accept_tx(db, "t", "c", "k", &submitted))
        .unwrap();
    assert_eq!(
        reply["nodes_fused_by_runtime"][0]["merged_from"],
        json!(["pin", "bind"])
    );
    assert_eq!(event_count(&s, "PLAN_NODES_FUSED"), 1);
    assert_eq!(node_count(&s), 1);
    s.read(|db| {
        let objective: String =
            db.query_row("SELECT objective FROM runtime_nodes", [], |r| r.get(0))?;
        assert!(objective.contains("Step 2 (plan node bind)"));
        // The fused assignment's brief maps back to the original node ids.
        let brief = cortex_core::assignment_brief::extras(
            db,
            "t",
            "pin",
            "worker-backend-dev",
            "execution",
        )?;
        assert_eq!(brief["fused_from"]["plan_nodes"], json!(["pin", "bind"]));
        // Verification and outcomes stay as submitted; review is runtime-owned.
        let raw: String = db.query_row(
            "SELECT plan_json FROM runtime_tasks WHERE task_id='t'",
            [],
            |r| r.get(0),
        )?;
        let plan: Value = serde_json::from_str(&raw)?;
        assert_eq!(plan["verification"], json!([["cargo", "test"]]));
        assert_eq!(plan["outcomes"][0]["id"], "work");
        assert_eq!(plan["tasks"][0]["delivers"], json!(["work"]));
        Ok(())
    })
    .unwrap();
}

#[test]
fn isolate_and_answer_plans_are_not_fused() {
    let mut isolated = chain();
    isolated["runtime_fusion"] = json!(true);
    isolated["tasks"][1]["objective"] = json!("Update the polling interval in the client");
    isolated["tasks"][1]["isolate"] = json!(true);
    assert!(plan::validate(&isolated).is_ok());
    let mut bad = chain();
    bad["tasks"][1]["isolate"] = json!("yes");
    assert_eq!(
        plan::validate(&bad).unwrap_err().code(),
        "invalid_plan_node"
    );
    let mut answer = chain();
    answer["runtime_fusion"] = json!(true);
    answer["deliverable"] = json!("answer");
    answer["verification"] = json!([]);
    let mut ordered = chain();
    ordered["runtime_fusion"] = json!(true);
    ordered["tasks"][1]["priority"] = json!(1);
    for plan in [chain(), isolated, answer, ordered] {
        let p = Project::new();
        let s = p.open();
        TaskMachine::new(&s).create("t", "goal", "owner").unwrap();
        planning(&s);
        s.write(|db| plan::accept_tx(db, "t", "c", "k", &plan))
            .unwrap();
        assert_eq!(event_count(&s, "PLAN_NODES_FUSED"), 0);
        assert_eq!(node_count(&s), 2);
    }
}

fn owed_dist_scenario(
    message: Option<&str>,
    model_actor: bool,
) -> (Project, cortex_core::Store, Vec<Value>) {
    let p = Project::new();
    let s = p.open();
    TaskMachine::new(&s).create("t", "goal", "owner").unwrap();
    planning(&s);
    s.write(|db| plan::accept_tx(db, "t", "c", "k1", &proposal()))
        .unwrap();
    let dist: Vec<Value> = vec![
        json!([
            "bash",
            "dist/cortex-pr12-gate-20261210/verify.sh",
            "--baseline"
        ]),
        json!([
            "bash",
            "dist/cortex-pr12-gate-20261210/verify.sh",
            "--diagnose-launch"
        ]),
        json!([
            "python3",
            "-I",
            "dist/cortex-pr12-gate-20261210/selftest.py"
        ]),
        json!([
            "python3",
            "-I",
            "dist/cortex-pr12-recheck-20261210/verify-candidate.py"
        ]),
    ];
    let mut all = dist.clone();
    all.push(json!(["bash", "test-all.sh"]));
    s.write(|db| {
        cortex_core::lifecycle::event_tx(
            db,
            "t",
            "VERIFICATION_FAILED",
            json!({"revision":1,"commands":all,"unresolved_commands":all,"checks":[]}),
        )?;
        if let Some(text) = message {
            if model_actor {
                db.execute(
                    "INSERT INTO runtime_events(task_id,type,actor,payload_json,created_at)
                     VALUES ('t','USER_STEERING','coordinator',?,'0')",
                    [json!({"text":text,"request":"m1","delivery":"restart"}).to_string()],
                )?;
            } else {
                cortex_core::lifecycle::event_tx(
                    db,
                    "t",
                    "USER_STEERING",
                    json!({"text":text,"request":"m1","delivery":"restart"}),
                )?;
            }
        }
        db.execute(
            "UPDATE runtime_tasks SET state='PLANNING' WHERE task_id='t'",
            [],
        )?;
        Ok(())
    })
    .unwrap();
    (p, s, dist)
}
fn owed(s: &cortex_core::Store) -> Vec<Value> {
    s.read(|db| plan::required_verification_view(db, "t"))
        .unwrap()
        .into_iter()
        .map(|v| v["argv"].clone())
        .collect()
}

#[test]
fn owner_message_naming_a_removed_path_retires_its_owed_checks() {
    let text = "А зачем ты используешь dist/cortex-pr12-gate-20261210 - его даже в гите нет, удали его и dist/cortex-pr12-recheck-20261210, тесты делай только те что заложены в проект";
    let (_p, s, dist) = owed_dist_scenario(Some(text), false);
    assert_eq!(owed(&s), vec![json!(["bash", "test-all.sh"])]);
    let capsule = s
        .read(|db| cortex_core::recovery_context::snapshot(db, "t"))
        .unwrap();
    let view = capsule["plan_summary"]["verification_retired_by_owner"]
        .as_array()
        .unwrap();
    assert_eq!(view.len(), 4);
    assert_eq!(view[0]["argv"], dist[0]);
    assert_eq!(view[0]["matched_token"], "dist/cortex-pr12-gate-20261210");
    let accepted = s
        .write(|db| plan::accept_tx(db, "t", "c", "k2", &proposal()))
        .unwrap();
    assert_eq!(
        accepted["verification_kept_by_runtime"],
        json!([{"argv":["bash","test-all.sh"],"reason":"failed_check"}])
    );
    let events: i64 = s
        .read(|db| {
            Ok(db.query_row(
                "SELECT count(*) FROM runtime_events WHERE task_id='t' AND type='PLAN_VERIFICATION_RETIRED_BY_OWNER'",
                [],
                |r| r.get(0),
            )?)
        })
        .unwrap();
    assert_eq!(events, 4);
}

#[test]
fn bare_directory_name_retires_the_owed_checks_under_it() {
    let (_p, s, _) = owed_dist_scenario(Some("удали dist, тесты только проектные"), false);
    assert_eq!(owed(&s), vec![json!(["bash", "test-all.sh"])]);
    let (_p, s, _) = owed_dist_scenario(Some("remove the tests"), false);
    assert_eq!(owed(&s).len(), 5);
}

#[test]
fn only_the_named_path_is_retired() {
    let text = "А зачем ты используешь dist/cortex-pr12-gate-20261210 - удали его";
    let (_p, s, dist) = owed_dist_scenario(Some(text), false);
    assert_eq!(
        owed(&s),
        vec![json!(["bash", "test-all.sh"]), dist[3].clone()]
    );
    // A prefix that is not on a token boundary names nothing.
    let (_p, s, _) = owed_dist_scenario(Some("remove dist/cortex-pr12-gate"), false);
    assert_eq!(owed(&s).len(), 5);
}

#[test]
fn english_owner_message_retires_and_keeps_project_checks() {
    let (_p, s, dist) = owed_dist_scenario(
        Some("Don't use `dist/cortex-pr12-recheck-20261210/` anymore, only the project's tests."),
        false,
    );
    let left = owed(&s);
    assert_eq!(left.len(), 4);
    assert!(!left.contains(&dist[3]));
}

#[test]
fn owner_retirement_preserves_ambiguous_names_across_commands() {
    let (_p, s, _) = owed_dist_scenario(Some("remove verify.sh"), false);
    assert_eq!(owed(&s).len(), 5);
    let (_p, s, _) = owed_dist_scenario(
        Some("remove dist/cortex-pr12-gate-20261210/verify.sh and keep test-all.sh"),
        false,
    );
    assert_eq!(owed(&s).len(), 3);
    let (_p, s, _) = owed_dist_scenario(
        Some("remove dist and keep dist/cortex-pr12-gate-20261210/verify.sh"),
        false,
    );
    assert_eq!(owed(&s).len(), 3);
}

#[test]
fn owner_message_without_removal_intent_retires_nothing() {
    let (_p, s, _) = owed_dist_scenario(
        Some("Please run dist/cortex-pr12-gate-20261210/verify.sh again, but do not delete dist/cortex-pr12-gate-20261210"),
        false,
    );
    assert_eq!(owed(&s).len(), 5);
}

#[test]
fn a_model_message_never_retires() {
    let (_p, s, _) = owed_dist_scenario(
        Some("remove dist/cortex-pr12-gate-20261210 and dist/cortex-pr12-recheck-20261210"),
        true,
    );
    assert_eq!(owed(&s).len(), 5);
}

#[test]
fn a_later_owner_message_that_restores_the_path_restores_the_obligation() {
    let (_p, s, _) = owed_dist_scenario(Some("delete dist/cortex-pr12-gate-20261210"), false);
    assert_eq!(owed(&s).len(), 2);
    s.write(|db| {
        cortex_core::lifecycle::event_tx(
            db,
            "t",
            "USER_STEERING",
            json!({"text":"keep dist/cortex-pr12-gate-20261210 and run it","request":"m2","delivery":"restart"}),
        )?;
        Ok(())
    })
    .unwrap();
    assert_eq!(owed(&s).len(), 5);
}

#[test]
fn an_accepted_plan_that_already_carries_a_retired_check_drops_it_before_verification() {
    let text = "удали dist/cortex-pr12-gate-20261210";
    let (_p, s, dist) = owed_dist_scenario(Some(text), false);
    let mut carried = vec![json!(["cargo", "test"])];
    carried.extend(dist.clone());
    carried.push(json!(["bash", "test-all.sh"]));
    s.write(|db| {
        db.execute(
            "UPDATE runtime_tasks SET plan_json=? WHERE task_id='t'",
            [json!({"tasks":[],"verification":carried}).to_string()],
        )?;
        let dropped = cortex_core::lifecycle::owner_retirement::retire_tx(db, "t")?;
        assert_eq!(dropped.len(), 3);
        let plan: String = db.query_row(
            "SELECT plan_json FROM runtime_tasks WHERE task_id='t'",
            [],
            |r| r.get(0),
        )?;
        let plan: Value = serde_json::from_str(&plan).unwrap();
        assert_eq!(
            plan["verification"],
            json!([["cargo", "test"], dist[3], ["bash", "test-all.sh"]])
        );
        // Idempotent: nothing more to drop.
        assert!(cortex_core::lifecycle::owner_retirement::retire_tx(db, "t")?.is_empty());
        Ok(())
    })
    .unwrap();
}

fn chained(scopes: [&str; 2]) -> Value {
    let mut plan = proposal();
    let mut first = plan["tasks"][0].clone();
    first["id"] = json!("first");
    first["scope"] = json!([scopes[0]]);
    let mut second = first.clone();
    second["id"] = json!("second");
    second["scope"] = json!([scopes[1]]);
    second["dependencies"] = json!(["first"]);
    plan["tasks"] = json!([first, second]);
    plan
}

#[test]
fn disjoint_steps_keep_coordinator_order_on_first_submission() {
    let project = Project::new();
    let store = project.open();
    TaskMachine::new(&store)
        .create("t", "goal", "owner")
        .unwrap();
    planning(&store);
    let submitted = chained(["crates/a", "docs/b.md"]);
    let receipt = store
        .write(|db| plan::accept_tx(db, "t", "c", "k1", &submitted))
        .unwrap();
    assert_eq!(receipt["state"], "PLAN_READY");
    let dependencies: String = store
        .read(|db| {
            Ok(db.query_row(
            "SELECT dependencies_json FROM runtime_nodes WHERE task_id='t' AND node_id='second'",
            [],
            |row| row.get(0),
        )?)
        })
        .unwrap();
    assert_eq!(dependencies, r#"["first"]"#);
    assert_eq!(event_count(&store, "PLAN_ACCEPTED"), 1);
}

#[test]
fn coordinator_settings_survive_admission_amendment_and_ordered_claims() {
    use cortex_core::{lifecycle::completion, scheduler, strategy};
    let project = Project::new();
    let store = project.open();
    let owner = TaskMachine::new(&store)
        .create("t", "goal", "owner")
        .unwrap();
    planning(&store);
    let mut submitted = chain();
    submitted["execution_mode"] = json!("fast");
    submitted["max_parallel_workers"] = json!(1);
    submitted["runtime_fusion"] = json!(false);
    submitted["review_policy"] = json!({"intermediate":false});
    submitted["tasks"][0]["priority"] = json!(8);
    submitted["tasks"][1]["priority"] = json!(0);
    let mut independent = submitted["tasks"][0].clone();
    independent["id"] = json!("guide");
    independent["scope"] = json!(["docs/guide.md"]);
    independent["priority"] = json!(20);
    submitted["tasks"].as_array_mut().unwrap().push(independent);
    store
        .write(|db| {
            plan::accept_tx(db, "t", "c", "plan", &submitted)?;
            assert_eq!(strategy::current_mode(db, "t")?, Some(strategy::Mode::Fast));
            completion::execution_baseline_tx(
                db,
                "t",
                &completion::EvidenceSnapshot {
                    project_digest: Some("a".repeat(64)),
                    ..Default::default()
                },
            )
        })
        .unwrap();
    let snapshot = || {
        store
            .read(|db| {
                let raw: String = db.query_row(
                    "SELECT plan_json FROM runtime_tasks WHERE task_id='t'",
                    [],
                    |row| row.get(0),
                )?;
                let editable = plan::steerable_plan(&serde_json::from_str(&raw)?)?;
                let digest = format!("{:x}", sha2::Sha256::digest(raw.as_bytes()));
                Ok(json!({"expected_plan":digest,"plan":editable}))
            })
            .unwrap()
    };
    let mut amendment = snapshot();
    assert_eq!(amendment["plan"]["execution_mode"], "fast");
    assert_eq!(amendment["plan"]["max_parallel_workers"], 1);
    assert_eq!(amendment["plan"]["tasks"][2]["priority"], 20);
    amendment["plan"]["review_policy"]["intermediate"] = json!(true);
    amendment["plan"]["execution_mode"] = json!("collaborative");
    amendment["plan"]["runtime_fusion"] = json!(true);
    amendment["plan"]["tasks"][2]["priority"] = json!(1);
    let mut weakened = amendment.clone();
    weakened["plan"]["verification"] = json!([["cargo", "check"]]);
    assert_eq!(
        store
            .write(|db| plan::amend_active_tx(db, "t", &weakened))
            .unwrap_err()
            .code(),
        "active_plan_verification_locked"
    );
    store
        .write(|db| plan::amend_active_tx(db, "t", &amendment))
        .unwrap();
    let mut active = snapshot();
    assert_eq!(active["plan"], amendment["plan"]);
    assert_eq!(
        store.read(|db| strategy::current_mode(db, "t")).unwrap(),
        Some(strategy::Mode::Collaborative)
    );
    let claims = scheduler::claim_ready(
        &store,
        "t",
        &owner,
        "native-host",
        &scheduler::policy::NativePolicy::default(),
    )
    .unwrap();
    let events = store.read(|db| {
        let mut stmt = db.prepare("SELECT json_extract(payload_json,'$.node'),json_extract(payload_json,'$.assignment_ref') FROM runtime_events WHERE task_id='t' AND type='ASSIGNMENT_CREATED' ORDER BY id")?;
        let rows = stmt.query_map([], |r|Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?)))?.collect::<Result<Vec<_>,_>>()?;
        Ok(rows)
    }).unwrap();
    assert_eq!(
        events
            .iter()
            .map(|(node, _)| node.as_str())
            .collect::<Vec<_>>(),
        ["guide"]
    );
    assert_eq!(
        claims,
        events.into_iter().map(|(_, id)| id).collect::<Vec<_>>()
    );
    active["plan"]["tasks"][2]["priority"] = json!(42);
    assert_eq!(
        store
            .write(|db| plan::amend_active_tx(db, "t", &active))
            .unwrap_err()
            .code(),
        "active_plan_node_already_claimed"
    );
    store
        .write(|db| {
            let policy = scheduler::policy::NativePolicy::default();
            assert!(scheduler::claim_ready_tx(db, "t", &owner, "native-host", &policy)?.is_empty());
            let raised = json!({"expected_plan":active["expected_plan"],
                "changes":{"max_parallel_workers":2}});
            plan::amend_active_tx(db, "t", &raised)?;
            let claims = scheduler::claim_ready_tx(db, "t", &owner, "native-host", &policy)?;
            let pin: String = db.query_row(
                "SELECT assignment_ref FROM runtime_nodes WHERE task_id='t' AND node_id='pin'",
                [],
                |r| r.get(0),
            )?;
            assert_eq!(claims, [pin]);
            Ok(())
        })
        .unwrap();
}

#[test]
fn coordinator_rank_decides_which_ready_writer_claims_a_shared_scope() {
    use cortex_core::{lifecycle::completion, scheduler};

    for (pin_rank, peer_rank, winner) in [(1, 8, "pin"), (8, 1, "peer")] {
        let project = Project::new();
        let store = project.open();
        let owner = TaskMachine::new(&store)
            .create("t", "goal", "owner")
            .unwrap();
        planning(&store);
        let mut submitted = chain();
        submitted["tasks"][0]["priority"] = json!(pin_rank);
        submitted["tasks"][1]["priority"] = json!(0);
        let mut peer = submitted["tasks"][0].clone();
        peer["id"] = json!("peer");
        peer["priority"] = json!(peer_rank);
        submitted["tasks"].as_array_mut().unwrap().push(peer);
        store
            .write(|db| {
                plan::accept_tx(db, "t", "c", "plan", &submitted)?;
                completion::execution_baseline_tx(
                    db,
                    "t",
                    &completion::EvidenceSnapshot {
                        project_digest: Some("a".repeat(64)),
                        ..Default::default()
                    },
                )
            })
            .unwrap();

        let claims = scheduler::claim_ready(
            &store,
            "t",
            &owner,
            "native-host",
            &scheduler::policy::NativePolicy::default(),
        )
        .unwrap();
        assert_eq!(claims.len(), 1);
        assert_eq!(event_count(&store, "ASSIGNMENT_CREATED"), 1);
        let (node, assignment): (String, String) = store
            .read(|db| {
                Ok(db.query_row(
                    "SELECT node_id, assignment_ref FROM runtime_nodes
                     WHERE task_id='t' AND status='running'",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )?)
            })
            .unwrap();
        assert_eq!(node, winner);
        assert_eq!(claims, [assignment]);
    }
}

#[test]
fn full_plan_amendment_controls_ready_node_order_when_ranks_tie() {
    use cortex_core::{lifecycle::completion, scheduler};

    let project = Project::new();
    let store = project.open();
    let owner = TaskMachine::new(&store)
        .create("t", "goal", "owner")
        .unwrap();
    planning(&store);
    let mut submitted = proposal();
    submitted["tasks"][0]["priority"] = json!(1);
    let mut peer = submitted["tasks"][0].clone();
    peer["id"] = json!("peer");
    submitted["tasks"].as_array_mut().unwrap().push(peer);
    store
        .write(|db| {
            plan::accept_tx(db, "t", "c", "plan", &submitted)?;
            completion::execution_baseline_tx(
                db,
                "t",
                &completion::EvidenceSnapshot {
                    project_digest: Some("a".repeat(64)),
                    ..Default::default()
                },
            )?;
            let raw: String = db.query_row(
                "SELECT plan_json FROM runtime_tasks WHERE task_id='t'",
                [],
                |row| row.get(0),
            )?;
            let mut editable = plan::steerable_plan(&serde_json::from_str(&raw)?)?;
            editable["tasks"].as_array_mut().unwrap().swap(0, 1);
            plan::amend_active_tx(
                db,
                "t",
                &json!({"expected_plan":format!("{:x}",sha2::Sha256::digest(raw.as_bytes())),
                    "plan":editable}),
            )?;
            let claims = scheduler::claim_ready_tx(
                db,
                "t",
                &owner,
                "native-host",
                &scheduler::policy::NativePolicy::default(),
            )?;
            let (node, assignment): (String, String) = db.query_row(
                "SELECT node_id,assignment_ref FROM runtime_nodes WHERE task_id='t' AND status='running'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?;
            assert_eq!(node, "peer");
            assert_eq!(claims, [assignment]);
            Ok(())
        })
        .unwrap();
}

#[test]
fn coordinator_plan_checks_types_and_enforces_risk_floor() {
    let mut submitted = proposal();
    for (field, invalid) in [
        ("runtime_fusion", json!(null)),
        ("execution_mode", json!("direct")),
        ("max_parallel_workers", json!(0)),
        ("max_parallel_workers", json!(65)),
        ("max_parallel_workers", json!(1.5)),
        ("max_parallel_workers", json!("1")),
        ("review_policy", json!({"intermediate":"false"})),
        ("review_policy", json!({"final":false})),
        ("review_policy", json!({"nodes":["n"]})),
        (
            "review_policy",
            json!({"intermediate":true,"nodes":["missing"]}),
        ),
        (
            "review_policy",
            json!({"intermediate":true,"nodes":["n","n"]}),
        ),
    ] {
        let mut bad = submitted.clone();
        bad[field] = invalid;
        assert!(plan::validate(&bad).is_err());
    }
    for invalid in [json!(-1), json!(1000001), json!(1.5), json!("1")] {
        let mut bad = submitted.clone();
        bad["tasks"][0]["priority"] = invalid;
        assert_eq!(
            plan::validate(&bad).unwrap_err().code(),
            "invalid_plan_node"
        );
    }
    let project = Project::new();
    let store = project.open();
    TaskMachine::new(&store)
        .create("t", "goal", "owner")
        .unwrap();
    planning(&store);
    submitted["execution_mode"] = json!("fast");
    let mut early = submitted.clone();
    early["outcomes"][0]["ready_action"] = json!({"repository":"org/repo","issue":7});
    early["verification_outcomes_by_command"] =
        json!([{"argv":["cargo","test"],"outcomes":["work"]}]);
    assert_eq!(
        plan::validate(&early).unwrap_err().code(),
        "invalid_review_policy"
    );
    early["review_policy"] = json!({"intermediate":true});
    assert!(plan::validate(&early).is_ok());
    submitted["tasks"][0]["scope"] = json!(["src/storage/migration.rs"]);
    store
        .write(|db| plan::accept_tx(db, "t", "c", "risk", &submitted))
        .unwrap();
    assert_eq!(
        store
            .read(|db| cortex_core::strategy::current_mode(db, "t"))
            .unwrap(),
        Some(cortex_core::strategy::Mode::Deep)
    );
}

#[test]
fn ready_plan_handoff_fences_only_the_submitting_turn_after_effects_settle() {
    use cortex_core::channels::{self, Principal};
    let project = Project::new();
    let store = project.open();
    let owner = TaskMachine::new(&store)
        .create("t", "Work", "owner")
        .unwrap();
    planning(&store);
    store.write(|db| {
        let c = channels::issue_tx(db, "t", &owner, Principal::Coordinator)?;
        channels::bind_session_tx(db, &c, "session")?;
        let i = channels::authenticate(db, &c.channel_id, c.secret(), true)?;
        plan::accept_tx(db, "t", &c.channel_id, "submit", &proposal())?;
        let handoff = |revision, channel: &str, attempt: &str| {
            plan::handoff_coordinator_tx(db, "t", &owner, revision, channel, attempt)
        };
        assert!(!handoff(0, &c.channel_id, &i.attempt)?);
        assert!(!handoff(1, "other", &i.attempt)?);
        assert!(!handoff(1, &c.channel_id, "other")?);
        db.execute("INSERT INTO runtime_requests VALUES ('t','edit',?,'project_edit','d','{}')", [&c.channel_id])?;
        assert!(!handoff(1, &c.channel_id, &i.attempt)?);
        assert!(!handoff(1, &c.channel_id, &i.attempt)?);
        db.execute("DELETE FROM runtime_requests WHERE request_key='edit'", [])?;
        db.execute("INSERT INTO runtime_requests VALUES ('t','command',?,'command_run','d',?)",
            (&c.channel_id, json!({"tool_call_ref":"active-command","complete":false,"settled":false}).to_string()))?;
        assert!(!handoff(1, &c.channel_id, &i.attempt)?);
        assert!(!handoff(1, &c.channel_id, &i.attempt)?);
        db.execute("UPDATE runtime_requests SET result_json=? WHERE request_key='command'",
            [json!({"tool_call_ref":"active-command","complete":true,"settled":true,"exit_code":0}).to_string()])?;
        db.execute("INSERT INTO pending_questions(id,task_id,dedup_key,text,created_at) VALUES('q','t','q','question','now')", [])?;
        assert!(!handoff(1, &c.channel_id, &i.attempt)?);
        db.execute("UPDATE pending_questions SET status='answered' WHERE id='q'", [])?;
        let offered = |channel: &str| cortex_core::lifecycle::event_tx(db, "t",
            "NATIVE_EXTERNAL_MCP_OFFERED", json!({"channel_id":channel,
                "servers":[{"server":"owner-lookup","tools":1}]}));
        let same_channel = offered(&c.channel_id)?;
        assert!(!handoff(1, &c.channel_id, &i.attempt)?);
        db.execute("DELETE FROM runtime_events WHERE id=?", [same_channel])?;
        offered("another-channel")?;
        assert!(handoff(1, &c.channel_id, &i.attempt)?);
        assert!(plan::coordinator_handed_off(db, "t", &c.channel_id)?);
        assert!(!handoff(1, &c.channel_id, &i.attempt)?);
        assert!(channels::authenticate(db, &c.channel_id, c.secret(), true).is_err());
        let status: String = db.query_row("SELECT status FROM delegation_provisioning WHERE channel_id=?", [&c.channel_id], |r| r.get(0))?;
        assert_eq!(status, "ready");
        let reasons = db.prepare(
            "SELECT json_extract(payload_json,'$.reason') FROM runtime_events
             WHERE task_id='t' AND type='PLAN_COORDINATOR_HANDOFF_WAITING'
               AND json_extract(payload_json,'$.channel_id')=?1
               AND json_extract(payload_json,'$.attempt')=?2
               AND json_extract(payload_json,'$.revision')=1 ORDER BY id",
        )?.query_map((&c.channel_id, &i.attempt), |row| row.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        assert_eq!(reasons, [
            "task_effect_unsettled_or_outcome_unconfirmed",
            "coordinator_command_outcome_unconfirmed",
            "owner_question",
            "external_mcp_offered",
        ]);
        Ok(())
    }).unwrap();
}

//! Policy admission and lifecycle on the production SQLite writer and read model.
mod support;
use cortex_core::{
    lifecycle::{self, automatic, completion, domain, plan, review, MAX_VERIFICATION_REPAIRS},
    ownership::OwnerEpoch,
    ports::CommandObservation,
    projections::ProjectionReader,
    workspace::{self, NativeExecutionPolicy},
    CoreResult, OpenMode, Store, TaskState,
};
use serde_json::{json, Value};
use support::Project;
use workspace_protocol::core::{CoreQuery, Target};

fn draft(s: &Store, p: &Project) -> Value {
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
            "payload":{"description":"Implement the change","checkout":{"kind":"main"}}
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

fn start(enabled: bool) -> (Project, Store, String, Value) {
    let p = Project::new();
    let s = p.open();
    let start = draft(&s, &p);
    let receipt = workspace::start_native_input_with_policy(
        &s,
        "p",
        "owner",
        &start,
        None,
        None,
        enabled.then_some(NativeExecutionPolicy::AutomaticContinuation),
    )
    .unwrap();
    (p, s, receipt["task"].as_str().unwrap().into(), start)
}

fn test_plan() -> Value {
    json!({"tasks":[{"id":"work","role":"backend-dev","objective":"Correct the implementation",
        "dependencies":[],"scope":["src"]}],"verification":[["cargo","test"]]})
}

fn event_count(s: &Store, task: &str, kind: &str) -> i64 {
    s.read(|db| {
        Ok(db.query_row(
            "SELECT count(*) FROM runtime_events WHERE task_id=? AND type=?",
            (task, kind),
            |r| r.get(0),
        )?)
    })
    .unwrap()
}

#[test]
fn invalid_session_launch_backs_off_without_a_strategy_rung() {
    let (_project, store, task, _) = start(true);
    store
        .write(|db| {
            assert_eq!(
                domain::stop_tx(db, &task, automatic::INVALID_SESSION_LAUNCH)?,
                TaskState::Recovering
            );
            let owed = automatic::owed(db, &task)?.unwrap();
            assert_eq!(owed.evidence["infrastructure"], "invalid_launch_arguments");
            assert_eq!(owed.evidence["pause_kind"], automatic::INFRASTRUCTURE_PAUSE);
            assert!(!owed.waiting.is_empty());
            assert!(!automatic::escalated(db, &task)?);
            assert!(automatic::resume_tx(db, &task, owed.event)?.is_none());
            Ok(())
        })
        .unwrap();
    assert_eq!(event_count(&store, &task, "AUTOMATIC_CONTINUATION"), 0);
}

fn review_case(s: &Store, task: &str, verdict: &str) {
    let rev: i64 = s.write(|db| {
        let revision = domain::task_tx(db, task)?.1 + 1;
        db.execute("UPDATE runtime_tasks SET state='REVIEWING',revision=?,plan_json=? WHERE task_id=?",
            (revision, test_plan().to_string(), task))?;
        let result = json!({"verdict":verdict, "report_ref":format!("review-{revision}"),
            "project_digest":"a".repeat(64),"findings":[{"node":"work","fix":"Correct the boundary"}]});
        db.execute("INSERT INTO runtime_nodes VALUES (?,?,'review','worker-code-reviewer','Review','[]','[\"src\"]','review','completed',?,?)",
            (task, revision, format!("review-{revision}"), result.to_string()))?;
        lifecycle::event_tx(db, task, "REVIEW_STARTED", json!({"revision":revision}))?;
        lifecycle::event_tx(db, task, "WORKER_COMPLETED", json!({"assignment_ref":format!("review-{revision}"),"result":result}))?;
        review::advance_tx(db, task)?;
        Ok(revision)
    }).unwrap();
    assert!(rev > 0);
}

#[test]
fn a_review_with_open_items_is_refused_and_named_dead_ends_go_to_automatic_recovery() {
    let (_project, store, task, _) = start(true);
    store.write(|db| {
        db.execute("UPDATE runtime_tasks SET state='REVIEWING',revision=1,plan_json=? WHERE task_id=?",
            (test_plan().to_string(), &task))?;
        db.execute("INSERT INTO runtime_nodes VALUES (?,1,'review','worker-code-reviewer','Review','[]','[]','review','running','first',NULL)",
            [&task])?;
        // A part the reviewer can still cover is not a result: it is refused with
        // exactly that part, and the assignment stays the reviewer's.
        let mut result = json!({"verdict":"INCOMPLETE","report_ref":"first","checks":[],
            "not_covered":[{"item":"README.md","reason":"ran out of time"},
                {"item":"docs/install.md","blocker":"missing_access","reason":"gh auth status shows GitHub is not logged in, so the review cannot reach the pull request"}]});
        assert_eq!(completion::outstanding_tx(db, &task, "first", "review", &result)?,
            Some(("review_coverage_unfinished", vec!["README.md".to_owned()])));
        // An invented category is no dead end either.
        result["not_covered"][0]["blocker"] = json!("no_time");
        assert_eq!(completion::outstanding_tx(db, &task, "first", "review", &result)?.unwrap().0,
            "review_coverage_unfinished");
        result["not_covered"][0]["blocker"] = json!("other_role_work");
        assert_eq!(completion::outstanding_tx(db, &task, "first", "review", &result)?, None);
        // A BLOCK names its confirmed problems; a failed assignment names its dead end.
        let block = json!({"verdict":"BLOCK","report_ref":"first","checks":[],"findings":[]});
        assert_eq!(completion::outstanding_tx(db, &task, "first", "review", &block)?.unwrap().0,
            "review_block_findings_required");
        let mut failed = json!({"assignment_outcome":"failed","report_ref":"w","checks":[]});
        assert_eq!(completion::outstanding_tx(db, &task, "w", "execution", &failed)?.unwrap().0,
            "assignment_blocker_required");
        failed["blocker"] = json!({"kind":"owner_decision","detail":"  "});
        assert!(completion::outstanding_tx(db, &task, "w", "execution", &failed)?.is_some());
        failed["blocker"] = json!({"kind":"owner_decision","detail":"Which API version to keep is the owner's choice."});
        assert_eq!(completion::outstanding_tx(db, &task, "w", "execution", &failed)?, None);
        db.execute(
            "INSERT INTO trusted_channels
                (channel_id,secret_hash,task_id,principal_thread_id,role,assignment_id,attempt_id,owner_epoch,issued_at,revoked_at)
             VALUES ('review-channel','fixture',?,'thread','worker','first','attempt',1,'now','later')",
            [&task],
        )?;
        lifecycle::event_tx(db, &task, "NATIVE_ACCESS_MODE_CONFIRMED",
            json!({"channel_id":"review-channel","access":"guarded"}))?;
        lifecycle::event_tx(db, &task, "NATIVE_SESSION_CONFIGURED",
            json!({"channel_id":"review-channel","assignment":"first","engine":"codex-acp",
                "model":"configured-reviewer","profile":"worker-code-reviewer",
                "review_gateway_tools":["project_read","read_report"]}))?;
        lifecycle::event_tx(db, &task, "NATIVE_SESSION_CONFIGURED",
            json!({"channel_id":"different-channel","assignment":"first","model":"unrelated"}))?;
        // The finished review with only named dead ends goes the Automatic way: the
        // coordinator first, never a second reviewer for the same bytes.
        result["project_digest"] = json!("a".repeat(64));
        db.execute("UPDATE runtime_nodes SET status='completed',result_json=? WHERE task_id=? AND node_id='review'",
            (result.to_string(), &task))?;
        review::advance_tx(db, &task)
    }).unwrap();
    assert_eq!(event_count(&store, &task, "REVIEW_RERUN"), 0);
    assert_eq!(event_count(&store, &task, "REVIEW_DEAD_END_ROUTED"), 1);
    // The failed method goes to the coordinator before any owner action.
    assert_eq!(event_count(&store, &task, "AUTOMATIC_CONTINUATION"), 1);
    assert_eq!(event_count(&store, &task, "OWNER_ACTION_REQUIRED"), 0);
    assert_eq!(support::count(&store, "pending_questions"), 0);
    let reviews: i64 = store
        .read(|db| {
            Ok(db.query_row(
                "SELECT count(*) FROM runtime_nodes WHERE task_id=? AND stage='review'",
                [&task],
                |r| r.get(0),
            )?)
        })
        .unwrap();
    assert_eq!(reviews, 1);
    let owed = store
        .read(|db| automatic::owed(db, &task))
        .unwrap()
        .unwrap();
    assert_eq!(owed.evidence["reason"], "review_incomplete");
    assert_eq!(
        owed.evidence["classification"]["coordinator_required"],
        true
    );
    assert_eq!(owed.evidence["classification"]["service"], "github");
    let gap = &owed.evidence["review_evidence_gap"];
    assert_eq!(gap["gaps"][1]["item"], "docs/install.md");
    assert_eq!(gap["observed_route"]["model"], "configured-reviewer");
    assert_eq!(gap["observed_route"]["access_mode"], "guarded");
    assert_eq!(
        gap["observed_route"]["gateway_tools"],
        json!(["project_read", "read_report"])
    );
    assert_eq!(gap["target_access"], "unconfirmed");
    assert_eq!(owed.evidence["strategy"], automatic::TECHNICAL_CONSULTATION);
}

#[test]
fn failed_review_access_allows_an_explicit_coordinator_question_after_diagnosis() {
    use cortex_core::channels::{self, Principal};
    use lifecycle::{obstacles, owner_gate, skill_proposals};
    let (project, store, task, _) = start(true);
    store.write(|db| {
        db.execute("UPDATE runtime_tasks SET state='REVIEWING',revision=1,plan_json=? WHERE task_id=?",
            (test_plan().to_string(), &task))?;
        let result = json!({"blocker":{"kind":"missing_access","detail":"gh says: not logged into any GitHub hosts"}});
        db.execute("INSERT INTO runtime_nodes VALUES (?,1,'review','worker-code-reviewer','Review','[]','[]','review','failed','reviewer',?)",
            (&task, result.to_string()))?;
        assert!(!obstacles::park_failed_review_tx(db, &task)?);
        domain::stop_tx(db, &task, "review_blocked")?;
        assert!(obstacles::open_actions(db, &task)?.is_empty());
        let owed = automatic::owed(db, &task)?.unwrap();
        assert_eq!(owed.evidence["classification"]["rule"], "access_requires_diagnosis");
        assert_eq!(owed.evidence["strategy"], automatic::TECHNICAL_CONSULTATION);
        assert_eq!(owed.evidence["review_evidence_gap"]["target_access"], "unconfirmed");
        choose_strategy(db, &task, "consult", "Determine whether the private pull request can be inspected through an authorized existing route.")?;
        let selected = automatic::owed(db, &task)?.unwrap();
        automatic::resume_tx(db, &task, selected.event)?.unwrap();
        let owner = db.query_row("SELECT owner_ref,epoch FROM task_owners WHERE task_id=?", [&task],
            |r| Ok(OwnerEpoch { owner: r.get(0)?, epoch: r.get(1)? }))?;
        let channel = channels::issue_tx(db, &task, &owner, Principal::Coordinator)?;
        channels::bind_session_tx(db, &channel, "review-access")?;
        channels::authenticate(db, &channel.channel_id, channel.secret(), true)?;
        let args = json!({"question":"Can you sign in to GitHub for the required private pull request?",
            "owner_decision_kind":"access","why_only_owner":"Only the account holder can restore the missing GitHub login.",
            "options":["I will sign in","Keep access unavailable"],"recommended":1});
        owner_gate::require_request(&args)?;
        let receipt = skill_proposals::request(db, &project.0, &task, &channel.channel_id, "ask-access", &args)?;
        assert_eq!(receipt["state"], "WAITING_USER");
        Ok(())
    }).unwrap();
    assert_eq!(event_count(&store, &task, "OWNER_ACTION_REQUIRED"), 0);
    assert_eq!(support::count(&store, "pending_questions"), 1);
}

#[test]
fn automatic_policy_is_host_admitted_and_bound_to_start_replay() {
    let (p, s, task, cmd) = start(true);
    let policy = Some(NativeExecutionPolicy::AutomaticContinuation);
    assert!(s.read(|db| automatic::enabled(db, &task)).unwrap());
    assert_eq!(event_count(&s, &task, "AUTOMATIC_POLICY_BOUND"), 1);
    assert!(
        workspace::replay_native_start_with_policy(&s, "p", "owner", &cmd, policy)
            .unwrap()
            .is_some()
    );
    assert_eq!(
        workspace::replay_native_start(&s, "p", "owner", &cmd)
            .unwrap_err()
            .code(),
        "payload_conflict"
    );

    let mut model = test_plan();
    model["executionPolicy"] = json!("manual");
    assert!(s
        .write(|db| plan::accept_tx(
            db,
            &task,
            "coordinator",
            "fake-policy",
            &support::with_goal(&model)
        ))
        .is_err());
    assert_eq!(event_count(&s, &task, "AUTOMATIC_POLICY_BOUND"), 1);
    drop(s);
    // There is no migration or write-on-read for the event-backed field.
    let s = Store::open(p.key(), OpenMode::InspectImmutable).unwrap();
    assert!(s.read(|db| automatic::enabled(db, &task)).unwrap());

    let p = Project::new();
    let s = p.open();
    let mut cmd = draft(&s, &p);
    cmd["payload"]["policy"] = json!("automatic_continuation");
    assert_eq!(
        workspace::start_native(&s, "p", "owner", &cmd)
            .unwrap_err()
            .code(),
        "invalid_workspace_request"
    );
    assert_eq!(support::count(&s, "runtime_tasks"), 0);
}

#[test]
fn blocked_review_and_failed_verification_continue_every_task_without_asking() {
    for enabled in [false, true] {
        let (_p, s, task, _) = start(enabled);
        review_case(&s, &task, "BLOCK");
        let status = s.read(|db| automatic::projection(db, &task)).unwrap();
        assert_eq!(
            status.unwrap()["lastContinuationReason"],
            "technical_consultation_pending"
        );
        let owed = s.read(|db| automatic::owed(db, &task)).unwrap().unwrap();
        assert_eq!(owed.evidence["reason"], "review_blocked");
        assert_eq!(owed.evidence["strategy"], automatic::TECHNICAL_CONSULTATION);
        assert_eq!(owed.evidence["strategy_owner"], "coordinator");
        assert_eq!(owed.evidence["reports"][0]["reportId"], "review-1");
        assert_eq!(owed.evidence["review_recovery"]["report_ref"], "review-1");
        assert_eq!(
            owed.evidence["review_recovery"]["findings"][0]["fix"],
            "Correct the boundary"
        );
        assert_eq!(event_count(&s, &task, "ASSIGNMENT_CREATED"), 0);
        assert_eq!(
            event_count(&s, &task, "AUTOMATIC_CONSULTATION_REQUESTED"),
            0
        );
        assert_eq!(event_count(&s, &task, "ASK_USER_REQUIRED"), 0);
        assert_eq!(support::count(&s, "pending_questions"), 0);
        s.write(|db| {
            assert!(automatic::resume_tx(db, &task, owed.event)?.is_none());
            support::coordinator_selects_strategy(
                db, &task, "repair",
                "Correct the boundary identified in review-1 and add a regression check for the edge case.",
            )?;
            let selected = automatic::owed(db, &task)?.unwrap();
            assert_eq!(selected.evidence["strategy"], "repair");
            assert_eq!(selected.evidence["consultation_event"], owed.event);
            assert_eq!(automatic::projection(db, &task)?.unwrap()["lastContinuationReason"], "review_blocked");
            Ok(())
        }).unwrap();
        assert_eq!(
            event_count(&s, &task, "COORDINATOR_RECOVERY_STRATEGY_SELECTED"),
            1
        );
        assert_eq!(event_count(&s, &task, "TARGETED_REVIEW_REPAIR_ASSIGNED"), 0);
        assert_eq!(event_count(&s, &task, "ASK_USER_REQUIRED"), 0);
        assert_eq!(support::count(&s, "pending_questions"), 0);

        let (_p, s, task, _) = start(enabled);
        let snapshot = completion::EvidenceSnapshot {
            project_digest: Some("a".repeat(64)),
            ..Default::default()
        };
        let owner = OwnerEpoch {
            owner: "owner".into(),
            epoch: 1,
        };
        for i in 0..=MAX_VERIFICATION_REPAIRS {
            review_case(&s, &task, "APPROVE");
            s.write(|db| {
                // The owner steers between cycles, so the no-progress guard sees a
                // changed situation and the strategy ladder is what this test follows.
                lifecycle::event_tx(
                    db,
                    &task,
                    "USER_STEERING",
                    json!({"text":format!("round {i}")}),
                )?;
                let receipt = format!("check-{i}");
                completion::retain_check_tx(
                    db,
                    &task,
                    &owner,
                    &receipt,
                    &["cargo".into(), "test".into()],
                    &CommandObservation {
                        complete: true,
                        exit_code: Some(1),
                        receipt_ref: receipt.clone(),
                    },
                    &snapshot,
                )?;
                assert!(!completion::record_verification_tx(
                    db,
                    &task,
                    &[receipt],
                    &snapshot
                )?);
                Ok(())
            })
            .unwrap();
        }
        assert_eq!(event_count(&s, &task, "ASK_USER_REQUIRED"), 0);
        assert_eq!(support::count(&s, "pending_questions"), 0);
        let owed = s.read(|db| automatic::owed(db, &task)).unwrap().unwrap();
        assert_eq!(owed.evidence["reason"], "verification_failed");
        assert_eq!(owed.evidence["events"][0]["type"], "VERIFICATION_FAILED");
        s.write(|db| {
            assert!(automatic::resume_tx(db, &task, owed.event)?.is_none());
            choose_strategy(db, &task, "repair", "Correct the check input and retain the original failing command.")?;
            let selected = automatic::owed(db, &task)?.unwrap();
            assert!(automatic::resume_tx(db, &task, selected.event)?.is_some());
            Ok(())
        }).unwrap();
        let mut replacement = test_plan();
        replacement["verification"] = json!([["cargo", "check"]]);
        // A failed check is never dropped from the repair plan: the runtime appends it.
        let kept = s
            .write(|db| {
                plan::accept_tx(
                    db,
                    &task,
                    "coordinator",
                    "skip",
                    &support::with_goal(&replacement),
                )
            })
            .unwrap();
        assert_eq!(
            kept["verification_kept_by_runtime"][0]["argv"],
            json!(["cargo", "test"])
        );
        assert_eq!(
            kept["verification_kept_by_runtime"][0]["reason"],
            "failed_check"
        );
        assert_eq!(event_count(&s, &task, "PLAN_VERIFICATION_KEPT"), 1);
        let stored: String = s
            .read(|db| {
                Ok(db.query_row(
                    "SELECT plan_json FROM runtime_tasks WHERE task_id=?",
                    [&task],
                    |r| r.get(0),
                )?)
            })
            .unwrap();
        let stored: serde_json::Value = serde_json::from_str(&stored).unwrap();
        assert_eq!(
            stored["verification"],
            json!([["cargo", "check"], ["cargo", "test"]])
        );
        s.write(|db| {
            db.execute(
                "UPDATE runtime_tasks SET state='PLANNING' WHERE task_id=?",
                [&task],
            )?;
            Ok(())
        })
        .unwrap();
        s.write(|db| {
            plan::accept_tx(
                db,
                &task,
                "coordinator",
                "repair",
                &support::with_goal(&test_plan()),
            )
        })
        .unwrap();
        // The consultation and the selected strategy are separate records.
        // A later failure within the resumed planning allowance adds neither.
        let continuations = event_count(&s, &task, "AUTOMATIC_CONTINUATION");
        assert_eq!(continuations, 2);
        assert_eq!(
            event_count(&s, &task, "COORDINATOR_RECOVERY_STRATEGY_SELECTED"),
            1
        );
        review_case(&s, &task, "APPROVE");
        s.write(|db| {
            lifecycle::event_tx(db, &task, "USER_STEERING", json!({"text":"after the rung"}))?;
            completion::retain_check_tx(
                db,
                &task,
                &owner,
                "after-resume",
                &["cargo".into(), "test".into()],
                &CommandObservation {
                    complete: true,
                    exit_code: Some(1),
                    receipt_ref: "after-resume".into(),
                },
                &snapshot,
            )?;
            completion::record_verification_tx(db, &task, &["after-resume".into()], &snapshot)?;
            assert_eq!(domain::task_tx(db, &task)?.0, TaskState::Planning);
            Ok(())
        })
        .unwrap();
        assert_eq!(event_count(&s, &task, "AUTOMATIC_CONTINUATION"), continuations);
        assert_eq!(
            event_count(&s, &task, "COORDINATOR_RECOVERY_STRATEGY_SELECTED"),
            1
        );
    }
}

#[test]
fn owner_rework_fences_prior_cycle_failed_checks_but_not_current_ones() {
    let (_p, s, task, _) = start(true);
    let failed = |s: &Store| {
        s.write(|db| {
            lifecycle::event_tx(
                db,
                &task,
                "VERIFICATION_FAILED",
                json!({"commands":[["cargo","test"]]}),
            )?;
            Ok(())
        })
        .unwrap()
    };
    failed(&s);
    s.write(|db| {
        lifecycle::event_tx(db, &task, "TASK_REOPENED", json!({"origin":"owner_rework"}))?;
        Ok(())
    })
    .unwrap();
    let mut changed = test_plan();
    changed["verification"] = json!([["cargo", "check"]]);
    // The failure before the rework does not bind the first plan of the new cycle.
    s.write(|db| {
        plan::accept_tx(
            db,
            &task,
            "coordinator",
            "rework",
            &support::with_goal(&changed),
        )
    })
    .unwrap();
    // A failure of the current cycle still cannot be omitted.
    failed(&s);
    s.write(|db| {
        db.execute(
            "UPDATE runtime_tasks SET state='PLANNING' WHERE task_id=?",
            [&task],
        )?;
        Ok(())
    })
    .unwrap();
    let mut other = test_plan();
    other["verification"] = json!([["cargo", "fmt"]]);
    let kept = s
        .write(|db| {
            plan::accept_tx(
                db,
                &task,
                "coordinator",
                "repair",
                &support::with_goal(&other),
            )
        })
        .unwrap();
    assert_eq!(
        kept["verification_kept_by_runtime"][0]["argv"],
        json!(["cargo", "test"])
    );
}

// The coordinator may select a different order and repeat repair with changed
// guidance. The existing total attempt budget still ends an unproductive loop.
#[test]
fn coordinator_strategies_replace_the_fixed_ladder_without_removing_the_budget() {
    for enabled in [false, true] {
        let (_p, s, task, _) = start(enabled);
        exhaust_strategy_choices(&s, &task);
        assert_eq!(
            event_count(&s, &task, "COORDINATOR_RECOVERY_STRATEGY_SELECTED"),
            6
        );
        assert_eq!(
            event_count(&s, &task, "OWNER_ROUTING_QUESTION_REQUESTED"),
            1
        );
        assert_eq!(support::count(&s, "pending_questions"), 0);
        s.write(|db| {
            support::answer_delivery_input(db, &task)?;
            plan::accept_tx(
                db,
                &task,
                "coordinator",
                "after-owner-input",
                &support::with_goal(&test_plan()),
            )?;
            domain::stop_tx(db, &task, "worker_failed")?;
            assert_eq!(
                automatic::owed(db, &task)?.unwrap().evidence["strategy"],
                automatic::TECHNICAL_CONSULTATION
            );
            Ok(())
        })
        .unwrap();
    }
}

fn choose_strategy(
    db: &rusqlite::Transaction<'_>,
    task: &str,
    strategy: &str,
    reason: &str,
) -> CoreResult<()> {
    let event = record_strategy(db, task, strategy, reason)?;
    automatic::finish_consultation_tx(db, task, event, automatic::ConsultationDecision::Retry)
}

fn record_strategy(
    db: &rusqlite::Transaction<'_>,
    task: &str,
    strategy: &str,
    reason: &str,
) -> CoreResult<i64> {
    use cortex_core::channels::{self, Principal};
    let owed = automatic::owed(db, task)?.unwrap();
    let automatic::ConsultationAdmission::Run(admission) =
        automatic::admit_consultation_tx(db, task, owed.event)?
    else {
        panic!("no strategy admission")
    };
    let request = format!("stop:{}:{admission}", owed.event);
    let owner = db.query_row(
        "SELECT owner_ref,epoch FROM task_owners WHERE task_id=?",
        [task],
        |r| {
            Ok(OwnerEpoch {
                owner: r.get(0)?,
                epoch: r.get(1)?,
            })
        },
    )?;
    let channel = channels::issue_tx(
        db,
        task,
        &owner,
        Principal::TechnicalRecovery {
            request: &request,
            action: "retry",
        },
    )?;
    channels::bind_session_tx(db, &channel, "strategy-fixture")?;
    let identity = channels::authenticate(db, &channel.channel_id, channel.secret(), true)?;
    channels::record_technical_recovery_tx(
        db,
        &identity,
        &channel.channel_id,
        &json!({"decision":"retry","strategy":strategy,"reason":reason}),
    )?;
    channels::revoke_tx(db, &channel.channel_id)?;
    db.execute(
        "UPDATE delegation_provisioning SET status='terminated' WHERE channel_id=?",
        [&channel.channel_id],
    )?;
    Ok(owed.event)
}

#[test]
fn interrupted_strategy_choice_cannot_default_to_repair() {
    let (_p, store, task, _) = start(true);
    let event = store
        .write(|db| {
            domain::stop_tx(db, &task, "native_turn_degenerate")?;
            let event = record_strategy(
                db,
                &task,
                "consult",
                "Compare the conflicting parser diagnoses",
            )?;
            // Simulate an incomplete decision retained across a process restart.
            let changed = db.execute(
                "UPDATE runtime_events SET payload_json=json_remove(payload_json,'$.strategy')
                     WHERE task_id=? AND type='TECHNICAL_RECOVERY_DECISION'",
                [&task],
            )?;
            assert_eq!(changed, 1);
            Ok(event)
        })
        .unwrap();
    store
        .write(|db| {
            assert!(matches!(
                automatic::admit_consultation_tx(db, &task, event)?,
                automatic::ConsultationAdmission::Interrupted(_)
            ));
            automatic::finish_consultation_tx(
                db,
                &task,
                event,
                automatic::ConsultationDecision::Retry,
            )?;
            let pending = automatic::owed(db, &task)?.unwrap();
            assert_eq!(pending.event, event);
            assert_eq!(
                pending.evidence["technical_consultation"]["last_reason"],
                "consultation_decision_unconfirmed"
            );
            assert!(automatic::resume_tx(db, &task, event)?.is_none());
            Ok(())
        })
        .unwrap();
    assert_eq!(
        event_count(&store, &task, "COORDINATOR_RECOVERY_STRATEGY_SELECTED"),
        0
    );
}

fn resume_after_repair(db: &rusqlite::Transaction<'_>, task: &str, key: &str) -> CoreResult<()> {
    let owed = automatic::owed(db, task)?.unwrap();
    assert_eq!(owed.evidence["strategy"], "repair");
    automatic::resume_tx(db, task, owed.event)?.unwrap();
    plan::accept_tx(
        db,
        task,
        "coordinator",
        key,
        &support::with_goal(&test_plan()),
    )?;
    domain::stop_tx(db, task, "worker_failed")?;
    Ok(())
}

#[test]
fn recovery_keeps_changed_inputs_and_rejects_replayed_guidance() {
    let (_p, s, task, _) = start(true);
    s.write(|db| {
        domain::stop_tx(db, &task, "worker_failed")?;
        for (index, reason) in [
            "Use port 3001 and /src/Module at abcdef12",
            "Use port 4001 and /src/Module at abcdef12",
            "Use port 4001 and /src/module at abcdef12",
            "Use port 4001 and /src/module at abcdef13",
        ]
        .into_iter()
        .enumerate()
        {
            choose_strategy(db, &task, "repair", reason)?;
            let owed = automatic::owed(db, &task)?.unwrap();
            assert_eq!(owed.evidence["consultation_guidance"], reason);
            resume_after_repair(db, &task, &format!("choice-{index}"))?;
        }
        choose_strategy(
            db,
            &task,
            "repair",
            "  Use port  3001 and /src/Module at abcdef12\n",
        )?;
        let owed = automatic::owed(db, &task)?.unwrap();
        assert_eq!(owed.evidence["strategy"], automatic::TECHNICAL_CONSULTATION);
        assert_eq!(
            owed.evidence["technical_consultation"]["last_reason"],
            "consultation_same_approach"
        );
        Ok(())
    })
    .unwrap();
    assert_eq!(
        event_count(&s, &task, "COORDINATOR_RECOVERY_STRATEGY_SELECTED"),
        4
    );
}

#[test]
fn legacy_recovery_digests_use_the_retained_decision_to_distinguish_new_inputs() {
    use sha2::{Digest, Sha256};

    for implicit in [true, false] {
        let (_p, s, task, _) = start(false);
        s.write(|db| {
            domain::stop_tx(db, &task, "worker_failed")?;
            let original = "Read /src/first instead";
            choose_strategy(db, &task, "repair", original)?;
            // Recreate both historical encodings on an authenticated decision.
            let masked = lifecycle::loop_guard::normalize(original);
            let material = if implicit {
                db.execute(
                    "UPDATE runtime_events SET payload_json=json_remove(payload_json,'$.strategy')
                     WHERE task_id=? AND type='TECHNICAL_RECOVERY_DECISION'",
                    [&task],
                )?;
                masked
            } else {
                format!("repair|{masked}")
            };
            let digest = format!("{:x}", Sha256::digest(material.as_bytes()));
            db.execute(
                "UPDATE runtime_events SET payload_json=json_set(payload_json,'$.guidance_digest',?)
                 WHERE task_id=? AND type='AUTOMATIC_TECHNICAL_CONSULTATION_SETTLED'",
                (&digest, &task),
            )?;
            resume_after_repair(db, &task, "changed")?;
            choose_strategy(db, &task, "repair", "Read /src/second instead")?;
            resume_after_repair(db, &task, "replay")?;
            choose_strategy(db, &task, "repair", original)?;
            let owed = automatic::owed(db, &task)?.unwrap();
            assert_eq!(
                owed.evidence["technical_consultation"]["last_reason"],
                "consultation_same_approach"
            );
            Ok(())
        })
        .unwrap();
    }
}

fn exhaust_strategy_choices(s: &Store, task: &str) {
    for (n, (strategy, basis)) in [
        ("repair", "initial failure"),
        ("consult", "dependency evidence"),
        ("repair", "version hypothesis"),
        ("reassign", "scope decomposition"),
        ("repair", "cache isolation"),
        ("escalate_route", "protocol analysis"),
    ]
    .iter()
    .enumerate()
    {
        s.write(|db| {
            domain::stop_tx(db, task, "worker_failed")?;
            let pending = automatic::owed(db, task)?.unwrap();
            assert_eq!(pending.evidence["strategy"], automatic::TECHNICAL_CONSULTATION);
            assert_eq!(pending.evidence["strategy_owner"], "coordinator");
            assert_eq!(pending.evidence["switch_coordinator"], false);
            assert!(automatic::resume_tx(db, task, pending.event)?.is_none());
            if n < 2 {
                assert!(pending.evidence["available_recovery_strategies"]
                    .as_array()
                    .unwrap()
                    .contains(&json!("repair")));
                assert!(!automatic::escalated(db, task)?);
                let unsolicited: i64 = db.query_row(
                    "SELECT count(*) FROM runtime_events WHERE task_id=? AND type='AUTOMATIC_CONSULTATION_REQUESTED'",
                    [task],
                    |row| row.get(0),
                )?;
                assert_eq!(unsolicited, 0);
            }
            choose_strategy(db, task, strategy, basis)?;
            let owed = automatic::owed(db, task)?.unwrap();
            assert_eq!(owed.evidence["strategy"], *strategy);
            automatic::resume_tx(db, task, owed.event)?.unwrap();
            plan::accept_tx(
                db,
                task,
                "coordinator",
                &format!("choice-{n}"),
                &support::with_goal(&test_plan()),
            )?;
            Ok(())
        })
        .unwrap();
    }
    s.write(|db| {
        domain::stop_tx(db, task, "worker_failed")?;
        assert_eq!(domain::task_tx(db, task)?.0, TaskState::WaitingUser);
        Ok(())
    })
    .unwrap();
}

#[test]
fn an_answered_delivery_question_still_waits_for_live_workers() {
    let (_p, s, task, _) = start(true);
    exhaust_strategy_choices(&s, &task);
    s.write(|db| {
        support::answer_delivery_input(db,&task)?;
        assert_eq!(domain::task_tx(db, &task)?.0, TaskState::Planning);
        assert!(automatic::owed(db, &task)?.is_none());
        // A worker of the task is still live.
        db.execute("INSERT INTO capacity_reservations VALUES ('r','c',?,NULL,'a','worker','reserved','0','0',NULL)", [&task])?;
        Ok(())
    })
    .unwrap();
    let refused = s.write(|db| domain::native_continue_tx(db, &task));
    assert_eq!(
        refused.unwrap_err().code(),
        "lost_worker_termination_unconfirmed"
    );
    s.write(|db| {
        // The refusal is a non-mutating safety fence: the fresh coordinator
        // planning state remains, and the real reservation is still live.
        assert_eq!(domain::task_tx(db, &task)?.0, TaskState::Planning);
        assert!(!automatic::held(db, &task)?);
        let reservation: String = db.query_row(
            "SELECT state FROM capacity_reservations WHERE task_id=? AND reservation_id='r'",
            [&task],
            |r| r.get(0),
        )?;
        assert_eq!(reservation, "reserved");
        assert!(automatic::owed(db, &task)?.is_none());
        db.execute(
            "UPDATE capacity_reservations SET state='released' WHERE task_id=?",
            [&task],
        )?;
        domain::native_continue_tx(db, &task)?;
        assert!(automatic::owed(db, &task)?.is_none());
        Ok(())
    })
    .unwrap();
    assert_eq!(support::count(&s, "pending_questions"), 1);
    assert_eq!(event_count(&s, &task, "USER_ANSWER_RECEIVED"), 1);
}

#[test]
fn coordinator_budget_renews_on_new_evidence_and_input_without_counting_duplicates() {
    let (_p, store, task, _) = start(true);
    store
        .write(|db| {
            let record = |kind, payload| lifecycle::event_tx(db, &task, kind, payload);
            let turn = || record("NATIVE_COORDINATOR_CONTINUED", json!({"state":"PLANNING"}));
            let turns = || automatic::coordinator_continuations(db, &task);
            let check = |receipt: &str, digest: &str| {
                record("VERIFICATION_FAILED", json!({"observed_checkout_digest":digest,
                    "checks":[{"argv":["cargo","test"],"exit_code":1,"complete":true,
                        "receipt_ref":receipt}]}))
            };
            check("receipt-one", "checkout-one")?;
            turn()?;
            check("receipt-duplicate", "checkout-one")?;
            record("REPLAN_REQUEST_ACCEPTED", json!({"proposal":{"reason":"Repeat"}}))?;
            assert_eq!(turns()?, 1);
            check("receipt-two", "checkout-two")?;
            assert_eq!(turns()?, 0);

            let settings =
                |mode| record("NATIVE_TASK_SETTINGS", json!({"settings":{"mode":mode}}));
            settings("development")?;
            turn()?;
            settings("development")?;
            assert_eq!(turns()?, 1);
            settings("guarded")?;
            assert_eq!(turns()?, 0);

            turn()?;
            let report = |assignment: &str| record("WORKER_COMPLETED", json!({
                "assignment_ref":assignment,"result":{"report_digest":"retained-file-digest"}
            }));
            report("first-assignment")?;
            assert_eq!(turns()?, 0);
            for _ in 0..3 {
                turn()?;
            }
            report("replacement-assignment")?;
            assert_eq!(turns()?, 3);
            let owner = db.query_row(
                "SELECT owner_ref,epoch FROM task_owners WHERE task_id=?",
                [&task],
                |row| Ok(OwnerEpoch { owner:row.get(0)?, epoch:row.get(1)? }),
            )?;
            assert!(matches!(
                lifecycle::driver_step::prepare_continuation_tx(
                    db, &task, &owner, (TaskState::Planning, 0), None,
                )?,
                lifecycle::driver_step::Continuation::Stop
            ));
            assert_eq!(domain::task_tx(db, &task)?.0, TaskState::Recovering);
            let progress = &automatic::owed(db, &task)?.unwrap().evidence["coordinator_progress"];
            assert_eq!(progress["continuations"], 3);
            assert_eq!(progress["boundaries"].as_array().unwrap().len(), 3);

            record("USER_STEERING", json!({"text":"Use the corrected acceptance example."}))?;
            assert_eq!(turns()?, 0);
            Ok(())
        })
        .unwrap();
}

#[test]
fn a_silent_coordinator_chooses_recovery_before_bounded_technical_diagnosis() {
    let (_p, s, task, _) = start(true);
    for (n, strategy) in [(1i64, "reassign"), (2, "repair")] {
        s.write(|db| {
            domain::stop_tx(db, &task, "coordinator_no_progress_limit")?;
            let owed = automatic::owed(db, &task)?.unwrap();
            assert_eq!(owed.evidence["strategy"], automatic::TECHNICAL_CONSULTATION);
            assert_eq!(owed.evidence["strategy_owner"], "coordinator");
            assert_eq!(owed.evidence["switch_coordinator"], false);
            assert!(automatic::resume_tx(db, &task, owed.event)?.is_none());
            choose_strategy(
                db,
                &task,
                strategy,
                &format!("Split the remaining parser work around missing input {n}"),
            )?;
            let owed = automatic::owed(db, &task)?.unwrap();
            assert_eq!(owed.evidence["strategy"], strategy, "sighting {n}");
            assert_eq!(owed.evidence["switch_coordinator"], false);
            automatic::resume_tx(db, &task, owed.event)?.unwrap();
            plan::accept_tx(
                db,
                &task,
                "coordinator",
                &format!("plan-{n}"),
                &support::with_goal(&test_plan()),
            )?;
            Ok(())
        })
        .unwrap();
    }
    s.write(|db| {
        assert_eq!(
            domain::stop_tx(db, &task, "coordinator_no_progress_limit")?,
            TaskState::Recovering
        );
        assert_eq!(
            support::coordinator_repairs_recovery(db, &task)?,
            TaskState::Recovering
        );
        let owed = automatic::owed(db, &task)?.unwrap();
        assert_eq!(owed.evidence["strategy"], "repair");
        automatic::resume_tx(db, &task, owed.event)?.unwrap();
        plan::accept_tx(
            db,
            &task,
            "coordinator",
            "after-technical-repair",
            &support::with_goal(&test_plan()),
        )?;
        assert_eq!(domain::task_tx(db, &task)?.0, TaskState::PlanReady);
        Ok(())
    })
    .unwrap();
    assert_eq!(support::count(&s, "pending_questions"), 0);
    assert_eq!(event_count(&s, &task, "USER_QUESTION_REQUESTED"), 0);
    assert_eq!(event_count(&s, &task, "TASK_PAUSED_BY_RUNTIME"), 0);
}

#[test]
fn a_degenerate_turn_requires_a_changed_strategy_before_any_switch() {
    let (_p, s, task, _) = start(true);
    s.write(|db| {
        domain::stop_tx(db, &task, "native_turn_degenerate")?;
        let owed = automatic::owed(db, &task)?.unwrap();
        assert_eq!(owed.evidence["strategy"], automatic::TECHNICAL_CONSULTATION);
        assert_eq!(owed.evidence["strategy_owner"], "coordinator");
        assert_eq!(owed.evidence["switch_coordinator"], false);
        assert!(!owed.evidence["available_recovery_strategies"]
            .as_array()
            .unwrap()
            .contains(&json!("repair")));
        assert!(!automatic::escalated(db, &task)?);
        choose_strategy(
            db,
            &task,
            "escalate_route",
            "Use a different qualified worker route for the stalled parser analysis",
        )?;
        let owed = automatic::owed(db, &task)?.unwrap();
        assert_eq!(owed.evidence["strategy"], "escalate_route");
        assert_eq!(owed.evidence["switch_coordinator"], false);
        assert!(automatic::escalated(db, &task)?);
        automatic::resume_tx(db, &task, owed.event)?.unwrap();
        plan::accept_tx(
            db,
            &task,
            "coordinator",
            "after-degenerate",
            &support::with_goal(&test_plan()),
        )?;
        domain::stop_tx(db, &task, "native_turn_degenerate")?;
        let owed = automatic::owed(db, &task)?.unwrap();
        assert_eq!(owed.evidence["count"], 2);
        assert_eq!(owed.evidence["switch_coordinator"], false);
        choose_strategy(
            db,
            &task,
            "reassign",
            "Separate parser validation from grammar construction and change ownership",
        )?;
        assert_eq!(
            automatic::owed(db, &task)?.unwrap().evidence["switch_coordinator"],
            false
        );
        Ok(())
    })
    .unwrap();
    assert_eq!(event_count(&s, &task, "AUTOMATIC_PAUSED"), 0);
    assert_eq!(support::count(&s, "pending_questions"), 0);
}

/// A pause an earlier version recorded for the owner is resumed by the runtime itself.
#[test]
fn a_retired_owner_pause_is_owed_without_selecting_a_strategy() {
    for kind in ["continuation_cap", "owner_blocker", "outcome_unknown"] {
        let (_p, s, task, _) = start(true);
        s.write(|db| {
            lifecycle::event_tx(
                db,
                &task,
                "AUTOMATIC_PAUSED",
                json!({"pause_kind":kind,"reason":"native_turn_degenerate","revision":0}),
            )?;
            db.execute(
                "UPDATE runtime_tasks SET state='RECOVERING',blocker='automatic_continuation_paused' WHERE task_id=?",
                [&task],
            )?;
            let owed = automatic::owed(db, &task)?.unwrap();
            assert!(!owed.external, "{kind}");
            assert_eq!(owed.evidence["strategy"], "resume_current");
            assert!(automatic::resume_tx(db, &task, owed.event)?.is_some());
            assert_eq!(domain::task_tx(db, &task)?.0, TaskState::Planning);
            Ok(())
        })
        .unwrap();
    }
}

#[test]
fn a_real_work_question_is_kept_and_replans_change_approach_without_a_limit() {
    let (p, s, task, _) = start(true);
    s.write(|db| {
        let question = json!({"question":"Which input format should be supported?",
            "recommended":1,"options":["JSON","YAML"]});
        lifecycle::skill_proposals::request(db, &p.0, &task, "coordinator", "work", &question)?;
        assert_eq!(
            domain::stop_tx(db, &task, "coordinator_no_progress_limit")?,
            TaskState::WaitingUser
        );
        assert!(automatic::owed(db, &task)?.is_none());
        Ok(())
    })
    .unwrap();
    assert_eq!(support::count(&s, "pending_questions"), 1);
    assert_eq!(event_count(&s, &task, "USER_QUESTION_REQUESTED"), 1);
    assert_eq!(event_count(&s, &task, "AUTOMATIC_CONTINUATION"), 0);

    for enabled in [false, true] {
        let (_p, s, task, _) = start(enabled);
        s.write(|db| {
            for i in 0..3 {
                let result = domain::propose_replan_tx(
                    db,
                    &task,
                    "coordinator",
                    &format!("replan-{i}"),
                    "replan_request",
                    &json!({"reason":"Revise the plan"}),
                )?;
                assert_eq!(result["decision"], "replan");
                domain::settle_recovery_tx(db, &task, TaskState::Planning)?;
            }
            // The fourth ordinary replan is accepted without adding consultation.
            let result = domain::propose_replan_tx(
                db,
                &task,
                "coordinator",
                "fourth",
                "replan_request",
                &json!({"reason":"Further repair"}),
            )?;
            assert_eq!(result["accepted"], true);
            assert_eq!(result["decision"], "replan");
            assert!(result["strategy"].is_null());
            domain::settle_recovery_tx(db, &task, TaskState::Planning)?;
            let accepted = plan::accept_tx(
                db,
                &task,
                "coordinator",
                "consulted",
                &support::with_goal(&test_plan()),
            )?;
            assert_eq!(accepted["state"], "PLAN_READY");
            Ok(())
        })
        .unwrap();
        assert_eq!(event_count(&s, &task, "CONSULTATION_REQUIRED"), 0);
        assert_eq!(event_count(&s, &task, "AUTOMATIC_CONTINUATION"), 0);
        assert_eq!(support::count(&s, "pending_questions"), 0);
    }
}

#[test]
fn recovery_settles_only_the_original_channel_receipt() {
    let (_p, store, task, _) = start(true);
    store.write(|db| {
        let completed = json!({"complete":true,"path":"a","reply":{"written":true}}).to_string();
        for (actor, raw) in [
            ("first", completed.clone()),
            ("second", json!({"complete":false,"path":"b"}).to_string()),
            ("third", json!({"complete":false,"path":"c"}).to_string()),
        ] {
            db.execute(
                "INSERT INTO runtime_requests VALUES (?,'same',?,'outside_write','digest',?)",
                (&task, actor, raw),
            )?;
        }
        let effects = automatic::settle_unknown_effects_tx(db, &task)?;
        assert_eq!(effects.len(), 2);
        assert_eq!(effects[0]["actor"], "second");
        assert_eq!(effects[1]["actor"], "third");
        let receipt = |actor: &str| {
            db.query_row(
                "SELECT result_json FROM runtime_requests WHERE task_id=? AND actor=? AND request_key='same'",
                (&task, actor),
                |row| row.get::<_, String>(0),
            )
        };
        assert_eq!(receipt("first")?, completed);
        for (actor, path) in [("second", "b"), ("third", "c")] {
            let saved: Value = serde_json::from_str(&receipt(actor)?)?;
            assert_eq!(saved["path"], path);
            assert_eq!(saved["complete"], false);
            assert_eq!(saved["settled"], true);
            assert_eq!(saved["outcome"], "unknown");
        }
        assert!(automatic::settle_unknown_effects_tx(db, &task)?.is_empty());
        Ok(())
    }).unwrap();
    assert_eq!(
        event_count(&store, &task, "RUNTIME_UNCERTAINTY_RECORDED"),
        1
    );
}

#[test]
fn recovery_accepts_only_corroborated_monitor_failures_before_command_launch() {
    let (_p, store, task, _) = start(true);
    store.write(|db| {
        let mut receipt = json!({"complete":false,"settled":true,"failure":"command_not_started",
            "outcome":"not_started","launched":false,"exit_code":null,"output_complete":false,
            "settlement_evidence":"outside_command_monitor","cause":"outside_command_io_failed"});
        receipt["reply"] = json!({"isError":false,"structuredContent":receipt.clone()});
        let raw = receipt.to_string();
        db.execute("INSERT INTO runtime_requests VALUES (?,'monitor','worker','outside_command','digest',?)",
            (&task, &raw))?;
        assert!(!automatic::has_unsettled_execution_effects(db, &task)?);
        automatic::require_settled_execution(db, &task)?;
        assert!(automatic::settle_unknown_effects_tx(db, &task)?.is_empty());
        assert_eq!(db.query_row("SELECT result_json FROM runtime_requests WHERE task_id=? AND request_key='monitor'",
            [&task], |row| row.get::<_, String>(0))?, raw);
        receipt["reply"]["structuredContent"]["launched"] = json!(true);
        db.execute("UPDATE runtime_requests SET result_json=? WHERE task_id=? AND request_key='monitor'",
            (receipt.to_string(), &task))?;
        assert!(automatic::has_unsettled_execution_effects(db, &task)?);
        assert_eq!(automatic::settle_unknown_effects_tx(db, &task).unwrap_err().code(),
            "native_command_outcome_pending");
        Ok(())
    }).unwrap();
}

#[test]
fn recovery_scans_past_known_receipts_and_command_only_pages() {
    let (_p, store, task, _) = start(true);
    store.write(|db| {
        let add = |key: &str, operation: &str, receipt: Value| {
            db.execute(
                "INSERT INTO runtime_requests VALUES (?,?,'worker',?,'digest',?)",
                (&task, key, operation, receipt.to_string()),
            )
        };
        for i in 0..32 {
            add(&format!("known-{i}"), "command_run",
                json!({"settled":true,"outcome":"unknown","exit_code":0}))?;
        }
        let gone = json!({"settled":true,"complete":false,"outcome":"unknown",
            "settlement_evidence":"previous_boot"});
        for i in 0..35 {
            add(&format!("gone-{i}"), "command_run", gone.clone())?;
        }
        // Gone processes no longer occupy the checkout. Their effects are
        // still uncertain, and cannot be silently retried.
        automatic::require_settled_execution(db, &task)?;
        assert!(!automatic::has_unsettled_execution_effects(db, &task)?);
        assert_eq!(automatic::unknown_effects(db, &task)?.len(), 32);
        add("live", "outside_command", json!({"complete":true,"tool_call_ref":"command",
            "reply":{"isError":false,"structuredContent":{"tool_call_ref":"command","settled":false}}}))?;
        assert!(automatic::has_unsettled_execution_effects(db, &task)?);
        add("write", "project_edit", json!({"path":"later"}))?;
        assert_eq!(automatic::settle_unknown_effects_tx(db, &task).unwrap_err().code(),
            "native_command_outcome_pending");
        let read = |key: &str| db.query_row(
            "SELECT result_json FROM runtime_requests WHERE task_id=? AND actor='worker' AND request_key=?",
            (&task, key), |row| row.get::<_, String>(0));
        assert_eq!(read("write")?, json!({"path":"later"}).to_string());
        db.execute("UPDATE runtime_requests SET result_json=? WHERE task_id=? AND request_key='live'",
            (json!({"complete":true,"exit_code":0}).to_string(), &task))?;
        let effects = automatic::settle_unknown_effects_tx(db, &task)?;
        assert_eq!(effects.len(), 36);
        assert_eq!(effects[35]["request"], "write");
        assert_eq!(serde_json::from_str::<Value>(&read("write")?)?["settled_by"], "runtime_reverify");
        assert!(!automatic::has_unsettled_execution_effects(db, &task)?);
        for i in 0..35 {
            assert_eq!(read(&format!("gone-{i}"))?, gone.to_string());
        }
        Ok(())
    }).unwrap();
    assert_eq!(
        event_count(&store, &task, "RUNTIME_UNCERTAINTY_RECORDED"),
        2
    );
}

#[test]
fn recovery_checks_commands_beyond_the_first_page_before_settling_any_effect() {
    let (_p, store, task, _) = start(true);
    store.write(|db| {
        for n in 0..65 {
            db.execute(
                "INSERT INTO runtime_requests VALUES (?,?,'worker','project_edit','digest','{}')",
                (&task, format!("edit-{n}")),
            )?;
        }
        db.execute(
            "INSERT INTO runtime_requests VALUES (?,'last','worker','command_run','digest','{}')",
            [&task],
        )?;
        assert_eq!(automatic::unknown_effects(db, &task)?.len(), 32);
        // The boot caller handles this refusal inside its transaction.
        assert_eq!(
            automatic::settle_unknown_effects_tx(db, &task).unwrap_err().code(),
            "native_command_outcome_pending"
        );
        let settled: i64 = db.query_row(
            "SELECT count(*) FROM runtime_requests WHERE task_id=? AND json_extract(result_json,'$.settled')=1",
            [&task],
            |r| r.get(0),
        )?;
        assert_eq!(settled, 0);
        db.execute(
            "UPDATE runtime_requests SET result_json=json_object('complete',1,'exit_code',0)
             WHERE task_id=? AND actor='worker' AND request_key='last'",
            [&task],
        )?;
        let effects = automatic::settle_unknown_effects_tx(db, &task)?;
        assert_eq!(effects.len(), 65);
        assert_eq!(effects[64]["request"], "edit-64");
        assert!(automatic::unknown_effects(db, &task)?.is_empty());
        Ok(())
    }).unwrap();
    assert_eq!(
        event_count(&store, &task, "RUNTIME_UNCERTAINTY_RECORDED"),
        3
    );
}

/// An effect whose outcome is unknown never parks the task for the owner. A write of
/// a session that is gone is settled for re-verification and recorded in the
/// coordinator's context; a command that may still run waits for the host's process
/// evidence (the runtime's own wait). Nothing is replayed.
#[test]
fn an_unknown_effect_continues_with_recorded_uncertainty_and_no_owner_hold() {
    for enabled in [false, true] {
        let (_p, s, task, _) = start(enabled);
        s.write(|db| {
            db.execute(
                "INSERT INTO runtime_requests VALUES (?,'write','channel','project_write','-',?)",
                (
                    &task,
                    json!({"complete":false,"settled":true,"outcome":"unknown","path":"src/lib.rs"}).to_string(),
                ),
            )?;
            domain::stop_tx(db, &task, "lost_worker_action_outcome_unknown")?;
            Ok(())
        })
        .unwrap();
        let owed = s.read(|db| automatic::owed(db, &task)).unwrap().unwrap();
        assert_eq!(owed.evidence["uncertain"], true);
        assert_eq!(owed.evidence["unknown_effects"][0]["path"], "src/lib.rs");
        let evidence = s
            .write(|db| automatic::resume_tx(db, &task, owed.event))
            .unwrap()
            .unwrap();
        assert_eq!(evidence["uncertainty"][0]["operation"], "project_write");
        assert_eq!(event_count(&s, &task, "RUNTIME_UNCERTAINTY_RECORDED"), 1);
        let receipt: Value = s
            .read(|db| {
                Ok(serde_json::from_str(&db.query_row(
                    "SELECT result_json FROM runtime_requests WHERE task_id=? AND request_key='write'",
                    [&task],
                    |r| r.get::<_, String>(0),
                )?)?)
            })
            .unwrap();
        assert_eq!(receipt["settled"], true);
        assert_eq!(receipt["outcome"], "unknown");
        assert_eq!(receipt["settled_by"], "runtime_reverify");
        assert_eq!(event_count(&s, &task, "AUTOMATIC_PAUSED"), 0);
        assert_eq!(support::count(&s, "pending_questions"), 0);
        assert_eq!(
            s.read(|db| Ok(db.query_row(
                "SELECT state FROM runtime_tasks WHERE task_id=?",
                [&task],
                |r| r.get::<_, String>(0)
            )?))
            .unwrap(),
            "PLANNING"
        );

        // A command receipt that may still run: the continuation stays owed while the
        // host settles it; it is never paused for the owner.
        let (_p, s, task, _) = start(enabled);
        s.write(|db| {
            db.execute(
                "INSERT INTO runtime_requests VALUES (?,'command','channel','command_run','-',?)",
                (&task, json!({"complete":false,"settled":false}).to_string()),
            )?;
            assert!(automatic::continue_unsettled_tx(
                db,
                &task,
                "native_outside_outcome_unknown"
            )?);
            Ok(())
        })
        .unwrap();
        let owed = s.read(|db| automatic::owed(db, &task)).unwrap().unwrap();
        assert_eq!(
            s.write(|db| automatic::resume_tx(db, &task, owed.event))
                .unwrap_err()
                .code(),
            "native_command_outcome_pending"
        );
        assert!(s.read(|db| automatic::owed(db, &task)).unwrap().is_some());
        s.write(|db| {
            db.execute(
                "UPDATE runtime_requests SET result_json=? WHERE task_id=? AND request_key='command'",
                (json!({"settled":true,"outcome":"unknown","exit_code":1}).to_string(), &task),
            )?;
            assert!(automatic::resume_tx(db, &task, owed.event)?.is_some());
            Ok(())
        })
        .unwrap();
        assert_eq!(event_count(&s, &task, "AUTOMATIC_PAUSED"), 0);
        assert_eq!(event_count(&s, &task, "AUTOMATIC_RESUMED"), 1);
    }
}

#[test]
fn a_technical_stop_waits_for_an_independent_worker_and_keeps_its_result() {
    let (_p, store, task, _) = start(true);
    store.write(|db| {
        db.execute(
            "UPDATE runtime_tasks SET state='EXECUTING',revision=1,plan_json=? WHERE task_id=?",
            (test_plan().to_string(), &task),
        )?;
        db.execute(
            "INSERT INTO runtime_nodes VALUES
                (?,1,'work','worker-general','Blocked work','[]','[]','execution','failed','blocked',NULL),
                (?,1,'peer','worker-general','Independent result','[]','[]','execution','running','peer-assignment',NULL),
                (?,1,'pending','worker-general','Other work','[]','[]','execution','pending',NULL,NULL)",
            (&task, &task, &task),
        )?;
        db.execute(
            "INSERT INTO capacity_reservations VALUES ('peer-reservation','connection',?,NULL,'peer-assignment','worker','reserved','0','0',NULL)",
            [&task],
        )?;
        let node_state = |node| db.query_row(
            "SELECT status FROM runtime_nodes WHERE task_id=? AND node_id=?",
            (&task, node),
            |row| row.get::<_, String>(0),
        );
        for _ in 0..2 {
            assert_eq!(domain::stop_tx(db, &task, "worker_failed")?, TaskState::Executing);
            assert!(automatic::deferred_technical_stop(db, &task)?);
            assert!(!automatic::resume_deferred_stop_tx(db, &task)?);
            assert!(automatic::owed(db, &task)?.is_none());
            assert_eq!(node_state("peer")?, "running");
        }
        db.execute("UPDATE runtime_nodes SET status='completed',result_json='{}' WHERE task_id=? AND node_id='peer'", [&task])?;
        db.execute("UPDATE capacity_reservations SET state='released' WHERE task_id=? AND reservation_id='peer-reservation'", [&task])?;
        assert!(automatic::resume_deferred_stop_tx(db, &task)?);
        assert!(!automatic::resume_deferred_stop_tx(db, &task)?);
        assert_eq!(node_state("peer")?, "completed");
        assert_eq!(node_state("pending")?, "pending");
        let pending = automatic::owed(db, &task)?.unwrap();
        assert_eq!(pending.evidence["reason"], "worker_failed");
        assert_eq!(pending.evidence["strategy_owner"], "coordinator");
        assert!(automatic::resume_tx(db, &task, pending.event)?.is_none());
        Ok(())
    }).unwrap();
    assert_eq!(event_count(&store, &task, "TECHNICAL_STOP_DEFERRED"), 1);
    assert_eq!(event_count(&store, &task, "LIVE_ASSIGNMENTS_CANCELLED"), 0);
    assert_eq!(event_count(&store, &task, "COORDINATOR_RECOVERY_STRATEGY_SELECTED"), 0);
}

#[test]
fn worker_retry_limit_recovers_past_terminated_command_delivery() {
    let (_project, store, task, _) = start(true);
    store.write(|db| {
        db.execute(
            "UPDATE runtime_tasks SET state='EXECUTING',revision=1,plan_json=? WHERE task_id=?",
            (test_plan().to_string(), &task),
        )?;
        db.execute(
            "INSERT INTO runtime_nodes VALUES
                (?,1,'work','worker-general','Run checks','[]','[]','execution','running','assignment',NULL),
                (?,1,'done','worker-general','Completed work','[]','[]','execution','completed','done-assignment','{}')",
            (&task, &task),
        )?;
        db.execute(
            "INSERT INTO trusted_channels
                (channel_id,secret_hash,task_id,principal_thread_id,role,assignment_id,attempt_id,owner_epoch,issued_at,revoked_at)
             VALUES ('channel','hash',?,'thread','worker','assignment','attempt',1,'now','now')",
            [&task],
        )?;
        db.execute(
            "INSERT INTO delegation_provisioning
                (idempotency_key,task_id,attempt_id,role_id,step,status,channel_id,engine_session_ref,owner_epoch,created_at,updated_at)
             VALUES ('assignment',?,'attempt','worker-general','ready','ambiguous','channel','session',1,'now','now')",
            [&task],
        )?;
        let mut wait = json!({"task_id":task,"wait_id":"wait","kind":"command","status":"open",
            "node_id":"work","revision":1,"assignment_ref":"assignment","attempt_id":"attempt",
            "channel_id":"channel","engine_session_ref":"session","owner_epoch":1,
            "tool_call_ref":"native-command:pending","operation":"outside_command"});
        lifecycle::waits::change_tx(db, &mut wait)?;
        assert_eq!(domain::stop_tx(db, &task, "worker_retry_limit")?, TaskState::Executing);
        assert!(automatic::retry_limit_waiting(db, &task)?);
        assert_eq!(lifecycle::waits::projection_tx(db, &task)?[0]["status"], "open");

        db.execute("UPDATE delegation_provisioning SET status='terminated' WHERE task_id=?", [&task])?;
        let pending = json!({"complete":false,"tool_call_ref":"native-command:pending"}).to_string();
        db.execute(
            "INSERT INTO runtime_requests VALUES (?,'cmd','channel','outside_command','-',?)",
            (&task, &pending),
        )?;
        assert_eq!(domain::stop_tx(db, &task, "worker_retry_limit")?, TaskState::Recovering);
        assert!(!automatic::retry_limit_waiting(db, &task)?);
        assert_eq!(lifecycle::waits::projection_tx(db, &task)?[0]["status"], "orphaned");
        let owed = automatic::owed(db, &task)?.unwrap();
        assert!(automatic::resume_tx(db, &task, owed.event)?.is_none());
        assert!(matches!(
            automatic::admit_consultation_tx(db, &task, owed.event)?,
            automatic::ConsultationAdmission::Waiting
        ));
        assert_eq!(db.query_row(
            "SELECT result_json FROM runtime_requests WHERE task_id=? AND request_key='cmd'",
            [&task], |row| row.get::<_, String>(0))?, pending);
        assert_eq!(db.query_row(
            "SELECT status FROM runtime_nodes WHERE task_id=? AND node_id='done'",
            [&task], |row| row.get::<_, String>(0))?, "completed");
        Ok(())
    }).unwrap();
}

#[test]
fn a_settled_exit_continues_a_task_that_the_exit_held() {
    // Held only for an unconfirmed exit: continued once the host settled it.
    for enabled in [false, true] {
        let (_p, s, task, _) = start(enabled);
        s.write(|db| {
            db.execute(
                "UPDATE runtime_tasks SET state='RECOVERING',blocker='native_shutdown_unconfirmed' WHERE task_id=?",
                [&task],
            )?;
            assert!(automatic::owed(db, &task)?.is_none());
            assert!(automatic::exit_settled_tx(db, &task)?);
            Ok(())
        })
        .unwrap();
        let owed = s.read(|db| automatic::owed(db, &task)).unwrap().unwrap();
        assert_eq!(owed.evidence["reason"], "native_process_exit_settled");
    }
    // A process still unsettled: nothing changes until the host settles it.
    let (_p, s, task, _) = start(true);
    s.write(|db| {
        db.execute("INSERT INTO capacity_reservations VALUES ('r','c',?,NULL,'a','worker','ambiguous','0','0',NULL)", [&task])?;
        db.execute(
            "UPDATE runtime_tasks SET state='RECOVERING',blocker='native_shutdown_unconfirmed' WHERE task_id=?",
            [&task],
        )?;
        assert!(!automatic::exit_settled_tx(db, &task)?);
        Ok(())
    })
    .unwrap();
    assert_eq!(event_count(&s, &task, "AUTOMATIC_CONTINUATION"), 0);
    // A stop for an unconfirmed exit is itself a continuation that waits for the
    // process evidence, never an owner pause.
    let (_p, s, task, _) = start(true);
    s.write(|db| {
        db.execute("INSERT INTO capacity_reservations VALUES ('r','c',?,NULL,'a','worker','ambiguous','0','0',NULL)", [&task])?;
        domain::stop_tx(db, &task, "native_shutdown_unconfirmed")?;
        let owed = automatic::owed(db, &task)?.unwrap();
        assert_eq!(owed.evidence["uncertain"], true);
        assert_eq!(
            automatic::resume_tx(db, &task, owed.event).unwrap_err().code(),
            "lost_worker_termination_unconfirmed"
        );
        Ok(())
    })
    .unwrap();
    assert_eq!(event_count(&s, &task, "AUTOMATIC_PAUSED"), 0);
}

#[test]
fn automatic_policy_durable_external_hold_projects_and_resumes_exactly_once() {
    let (p, s, task, start) = start(true);
    assert_eq!(
        s.write(|db| domain::stop_tx(db, &task, "engine_quota_exhausted"))
            .unwrap(),
        TaskState::Recovering
    );
    let owed = s.read(|db| automatic::owed(db, &task)).unwrap().unwrap();
    assert!(owed.external);
    drop(s);
    let s = p.open();
    let reader = ProjectionReader::new(
        Store::open(p.key(), OpenMode::LiveReadOnly).unwrap(),
        "p".into(),
        "owner".into(),
    )
    .unwrap();
    let task_id = start["target"].as_str().unwrap().to_owned();
    let reply = reader
        .query(CoreQuery::TaskGet(Target {
            id: task_id.clone(),
        }))
        .unwrap();
    let workspace_protocol::read::QueryReply::Task(row) = reply.data else {
        panic!("task missing")
    };
    assert_eq!(row.phase, "paused");
    let wire = serde_json::to_value(&row).unwrap();
    workspace_protocol::validate("Task", &wire).unwrap();
    assert_eq!(
        wire["automaticContinuation"]["pause"]["reason"],
        "engine_quota_exhausted"
    );
    s.write(|db| {
        assert!(automatic::resume_tx(db, &task, owed.event + 1)?.is_none());
        assert!(automatic::resume_tx(db, &task, owed.event)?.is_some());
        assert!(automatic::resume_tx(db, &task, owed.event)?.is_none());
        assert_eq!(domain::task_tx(db, &task)?.0, TaskState::Planning);
        Ok(())
    })
    .unwrap();
    assert_eq!(event_count(&s, &task, "AUTOMATIC_RESUMED"), 1);
    assert_eq!(event_count(&s, &task, "AUTOMATIC_CONTINUATION"), 0);
    assert_eq!(support::count(&s, "pending_questions"), 0);
}

/// A fix and review round continues only on real progress. Two consecutive
/// reviews of one revision with the same findings, or with unchanged files, stop
/// once as a continuation on the next rung of the strategy ladder (every task),
/// instead of a third round. Changed files with different findings continue.
#[test]
fn identical_findings_or_unchanged_files_stop_the_fix_review_ping_pong() {
    let finding =
        |fix: &str| json!([{"node":"work","files":["src/lib.rs"],"cross_cutting":false,"fix":fix}]);
    for (case, second_digest, second_fix) in [
        ("repeated_findings", "b", "Handle  the EMPTY input."),
        ("unchanged_files", "a", "Also validate the length."),
        ("unconfirmed_repair", "a", "Also validate the length."),
        ("late_repair_completion", "a", "Also validate the length."),
        ("progress", "b", "Also validate the length."),
    ] {
        for enabled in [false, true] {
            let (_p, s, task, _) = start(enabled);
            s.write(|db| {
                db.execute("UPDATE runtime_tasks SET state='REVIEWING',revision=1,review_cycle=1,plan_json=? WHERE task_id=?",
                    (test_plan().to_string(), &task))?;
                db.execute("INSERT INTO runtime_nodes VALUES (?,1,'work','worker-backend-dev','Work','[]','[\"src\"]','execution','completed','w1','{}')", [&task])?;
                let first = json!({"verdict":"REQUEST_CHANGES","report_ref":"r1","project_digest":"a".repeat(64),
                    "findings":finding("Handle the empty input.")});
                db.execute("INSERT INTO runtime_nodes VALUES (?,1,'_review_1','worker-code-reviewer','Review','[\"work\"]','[\"**\"]','review','completed','rv1',?)",
                    (&task, first.to_string()))?;
                review::advance_tx(db, &task)?;
                support::authorize_review_repair(db, &task)?;
                assert_eq!(domain::task_tx(db, &task)?.0, TaskState::Executing);
                // The fix ran; the second review of the same revision comes back.
                db.execute("UPDATE runtime_nodes SET status='completed',assignment_ref='fix1',result_json='{}' WHERE task_id=? AND node_id='_fix_1_work'", [&task])?;
                if case != "unconfirmed_repair" {
                    lifecycle::event_tx(db, &task, "ASSIGNMENT_CREATED",
                        json!({"revision":1,"node":"_fix_1_work","assignment_ref":"fix1"}))?;
                    if case != "late_repair_completion" {
                        lifecycle::event_tx(db, &task, "WORKER_COMPLETED",
                            json!({"assignment_ref":"fix1","attempt_id":"fix-attempt","result":{}}))?;
                    }
                }
                lifecycle::event_tx(db, &task, "REVIEW_STARTED",
                    json!({"revision":1,"node":"_review_2","assignment_ref":"rv2"}))?;
                if case == "late_repair_completion" {
                    lifecycle::event_tx(db, &task, "WORKER_COMPLETED",
                        json!({"assignment_ref":"fix1","attempt_id":"fix-attempt","result":{}}))?;
                }
                db.execute("UPDATE runtime_tasks SET state='REVIEWING',review_cycle=2 WHERE task_id=?", [&task])?;
                let second = json!({"verdict":"REQUEST_CHANGES","report_ref":"r2","project_digest":second_digest.repeat(64),
                    "findings":finding(second_fix)});
                db.execute("INSERT INTO runtime_nodes VALUES (?,1,'_review_2','worker-code-reviewer','Review','[\"_fix_1_work\"]','[\"**\"]','review','completed','rv2',?)",
                    (&task, second.to_string()))?;
                review::advance_tx(db, &task)?;
                if matches!(case, "progress" | "unconfirmed_repair" | "late_repair_completion") {
                    support::authorize_review_repair(db, &task)?;
                }
                Ok(())
            })
            .unwrap();
            let fixes: i64 = s.read(|db| Ok(db.query_row(
                "SELECT count(*) FROM runtime_nodes WHERE task_id=? AND node_id='_fix_2_work'", [&task], |r| r.get(0))?)).unwrap();
            let reason: Option<String> = s.read(|db| Ok(db.query_row(
                "SELECT json_extract(payload_json,'$.reason') FROM runtime_events WHERE task_id=? AND type='REVIEW_NO_PROGRESS'",
                [&task], |r| r.get(0)).ok())).unwrap();
            if matches!(
                case,
                "progress" | "unconfirmed_repair" | "late_repair_completion"
            ) {
                assert_eq!((fixes, reason), (1, None), "{case} {enabled}");
                continue;
            }
            assert_eq!(fixes, 0, "{case} {enabled}");
            assert_eq!(reason.as_deref(), Some(case), "{enabled}");
            // Every task (manual or Automatic) continues with a changed approach; the
            // owner is asked nothing.
            let status = s
                .read(|db| automatic::projection(db, &task))
                .unwrap()
                .unwrap();
            assert_eq!(status["lastContinuationReason"], "technical_consultation_pending");
            assert_eq!(support::count(&s, "pending_questions"), 0);
            assert_eq!(event_count(&s, &task, "ASK_USER_REQUIRED"), 0);
            let owed = s.read(|db| automatic::owed(db, &task)).unwrap().unwrap();
            assert_eq!(owed.evidence["reason"], "review_no_progress");
            assert_eq!(owed.evidence["strategy_owner"], "coordinator");
        }
    }
}

/// A reviewer that names the same item it cannot reach with its tools in two dead
/// ends (alongside other dead ends) moves the continuation to the `reassign` rung;
/// it never pauses the task for the owner.
#[test]
fn a_repeated_unreachable_review_item_takes_the_reassign_rung() {
    let (_p, s, task, _) = start(true);
    let dead_end = |item: &str| {
        s.write(|db| {
            db.execute(
                "UPDATE runtime_tasks SET state='PLANNING',blocker=NULL WHERE task_id=?",
                [&task],
            )?;
            lifecycle::event_tx(
                db,
                &task,
                "REVIEW_DEAD_END_ROUTED",
                json!({"verdict":"INCOMPLETE","blocked":[
                    {"item":item,"blocker":"tool_unavailable","reason":"cannot read it"},
                    {"item":"docs/a.md","blocker":"owner_decision","reason":"owner"}]}),
            )?;
            domain::stop_tx(db, &task, "review_incomplete")?;
            Ok(())
        })
        .unwrap()
    };
    dead_end("assets/font.css (embedded base64)");
    assert_eq!(event_count(&s, &task, "AUTOMATIC_CONTINUATION"), 1);
    // The same item, described differently: another role takes it.
    dead_end("assets/font.css: lines too long");
    assert_eq!(event_count(&s, &task, "AUTOMATIC_CONTINUATION"), 2);
    assert_eq!(event_count(&s, &task, "AUTOMATIC_PAUSED"), 0);
    let owed = s.read(|db| automatic::owed(db, &task)).unwrap().unwrap();
    assert_eq!(owed.evidence["strategy"], automatic::TECHNICAL_CONSULTATION);
    s.write(|db| {
        choose_strategy(
            db,
            &task,
            "reassign",
            "The retained unread item needs a different decomposition and qualified route.",
        )
    })
    .unwrap();
    let owed = s.read(|db| automatic::owed(db, &task)).unwrap().unwrap();
    assert_eq!(owed.evidence["strategy"], "reassign");
    assert_eq!(owed.evidence["review_dead_end"]["item"], "assets/font.css");
    assert_eq!(owed.evidence["review_dead_end"]["count"], 2);
}

/// An absent tool is missing evidence. Only a coordinator can change the approach.
#[test]
fn a_tool_unavailable_review_dead_end_requires_a_coordinator_decision() {
    for enabled in [false, true] {
        let (_p, s, task, _) = start(enabled);
        s.write(|db| {
            db.execute("UPDATE runtime_tasks SET state='REVIEWING',revision=1,review_cycle=1,plan_json=? WHERE task_id=?",
                (test_plan().to_string(), &task))?;
            let result = json!({"verdict":"INCOMPLETE","report_ref":"r","checks":[],
                "project_digest":"a".repeat(64),
                "not_covered":[{"item":"assets/font.woff2","blocker":"tool_unavailable","reason":"binary file"}]});
            db.execute("INSERT INTO runtime_nodes VALUES (?,1,'review','worker-code-reviewer','Review','[]','[]','review','completed','r',?)",
                (&task, result.to_string()))?;
            review::advance_tx(db, &task)?;
            assert_eq!(domain::task_tx(db, &task)?.0, TaskState::Recovering);
            let owed = automatic::owed(db, &task)?.unwrap();
            assert_eq!(owed.evidence["strategy"], automatic::TECHNICAL_CONSULTATION);
            assert_eq!(owed.evidence["strategy_owner"], "coordinator");
            let gap = &owed.evidence["review_evidence_gap"];
            assert_eq!(gap["gaps"], result["not_covered"]);
            assert_eq!(gap["report_ref"], "r");
            assert!(gap["observed_route"].is_null());
            assert_eq!(gap["target_access"], "unconfirmed");
            assert_eq!(gap["independent_review_required"], true);
            assert!(owed.evidence["review_recovery"].is_null());
            Ok(())
        })
        .unwrap();
        assert_eq!(event_count(&s, &task, "REVIEW_LIMIT_DISCLOSED"), 0);
        assert_eq!(event_count(&s, &task, "REVIEW_RERUN"), 0);
        assert_eq!(event_count(&s, &task, "AUTOMATIC_CONTINUATION"), 1);
        assert_eq!(support::count(&s, "pending_questions"), 0);
    }
}

#[test]
fn only_a_coordinator_decision_escalates_the_failed_work() {
    let (_p, s, task, _) = start(true);
    let esc = |node: &str, revision: i64| {
        s.read(|db| automatic::node_escalated(db, &task, node, revision))
            .unwrap()
    };
    let event = |kind: &str, payload: Value| {
        s.write(|db| lifecycle::event_tx(db, &task, kind, payload))
            .unwrap();
    };
    // A first dispatch and an infrastructure retry are not escalated.
    event(
        "ASSIGNMENT_CREATED",
        json!({"assignment_ref":"r1","node":"qa","revision":3}),
    );
    event(
        "ASSIGNMENT_RETRIED",
        json!({"node":"qa","failure_class":"worker_lost","previous_assignment":"r1","revision":3}),
    );
    assert!(!esc("qa", 3));
    // A failure that names another role's work is not the model's.
    event(
        "ASSIGNMENT_CREATED",
        json!({"assignment_ref":"r2","node":"qa","revision":3}),
    );
    event(
        "WORKER_FAILED",
        json!({"assignment_ref":"r2","result":{"assignment_outcome":"failed","blocker":{"kind":"other_role_work","detail":"d"}}}),
    );
    // A model's claim alone is not evidence: nothing bound it to another role's work.
    assert!(!esc("qa", 3));
    // The claim counts once the runtime verified it as a coordinator handoff.
    event(
        "HANDOFF_COORDINATOR_REQUIRED",
        json!({"revision":3,"node":"qa","assignment_ref":"r2"}),
    );
    assert!(!esc("qa", 3));
    // A failure the runtime itself derived (the turn ended without finishing) is never
    // another role's work, whatever blocker kind it was recorded under.
    event(
        "ASSIGNMENT_CREATED",
        json!({"assignment_ref":"r2b","node":"lint","revision":3}),
    );
    event(
        "WORKER_FAILED",
        json!({"assignment_ref":"r2b","result":{"assignment_outcome":"failed","blocker":{"kind":"other_role_work","derived":"turn_not_finished","detail":"d"}}}),
    );
    event(
        "HANDOFF_COORDINATOR_REQUIRED",
        json!({"revision":3,"node":"lint","assignment_ref":"r2b"}),
    );
    assert!(!esc("lint", 3));
    event(
        "ASSIGNMENT_CREATED",
        json!({"assignment_ref":"r3","node":"api","revision":3}),
    );
    event(
        "WORKER_FAILED",
        json!({"assignment_ref":"r3","result":{"assignment_outcome":"failed","blocker":{"kind":"tool_unavailable","detail":"d"}}}),
    );
    assert!(!esc("api", 3));
    assert!(!esc("_fix_1_api", 3));
    assert!(!esc("docs", 3));
    assert!(!esc("_fix_1_docs", 3));
    assert!(!esc("_fix_2_docs", 3));
    event(
        "ASSIGNMENT_RETRIED",
        json!({"node":"ui","failure_class":"indeterminate","revision":3}),
    );
    assert!(!esc("ui", 3));
    assert!(!esc("ui", 4));
    // An implicit pre-upgrade rung no longer selects a worker model.
    event(
        "AUTOMATIC_CONTINUATION",
        json!({"strategy":"escalate_route","count":1}),
    );
    event("EXECUTION_BASELINE", json!({"revision":4}));
    assert!(!esc("docs", 4));
    event("AUTOMATIC_RESUMED", json!({"evidence":{"strategy":"escalate_route",
        "strategy_owner":"coordinator"}}));
    event("PLAN_ACCEPTED", json!({"revision":5,"plan":test_plan()}));
    assert!(esc("api", 5));
    assert!(!esc("qa", 5));
    assert!(!esc("docs", 6));
}

#[test]
fn review_limit_counts_the_first_decision_in_the_six_attempt_budget() {
    let (_p, s, task, _) = start(true);
    for attempt in 1..=6 {
        s.write(|db| {
            domain::stop_tx(db, &task, "review_cycle_limit")?;
            let decision = automatic::owed(db, &task)?.unwrap();
            assert_eq!(decision.evidence["strategy_owner"], "coordinator");
            let guidance = format!("Isolate failing input {attempt}");
            choose_strategy(db, &task, "repair", &guidance)?;
            let owed = automatic::owed(db, &task)?.unwrap();
            assert_eq!(owed.evidence["strategy"], "repair");
            assert_eq!(owed.evidence["consultation_guidance"], guidance);
            automatic::resume_tx(db, &task, owed.event)?.unwrap();
            plan::accept_tx(
                db,
                &task,
                "coordinator",
                &format!("round-{attempt}"),
                &support::with_goal(&test_plan()),
            )?;
            Ok(())
        })
        .unwrap();
    }
    s.write(|db| {
        domain::stop_tx(db, &task, "review_cycle_limit")?;
        assert_eq!(domain::task_tx(db, &task)?.0, TaskState::WaitingUser);
        Ok(())
    })
    .unwrap();
    assert_eq!(
        event_count(&s, &task, "COORDINATOR_RECOVERY_STRATEGY_SELECTED"),
        6
    );
    assert_eq!(
        event_count(&s, &task, "AUTOMATIC_CONSULTATION_REQUESTED"),
        0
    );
    assert_eq!(event_count(&s, &task, "CONSULTATION_REQUIRED"), 0);
}

#[test]
fn legacy_automatic_consultation_without_a_coordinator_choice_adds_no_worker() {
    let (_p, store, task, _) = start(true);
    store
        .write(|db| {
            let continuation = lifecycle::event_tx(
                db,
                &task,
                "AUTOMATIC_CONTINUATION",
                json!({"revision":0,"strategy":"consult","reason":"legacy runtime decision"}),
            )?;
            lifecycle::event_tx(
                db,
                &task,
                "AUTOMATIC_CONSULTATION_REQUESTED",
                json!({"revision":0,"continuation_event":continuation}),
            )?;
            plan::accept_tx(
                db,
                &task,
                "coordinator",
                "next-plan",
                &support::with_goal(&test_plan()),
            )?;
            Ok(())
        })
        .unwrap();
    assert_eq!(event_count(&store, &task, "CONSULTATION_REQUIRED"), 0);
}

#[test]
fn review_limit_runs_one_consultation_when_the_coordinator_selects_it() {
    let (_p, s, task, _) = start(true);
    s.write(|db| {
        domain::stop_tx(db, &task, "review_cycle_limit")?;
        choose_strategy(db, &task, "consult", "Compare two competing parser diagnoses")?;
        let owed = automatic::owed(db, &task)?.unwrap();
        assert_eq!(owed.evidence["strategy"], "consult");
        assert!(owed.evidence["instruction"].as_str().unwrap().contains("Evaluate the advice"));
        automatic::resume_tx(db, &task, owed.event)?.unwrap();
        let graph = support::with_goal(&test_plan());
        plan::accept_tx(db, &task, "coordinator", "consult-once", &graph)?;
        let authorizing: i64 = db.query_row("SELECT max(id) FROM runtime_events
            WHERE task_id=? AND type='AUTOMATIC_CONSULTATION_REQUESTED'", [&task], |row| row.get(0))?;
        let consumed: i64 = db.query_row("SELECT json_extract(payload_json,'$.request_event')
            FROM runtime_events WHERE task_id=? AND type='CONSULTATION_REQUIRED' ORDER BY id DESC LIMIT 1",
            [&task], |row| row.get(0))?;
        assert_eq!(consumed, authorizing);
        domain::propose_replan_tx(db, &task, "coordinator", "ordinary", "replan_request", &json!({"reason":"Reorganize execution"}))?;
        domain::settle_recovery_tx(db, &task, TaskState::Planning)?;
        plan::accept_tx(db, &task, "coordinator", "without-consult", &graph)?;
        Ok(())
    })
    .unwrap();
    assert_eq!(
        event_count(&s, &task, "AUTOMATIC_CONSULTATION_REQUESTED"),
        1
    );
    assert_eq!(event_count(&s, &task, "CONSULTATION_REQUIRED"), 1);
    assert_eq!(support::count(&s, "pending_questions"), 0);
}

#[test]
fn automatic_recovery_keeps_a_pending_explicit_question_in_one_consultation() {
    let (_p, s, task, _) = start(true);
    s.write(|db| {
        domain::propose_replan_tx(
            db,
            &task,
            "coordinator",
            "explicit",
            "escalation_request",
            &json!({"question":"Which design fits the stored evidence?",
                "reason":"Two explanations remain consistent with prior work"}),
        )?;
        domain::settle_recovery_tx(db, &task, TaskState::Planning)?;
        domain::stop_tx(db, &task, "review_cycle_limit")?;
        choose_strategy(db, &task, "consult", "Resolve the pending design question")?;
        let recovery = automatic::owed(db, &task)?.unwrap();
        assert_eq!(recovery.evidence["strategy"], "consult");
        automatic::resume_tx(db, &task, recovery.event)?.unwrap();
        plan::accept_tx(
            db,
            &task,
            "coordinator",
            "plan",
            &support::with_goal(&test_plan()),
        )?;
        let raw: String = db.query_row(
            "SELECT payload_json FROM runtime_events WHERE task_id=?
            AND type='CONSULTATION_REQUIRED' ORDER BY id DESC LIMIT 1",
            [&task],
            |row| row.get(0),
        )?;
        let receipt: Value = serde_json::from_str(&raw)?;
        for (field, kind) in [
            ("request_event", "REPLAN_REQUEST_ACCEPTED"),
            ("recovery_request_event", "AUTOMATIC_CONSULTATION_REQUESTED"),
        ] {
            let event: String = db.query_row(
                "SELECT type FROM runtime_events WHERE task_id=? AND id=?",
                (&task, receipt[field].as_i64()),
                |row| row.get(0),
            )?;
            assert_eq!(event, kind);
        }
        let objective: String = db.query_row(
            "SELECT objective FROM runtime_nodes WHERE task_id=? AND node_id='_consultation'",
            [&task],
            |row| row.get(0),
        )?;
        assert!(objective.contains("Which design fits the stored evidence?"));
        assert!(objective.contains("Automatic recovery context"));
        Ok(())
    })
    .unwrap();
    assert_eq!(event_count(&s, &task, "CONSULTATION_REQUIRED"), 1);
}

/// A store error inside a runtime transition (`storage_unavailable`) is neither a
/// restart nor a failure of the work: a VERIFYING task with an approved review
/// keeps its state with a technical blocker. Nothing is classified, no rung is
/// taken, no continuation is owed and the task never rewinds to planning.
#[test]
fn a_storage_error_in_a_transition_keeps_the_task_in_its_state() {
    for enabled in [false, true] {
        let (_p, s, task, _) = start(enabled);
        s.write(|db| {
            db.execute(
                "UPDATE runtime_tasks SET state='VERIFYING',blocker=NULL WHERE task_id=?",
                [&task],
            )?;
            assert_eq!(
                domain::stop_tx(db, &task, "storage_unavailable")?,
                TaskState::Verifying
            );
            assert!(automatic::owed(db, &task)?.is_none());
            Ok(())
        })
        .unwrap();
        let (state, blocker, classified, continued, held): (String, String, i64, i64, i64) = s
            .read(|db| {
                Ok(db.query_row(
                    "SELECT state,blocker,
                        (SELECT count(*) FROM runtime_events WHERE task_id=?1 AND type='FAILURE_CLASSIFIED'),
                        (SELECT count(*) FROM runtime_events WHERE task_id=?1 AND type='AUTOMATIC_CONTINUATION'),
                        (SELECT count(*) FROM runtime_events WHERE task_id=?1 AND type='TASK_TRANSITION_HELD')
                     FROM runtime_tasks WHERE task_id=?1",
                    [&task],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
                )?)
            })
            .unwrap();
        assert_eq!(state, "VERIFYING");
        assert_eq!(blocker, automatic::STORAGE_HELD_BLOCKER);
        assert_eq!((classified, continued, held), (0, 0, 1));
    }
}

#[test]
fn supplemental_review_can_start_its_first_repair_on_unchanged_files() {
    let (_p, store, task, _) = start(true);
    store.write(|db| {
        db.execute("UPDATE runtime_tasks SET state='REVIEWING',revision=1,review_cycle=1,plan_json=? WHERE task_id=?",
            (test_plan().to_string(), &task))?;
        db.execute("INSERT INTO runtime_nodes VALUES (?,1,'work','worker-backend-dev','Work','[]','[\"src\"]','execution','completed','w1','{}')", [&task])?;
        let first = json!({"verdict":"INCOMPLETE","report_ref":"r1","project_digest":"a".repeat(64),
            "review_partial_coverage":true,"reviewer_verdict":"APPROVE",
            "not_covered":[{"item":"src/lib.rs","blocker":"tool_unavailable","required_files":1,"reason":"read limit"}]});
        db.execute("INSERT INTO runtime_nodes VALUES (?,1,'_review_1','worker-code-reviewer','Review','[\"work\"]','[\"**\"]','review','completed','rv1',?)",
            (&task, first.to_string()))?;
        review::advance_tx(db, &task)?;
        lifecycle::event_tx(db, &task, "ASSIGNMENT_CREATED",
            json!({"revision":1,"node":"_review_2","assignment_ref":"rv2"}))?;
        lifecycle::event_tx(db, &task, "REVIEW_STARTED",
            json!({"revision":1,"node":"_review_2","assignment_ref":"rv2"}))?;
        let second = json!({"verdict":"INCOMPLETE","report_ref":"r2","project_digest":"a".repeat(64),
            "findings":[{"node":"work","files":["src/lib.rs"],"cross_cutting":false,"fix":"Reject an empty identifier."}],
            "not_covered":[{"item":"src/other.rs","blocker":"tool_unavailable","reason":"still needs a full read"}]});
        db.execute("UPDATE runtime_nodes SET status='completed',assignment_ref='rv2',result_json=? WHERE task_id=? AND node_id='_review_2'",
            (second.to_string(), &task))?;
        lifecycle::event_tx(db, &task, "WORKER_COMPLETED",
            json!({"assignment_ref":"rv2","attempt_id":"supplemental","result":second}))?;
        review::advance_tx(db, &task)?;
        support::authorize_review_repair(db, &task)?;
        assert_eq!(domain::task_tx(db, &task)?.0, TaskState::Executing);
        assert!(db.query_row("SELECT EXISTS(SELECT 1 FROM runtime_nodes WHERE task_id=?
            AND node_id='_fix_2_work' AND status='pending')", [&task], |r| r.get::<_,bool>(0))?);
        Ok(())
    }).unwrap();
    assert_eq!(event_count(&store, &task, "REVIEW_RERUN"), 1);
    assert_eq!(event_count(&store, &task, "REVIEW_NO_PROGRESS"), 0);
    assert_eq!(event_count(&store, &task, "REVIEW_BUDGET_STARTED"), 0);
    store
        .write(|db| {
            db.execute(
                "UPDATE runtime_nodes SET status='completed',result_json='{}' WHERE task_id=?
            AND node_id='_fix_2_work'",
                [&task],
            )?;
            completion::add_review_tx(
                db,
                &task,
                &completion::EvidenceSnapshot {
                    project_digest: Some("b".repeat(64)),
                    ..Default::default()
                },
            )?;
            assert_eq!(domain::task_tx(db, &task)?.0, TaskState::Reviewing);
            assert!(db.query_row(
                "SELECT EXISTS(SELECT 1 FROM runtime_nodes WHERE task_id=?
            AND node_id='_review_3' AND stage='review' AND status='pending')",
                [&task],
                |r| r.get::<_, bool>(0)
            )?);
            Ok(())
        })
        .unwrap();
}

#[test]
fn private_handoff_review_honors_only_the_selected_option_for_these_materials() {
    use cortex_core::{
        channels::{self, Principal},
        lifecycle::question_routing,
    };

    fn author(db: &rusqlite::Transaction<'_>, task: &str) -> CoreResult<String> {
        let owner = db.query_row(
            "SELECT owner_ref,epoch FROM task_owners WHERE task_id=?",
            [task],
            |r| {
                Ok(OwnerEpoch {
                    owner: r.get(0)?,
                    epoch: r.get(1)?,
                })
            },
        )?;
        assert!(question_routing::pending(db, task)?);
        let before: i64 = db.query_row(
            "SELECT count(*) FROM pending_questions WHERE task_id=? AND status='open'",
            [task],
            |row| row.get(0),
        )?;
        assert_eq!(before, 0);
        let attempt = question_routing::begin(db, task, &owner)?.unwrap();
        assert_eq!(attempt.action, "ask_owner");
        assert_eq!(attempt.packet["kind"], "private_handoff_review");
        let channel = channels::issue_tx(
            db,
            task,
            &owner,
            Principal::TechnicalRecovery {
                request: &attempt.key,
                action: attempt.action,
            },
        )?;
        channels::bind_session_tx(db, &channel, "model-review-author")?;
        let identity = channels::authenticate(db, &channel.channel_id, channel.secret(), true)?;
        channels::record_technical_recovery_tx(
            db,
            &identity,
            &channel.channel_id,
            &json!({
                "decision":"ask_owner","reason":"Only the owner can waive the exact word-for-word check.",
                "question":{
                    "text":"How should the private handoff proceed?",
                    "description":"The word-for-word comparison of `out/pilot.mp3` and `out/script.md` was unavailable.",
                    "options":[
                        {"action":"keep_word_for_word_check","label":"Keep the word-for-word check required"},
                        {"action":"exclude_word_for_word_check","label":"Omit the unavailable comparison for these materials"}
                    ]
                }
            }),
        )?;
        channels::revoke_tx(db, &channel.channel_id)?;
        db.execute(
            "UPDATE delegation_provisioning SET status='terminated' WHERE channel_id=?",
            [&channel.channel_id],
        )?;
        // Simulate re-entry after the host lost the immediate receipt. Reuse
        // the committed result before attempting another authoring turn.
        assert!(question_routing::begin(db, task, &owner)?.is_none());
        assert!(!question_routing::pending(db, task)?);
        Ok(db.query_row(
            "SELECT id FROM pending_questions WHERE task_id=? AND status='open'",
            [task],
            |row| row.get(0),
        )?)
    }

    for case in [
        "exclude",
        "legacy_exclude",
        "keep",
        "free_text",
        "other_snapshot",
        "other_purpose",
    ] {
        let (project, store, task, _) = start(true);
        let digest = "a".repeat(64);
        let paths = json!({"audio":"out/pilot.mp3","transcript":"out/script.md"});
        let make_packet = |db: &rusqlite::Connection, observed: &str| -> CoreResult<Value> {
            let hashes = ["out/pilot.mp3", "out/script.md"]
                .into_iter()
                .map(|path| (path.to_owned(), digest.clone()))
                .collect();
            assert!(review::private_handoff::packet_check(
                db,
                &task,
                false,
                &hashes,
                Some(observed)
            )?
            .is_none());
            Ok(json!({"private_handoff_review":
                review::private_handoff::packet_check(db, &task, true, &hashes, Some(observed))?.unwrap()}))
        };
        let question = store.write(|db| {
            let mut plan = test_plan();
            plan["private_handoff_review"] = paths.clone();
            db.execute("UPDATE runtime_tasks SET state='REVIEWING',revision=1,review_cycle=1,plan_json=? WHERE task_id=?",
                (plan.to_string(), &task))?;
            let packet = make_packet(db, &digest)?;
            let gap = json!({"check_id":"private_handoff_transcript","item":"private_handoff_transcript",
                "blocker":"tool_unavailable","reason":"Audio playback unavailable"});
            let result = json!({"verdict":"INCOMPLETE","report_ref":"r1","project_digest":digest,
                "review_digest":digest,"review_binding":"checkout","not_covered":[gap,
                    {"item":"out/README.md","blocker":"tool_unavailable","reason":"Read unavailable"}]});
            assert!(!review::blocked_items(&result).contains("private_handoff_transcript"));
            db.execute("INSERT INTO runtime_nodes VALUES (?,1,'work','worker-backend-dev','Work','[]','[\"out\"]','execution','completed','w1','{}')", [&task])?;
            db.execute("INSERT INTO runtime_nodes VALUES (?,1,'_review_1','worker-code-reviewer','Review','[\"work\"]','[\"**\"]','review','completed','rv1',?)",
                (&task, result.to_string()))?;
            lifecycle::event_tx(db, &task, "REVIEW_PACKET", json!({"assignment_ref":"rv1","packet":packet}))?;
            let mut invalid = result.clone();
            invalid["not_covered"][0]["item"] = json!("out/README.md");
            assert_eq!(completion::outstanding_tx(db, &task, "rv1", "review", &invalid)?.unwrap().0,
                "review_private_handoff_check_invalid");
            lifecycle::event_tx(db, &task, "REVIEW_STARTED",
                json!({"assignment_ref":"rv1","revision_digest":digest,"binding":"checkout"}))?;
            if case == "legacy_exclude" {
                let question = "Which check should be required for this handoff?";
                let options = json!(["Keep the check required", "Continue without the check"]);
                let opening = json!({"question_id":"legacy-handoff","question":question,"options":options,
                    "resume_state":"REVIEWING","revision":1,"asked_by":"runtime","private_handoff_review":{
                        "revision":1,"checkout_digest":digest,"check_id":"private_handoff_transcript",
                        "purpose":"private_handoff","audio":paths["audio"],"transcript":paths["transcript"]
                    }});
                db.execute(
                    "INSERT INTO pending_questions(id,task_id,dedup_key,text,options_json,created_at)
                     VALUES ('legacy-handoff',?,'private-handoff-review:legacy-handoff',?,?,'2026-01-01T00:00:00+00:00')",
                    (&task, question, options.to_string()),
                )?;
                db.execute(
                    "INSERT INTO runtime_events(task_id,type,actor,payload_json,created_at)
                     VALUES (?,'USER_QUESTION_REQUESTED','runtime',?,'2026-01-01T00:00:00+00:00')",
                    (&task, opening.to_string()),
                )?;
                db.execute("UPDATE runtime_tasks SET state='WAITING_USER' WHERE task_id=?", [&task])?;
                assert!(!question_routing::pending(db, &task)?);
                return Ok("legacy-handoff".into());
            }
            review::advance_tx(db, &task)?;
            assert_eq!(domain::task_tx(db, &task)?.0, TaskState::WaitingUser);
            author(db, &task)
        }).unwrap();
        let execution: String = store
            .read(|db| {
                Ok(db.query_row(
                    "SELECT execution_id FROM workspace_executions WHERE runtime_task_id=?",
                    [&task],
                    |row| row.get(0),
                )?)
            })
            .unwrap();
        let card = workspace::control::decisions(
            &store,
            "p",
            "owner",
            &json!({"operation":"decisions.get","target":format!("wd_{question}")}),
        )
        .unwrap();
        assert_eq!(card["optionsOnly"], true);
        let selected = match case {
            "keep" => Some(0),
            "free_text" => None,
            _ => Some(1),
        };
        let option_id = selected.map(|i| card["options"][i]["optionId"].clone());
        workspace::control::answer(&store, "p", "owner", &json!({
            "requestId":"answer-private-handoff","target":card["decisionId"],
            "expectedVersion":card["version"],"ownerEpoch":card["ownerEpoch"],
            "payload":{"executionId":execution,"acpSessionId":card["acpSessionId"],"batchId":null,"answers":[{
                "decisionId":card["decisionId"],"questionId":question,"expectedVersion":card["version"],
                "optionId":option_id,"text":if selected.is_none() {
                    "Omit the unavailable comparison for these materials"
                } else { "" },
            }]}
        })).unwrap();
        drop(store);
        let store = project.open();
        store.write(|db| {
            assert_eq!(domain::task_tx(db, &task)?.0, TaskState::Reviewing);
            review::advance_tx(db, &task)?;
            let owed = automatic::owed(db, &task)?.unwrap();
            let gap = &owed.evidence["review_evidence_gap"];
            assert_eq!(owed.evidence["strategy"], automatic::TECHNICAL_CONSULTATION);
            assert!(gap["gaps"].as_array().unwrap().iter().any(|g| g["item"]=="out/README.md"), "{case}");
            assert_eq!(gap["gaps"].as_array().unwrap().len(),
                if selected == Some(1) { 1 } else { 2 }, "{case}");
            assert_eq!(db.query_row("SELECT count(*) FROM runtime_events WHERE task_id=? AND type='REVIEW_RERUN'",
                [&task], |row| row.get::<_,i64>(0))?, 0);
            choose_strategy(db, &task, "reassign", "Collect independent read evidence for the outstanding handoff items on a permitted route.")?;
            let selected_strategy = automatic::owed(db, &task)?.unwrap();
            automatic::resume_tx(db, &task, selected_strategy.event)?.unwrap();
            // The later independent review is a separate fixture for checking
            // the owner's decision binding after recovery.
            db.execute("UPDATE runtime_tasks SET state='REVIEWING',review_cycle=2 WHERE task_id=?", [&task])?;
            db.execute("INSERT INTO runtime_nodes VALUES (?,1,'_review_2','worker-code-reviewer','Review','[]','[\"**\"]','review','pending',NULL,NULL)", [&task])?;

            let approval_digest = if case == "other_snapshot" { "b".repeat(64) } else { digest.clone() };
            let packet = if case == "other_purpose" {
                db.execute("UPDATE runtime_tasks SET plan_json=? WHERE task_id=?",
                    (test_plan().to_string(), &task))?;
                json!({})
            } else {
                let packet = make_packet(db, &approval_digest)?;
                assert_eq!(packet["private_handoff_review"]["owner_excluded"],
                    selected == Some(1) && case != "other_snapshot", "{case}");
                packet
            };
            lifecycle::event_tx(db, &task, "REVIEW_PACKET", json!({"assignment_ref":"rv2","packet":packet}))?;
            lifecycle::event_tx(db, &task, "REVIEW_STARTED",
                json!({"assignment_ref":"rv2","revision_digest":approval_digest,"binding":"checkout"}))?;
            let mut approval = json!({"verdict":"APPROVE","report_ref":"r2",
                "project_digest":approval_digest,"review_digest":approval_digest,"review_binding":"checkout"});
            if case == "other_snapshot" {
                approval["verdict"] = json!("INCOMPLETE");
                approval["not_covered"] = json!([{"check_id":"private_handoff_transcript",
                    "item":"private_handoff_transcript","blocker":"tool_unavailable",
                    "reason":"Audio playback unavailable for this recording"}]);
            }
            db.execute("UPDATE runtime_nodes SET status='completed',assignment_ref='rv2',result_json=? WHERE task_id=? AND node_id='_review_2'",
                (approval.to_string(), &task))?;
            review::advance_tx(db, &task)?;
            if case == "other_snapshot" {
                assert_eq!(domain::task_tx(db, &task)?.0, TaskState::WaitingUser);
                let renewed = author(db, &task)?;
                assert_ne!(renewed, question);
                return Ok(());
            }
            assert_eq!(domain::task_tx(db, &task)?.0, TaskState::Verifying);
            let final_result: String = db.query_row("SELECT result_json FROM runtime_nodes WHERE task_id=? AND node_id='_review_2'",
                [&task], |row| row.get(0))?;
            let final_result: Value = serde_json::from_str(&final_result)?;
            if matches!(case, "exclude" | "legacy_exclude") {
                assert_eq!(final_result["checks"][0]["outcome"], "not_run");
                assert_eq!(final_result["checks"][0]["source"], "runtime");
                let gaps = || lifecycle::reconciliation::gaps(db, &task);
                assert!(gaps()?.contains_key("word-for-word recording and transcript check"));
                db.execute("INSERT INTO runtime_nodes VALUES (?,1,'_review_3','worker-code-reviewer','Review new bytes','[]','[\"**\"]','review','pending',NULL,NULL)",
                    [&task])?;
                assert!(!gaps()?.contains_key("word-for-word recording and transcript check"));
            } else {
                assert!(final_result["checks"].is_null(), "{case}");
            }
            Ok(())
        }).unwrap();
    }
}

#[test]
fn a_coordinator_strategy_is_authenticated_current_and_applied_without_a_fixed_order() {
    use automatic::{ConsultationAdmission, ConsultationDecision};
    use cortex_core::channels::{self, Principal};
    for chosen in ["repair", "consult", "reassign", "escalate_route"] {
        let (_p, s, task, _) = start(true);
        s.write(|db| {
            domain::stop_tx(db,&task,"worker_failed")?;
            let next=automatic::owed(db,&task)?.unwrap();
            let ConsultationAdmission::Run(admission)=automatic::admit_consultation_tx(db,&task,next.event)? else { panic!("no decision admission") };
            let request=format!("stop:{}:{admission}",next.event);
            let owner=db.query_row("SELECT owner_ref,epoch FROM task_owners WHERE task_id=?",[&task],|r|Ok(OwnerEpoch{owner:r.get(0)?,epoch:r.get(1)?}))?;
            let channel=channels::issue_tx(db,&task,&owner,Principal::TechnicalRecovery{request:&request,action:"retry"})?;
            channels::bind_session_tx(db,&channel,"strategy-choice")?;
            let identity=channels::authenticate(db,&channel.channel_id,channel.secret(),true)?;
            let mut args=json!({"decision":"retry","reason":"The earlier attempt assumed the dependency was available. Reproduce that prerequisite first, preserve the completed results, then plan the remaining goal."});
            let missing=channels::record_technical_recovery_tx(db,&identity,&channel.channel_id,&args).unwrap_err();
            assert_eq!(missing.code(),"technical_recovery_strategy_not_offered");
            args["strategy"]=json!("unlisted");
            let invalid=channels::record_technical_recovery_tx(db,&identity,&channel.channel_id,&args).unwrap_err();
            assert_eq!(invalid.code(),"technical_recovery_strategy_not_offered");
            args["strategy"]=json!(chosen);
            let first=channels::record_technical_recovery_tx(db,&identity,&channel.channel_id,&args)?;
            assert_eq!(channels::record_technical_recovery_tx(db,&identity,&channel.channel_id,&args)?,first);
            channels::revoke_tx(db,&channel.channel_id)?;
            db.execute("UPDATE delegation_provisioning SET status='terminated' WHERE channel_id=?",[&channel.channel_id])?;
            automatic::finish_consultation_tx(db,&task,next.event,ConsultationDecision::Retry)?;
            let selected=automatic::owed(db,&task)?.unwrap();
            assert_eq!(selected.evidence["strategy"],chosen);
            assert_eq!(selected.evidence["switch_coordinator"],false);
            assert_eq!(selected.evidence["strategy_owner"],"coordinator");
            assert!(selected.evidence["consultation_guidance"].as_str().unwrap().contains("prerequisite"));
            lifecycle::event_tx(db,&task,"ASSIGNMENT_CREATED",json!({"assignment_ref":"previous-failure","node":"work","revision":1}))?;
            lifecycle::event_tx(db,&task,"WORKER_FAILED",json!({"assignment_ref":"previous-failure","result":{"summary":"The implementation check failed"}}))?;
            automatic::resume_tx(db,&task,selected.event)?.unwrap();
            plan::accept_tx(db,&task,"coordinator","selected-approach",&support::with_goal(&test_plan()))?;
            let revision=domain::task_tx(db,&task)?.1;
            assert_eq!(automatic::node_escalated(db,&task,"work",revision)?,chosen=="escalate_route");
            Ok(())
        }).unwrap();
        assert_eq!(
            event_count(&s, &task, "COORDINATOR_RECOVERY_STRATEGY_SELECTED"),
            1
        );
        assert_eq!(
            event_count(&s, &task, "AUTOMATIC_CONSULTATION_REQUESTED"),
            i64::from(chosen == "consult")
        );
        assert_eq!(support::count(&s, "pending_questions"), 0);
    }
}

#[test]
fn current_command_uncertainty_reconciles_once_without_a_second_consultation() {
    use automatic::ConsultationAdmission;
    use lifecycle::effects::{assess, Purpose, Verdict};
    let (_p, store, task, _) = start(true);
    let stop = store.write(|db| {
        domain::stop_tx(db,&task,"worker_failed")?;
        let stop = automatic::owed(db,&task)?.unwrap();
        db.execute("INSERT INTO runtime_requests VALUES (?,'key','agent','command_run','-',?)",
            (&task,json!({"tool_call_ref":"current","complete":false,"settled":true,"outcome_unknown":true}).to_string()))?;
        support::coordinator_selects_strategy(db,&task,"consult","Check the missing export against the original inputs and existing receipts.")?;
        assert_eq!(automatic::owed(db,&task)?.unwrap().evidence["technical_consultation"]["last_reason"],
            "consultation_effects_uncertain");
        db.execute("UPDATE runtime_events SET payload_json=json_set(payload_json,'$.not_before',0)
            WHERE task_id=? AND type='AUTOMATIC_TECHNICAL_CONSULTATION_SETTLED'",[&task])?;
        Ok(stop.event)
    }).unwrap();
    let continuation = store.write(|db| {
        db.execute_batch("SAVEPOINT pending")?;
        db.execute("UPDATE runtime_requests SET result_json=json_set(result_json,'$.settled',json('false'))
            WHERE task_id=? AND actor='agent'",[&task])?;
        assert!(matches!(automatic::admit_consultation_tx(db,&task,stop)?,ConsultationAdmission::Waiting));
        assert_eq!(automatic::owed(db,&task)?.unwrap().event,stop);
        db.execute_batch("ROLLBACK TO pending; RELEASE pending")?;
        assert!(matches!(automatic::admit_consultation_tx(db,&task,stop)?,ConsultationAdmission::Waiting));
        assert!(matches!(automatic::admit_consultation_tx(db,&task,stop)?,ConsultationAdmission::Gone));
        let next=automatic::owed(db,&task)?.unwrap();
        assert_eq!(next.evidence["strategy"],"reconcile_effects");
        assert_eq!(next.evidence["consultation_event"],stop);
        assert_eq!(next.evidence["switch_coordinator"],false);
        assert!(next.evidence["consultation_guidance"].is_null());
        Ok(next.event)
    }).unwrap();
    store
        .write(|db| {
            let resumed = automatic::resume_tx(db, &task, continuation)?.unwrap();
            assert_eq!(resumed["uncertainty"].as_array().unwrap().len(), 1);
            assert_eq!(resumed["uncertainty"][0]["tool_call_ref"], "current");
            assert_eq!(domain::task_tx(db, &task)?.0, TaskState::Planning);
            assert_eq!(assess(db, &task, Purpose::Replay)?, Verdict::Blocked);
            assert!(automatic::resume_tx(db, &task, continuation)?.is_none());
            Ok(())
        })
        .unwrap();
    assert_eq!(
        event_count(&store, &task, "AUTOMATIC_TECHNICAL_CONSULTATION_STARTED"),
        1
    );
    assert_eq!(
        event_count(&store, &task, "COORDINATOR_RECOVERY_STRATEGY_SELECTED"),
        0
    );
    assert_eq!(
        event_count(&store, &task, "AUTOMATIC_CONSULTATION_REQUESTED"),
        0
    );
    assert_eq!(event_count(&store, &task, "OWNER_TASK_RESUMED"), 0);
}

#[test]
fn coordinator_stop_rejects_transport_success_with_unknown_command_effects() {
    let (_p, store, task, _) = start(true);
    store.write(|db| {
        let nested = json!({"complete":true,"settled":true,"exit_code":0,
            "tool_call_ref":"command","outcome_unknown":true});
        let receipt = json!({"complete":true,"reply":{"isError":false,"structuredContent":nested}});
        db.execute("INSERT INTO runtime_requests VALUES (?,'same','retired','outside_command','-',?)",
            (&task,receipt.to_string()))?;
        assert!(!domain::coordinator_stop_commands_settled(db,&task,"retired")?);
        assert!(domain::coordinator_stop_commands_settled(db,&task,"independent")?);
        db.execute("UPDATE runtime_requests SET result_json=json_remove(result_json,'$.reply.structuredContent.outcome_unknown') WHERE actor='retired'",[])?;
        assert!(domain::coordinator_stop_commands_settled(db,&task,"retired")?);
        Ok(())
    }).unwrap();
}

//! The generic loop guard and the per-fingerprint strategy ladder, on the production
//! SQLite writer. Event payloads copy the shapes recorded by real stores (verification
//! failures, review dead ends, owner pauses, restarts, sandbox receipts).
mod support;
use cortex_core::{
    lifecycle::{self, automatic, domain, loop_guard, plan},
    workspace::{self, NativeExecutionPolicy},
    Store, TaskState,
};
use rusqlite::Transaction;
use serde_json::{json, Value};
use support::Project;

fn start() -> (Project, Store, String) {
    let p = Project::new();
    let s = p.open();
    s.write(|db| {
        db.execute(
            "INSERT INTO workspace_projects VALUES ('p',?,'owner','now',1)",
            [p.0.to_str()],
        )?;
        Ok(())
    })
    .unwrap();
    let draft = workspace::create_draft(
        &s,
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
    let start = json!({
        "protocol":{"major":1,"minor":8},"requestId":"start","projectId":"p","actorId":"owner",
        "operation":"tasks.start","target":draft["target"],"expectedVersion":draft["entityVersion"],
        "ownerEpoch":null,"payload":{}
    });
    let receipt = workspace::start_native_input_with_policy(
        &s,
        "p",
        "owner",
        &start,
        None,
        None,
        Some(NativeExecutionPolicy::AutomaticContinuation),
    )
    .unwrap();
    let task = receipt["task"].as_str().unwrap().to_owned();
    (p, s, task)
}

fn test_plan() -> Value {
    json!({"tasks":[{"id":"work","role":"backend-dev","objective":"Correct the implementation",
        "dependencies":[],"scope":["src"]}],"verification":[["scripts/cortex-xtask.sh","test-fast"],["bash","-n","scripts/qualify-dev-deb.sh"]]})
}

fn count(s: &Store, task: &str, kind: &str) -> i64 {
    s.read(|db| {
        Ok(db.query_row(
            "SELECT count(*) FROM runtime_events WHERE task_id=? AND type=?",
            (task, kind),
            |r| r.get(0),
        )?)
    })
    .unwrap()
}

fn latest(s: &Store, task: &str, kind: &str) -> Value {
    s.read(|db| {
        let raw: String = db.query_row(
            "SELECT payload_json FROM runtime_events WHERE task_id=? AND type=? ORDER BY id DESC LIMIT 1",
            (task, kind),
            |r| r.get(0),
        )?;
        Ok(serde_json::from_str(&raw)?)
    })
    .unwrap()
}

#[test]
fn verified_pending_delivery_returns_once_even_after_another_deferral() {
    let (_p, store, task) = start();
    for round in 0..2 {
        store
            .write(|db| {
                verified_pending_delivery(db, &task, round, "valid")?;
                if round == 0 {
                    assert!(automatic::owed(db, &task)?.is_none());
                    domain::settle_recovery_tx(db, &task, TaskState::Planning)?;
                } else {
                    assert_eq!(
                        automatic::owed(db, &task)?.unwrap().evidence["reason"],
                        "goal_not_met"
                    );
                }
                Ok(())
            })
            .unwrap();
    }
    assert_eq!(count(&store, &task, "RETURNED_TO_COORDINATOR"), 1);
    let handoff = latest(&store, &task, "RETURNED_TO_COORDINATOR");
    assert_eq!(
        handoff["verified_delivery"]["ids"],
        json!(["publish", "sign"])
    );
    assert_eq!(count(&store, &task, "LOOP_OBSERVED"), 1);
    assert_eq!(count(&store, &task, "REVIEW_GOAL_NOT_MET"), 3);
}

#[test]
fn verified_pending_delivery_preserves_the_ordinary_autonomous_return_budget() {
    for (used, case) in [(5, "valid"), (6, "valid"), (6, "best")] {
        let (_p, store, task) = start();
        store
            .write(|db| {
                for _ in 0..used {
                    lifecycle::event_tx(
                        db,
                        &task,
                        "RETURNED_TO_COORDINATOR",
                        json!({"reason":"worker_failed"}),
                    )?;
                }
                verified_pending_delivery(db, &task, 0, case)?;
                assert!(automatic::owed(db, &task)?.is_none());
                domain::settle_recovery_tx(db, &task, TaskState::Planning)?;
                assert_eq!(
                    domain::return_to_coordinator_tx(db, &task, "verified_outcomes_pending")?,
                    used == 5
                );
                Ok(())
            })
            .unwrap();
        assert_eq!(count(&store, &task, "RETURNED_TO_COORDINATOR"), 7);
    }
}

#[test]
fn verified_pending_delivery_keeps_the_plan_cap_and_reserves_the_receipt() {
    let (_p, store, task) = start();
    store
        .write(|db| {
            assert_eq!(
                domain::return_to_coordinator_for_tx(
                    db,
                    &task,
                    "worker_failed",
                    None,
                    json!({"verified_delivery":{"ids":["publish"]}})
                )
                .unwrap_err()
                .code(),
                "reserved_coordinator_return_field"
            );
            verified_pending_delivery(db, &task, 0, "plan_cap")?;
            assert!(automatic::owed(db, &task)?.is_some());
            Ok(())
        })
        .unwrap();
    assert_eq!(count(&store, &task, "RETURNED_TO_COORDINATOR"), 3);
}

#[test]
fn verified_pending_delivery_cannot_repeat_an_ordinary_best_count_return() {
    let (_p, store, task) = start();
    store
        .write(|db| {
            verified_pending_delivery(db, &task, 0, "best")?;
            domain::settle_recovery_tx(db, &task, TaskState::Planning)?;
            verified_pending_delivery(db, &task, 1, "best")?;
            assert!(automatic::owed(db, &task)?.is_some());
            Ok(())
        })
        .unwrap();
    assert_eq!(count(&store, &task, "RETURNED_TO_COORDINATOR"), 1);
    assert!(latest(&store, &task, "RETURNED_TO_COORDINATOR")["verified_delivery"].is_null());
}

#[test]
fn verified_pending_delivery_rejects_unbound_or_new_work() {
    for case in ["added", "changed", "mismatch", "unverified", "stale"] {
        let (_p, store, task) = start();
        store
            .write(|db| {
                verified_pending_delivery(db, &task, 0, case)?;
                assert!(automatic::owed(db, &task)?.is_some(), "{case}");
                Ok(())
            })
            .unwrap();
        assert_eq!(count(&store, &task, "RETURNED_TO_COORDINATOR"), 0, "{case}");
    }
}

// The best-count case has two earlier gaps. All other cases have just one.
fn verified_pending_delivery(
    db: &Transaction<'_>,
    task: &str,
    round: i64,
    case: &str,
) -> cortex_core::CoreResult<()> {
    use lifecycle::event_tx;
    let mut next = support::with_goal(&test_plan());
    next["outcomes"] = json!([
        {"id":"prepare","statement":"The changes are prepared"},
        {"id":"publish","statement":"The changes are published"},
        {"id":"sign","statement":"The changes are signed"}
    ]);
    next["tasks"][0]["delivers"] = json!(["prepare", "publish", "sign"]);
    if round == 0 {
        let mut original = next.clone();
        if case == "added" {
            original["outcomes"] = json!([next["outcomes"][0]]);
            original["tasks"][0]["delivers"] = json!(["prepare"]);
        }
        event_tx(
            db,
            task,
            "PLAN_ACCEPTED",
            json!({"revision":1,"plan":original}),
        )?;
        let earlier = if case == "best" {
            json!([next["outcomes"][1], next["outcomes"][2]])
        } else {
            json!([next["outcomes"][0]])
        };
        event_tx(
            db,
            task,
            "REVIEW_GOAL_NOT_MET",
            json!({"revision":1,"undelivered":earlier}),
        )?;
    }
    let revision = 2 + round * 2;
    let mut pending = json!([next["outcomes"][1], next["outcomes"][2]]);
    for item in pending.as_array_mut().unwrap() {
        item["after_verification"] = json!(true);
        item["deferred"] = json!("After checks");
        if case == "changed" {
            item["statement"] = json!("A different obligation");
        }
    }
    let review = event_tx(
        db,
        task,
        "WORKER_COMPLETED",
        json!({"result":{
        "verdict":"APPROVE","report_ref":format!("prior-{round}"),
        "review_independence":{"status":"independent"},
        "goal_coverage":[{"id":"prepare","delivered":true},{"id":"publish","delivered":false},
                         {"id":"sign","delivered":false}]}}),
    )?;
    event_tx(
        db,
        task,
        "OUTCOMES_AWAITING_VERIFICATION",
        json!({"revision":revision,
        "report_ref":format!("prior-{round}"),"outcomes":pending}),
    )?;
    let digest = "a".repeat(64);
    let pass = event_tx(
        db,
        task,
        "VERIFICATION_PASSED",
        json!({"revision":revision,
        "review_event":review,"revision_digest":digest}),
    )?;
    event_tx(
        db,
        task,
        "VERIFIED_OUTCOMES_PENDING",
        json!({"revision":revision,
        "review_event":review,"verification_event":pass,"outcomes":pending,
        "revision_digest":if case=="mismatch" { "b".repeat(64) } else { digest }}),
    )?;
    if case == "stale" {
        event_tx(db, task, "AUTOMATIC_CAP_RENEWED", json!({}))?;
    }
    db.execute(
        "UPDATE runtime_tasks SET revision=? WHERE task_id=?",
        (revision, task),
    )?;
    plan::accept_tx(db, task, "coordinator", &format!("plan-{round}"), &next)?;
    if case == "plan_cap" {
        for _ in 0..lifecycle::MAX_COORDINATOR_RETURNS {
            event_tx(
                db,
                task,
                "RETURNED_TO_COORDINATOR",
                json!({"reason":"worker_failed"}),
            )?;
        }
    }
    db.execute(
        "INSERT INTO runtime_nodes (task_id,revision,node_id,role,objective,dependencies_json,scope_json,stage,status,result_json)
         VALUES (?,?,'_review_1','code-reviewer','Review','[]','[]','review','completed',?)",
        (task, revision+1, json!({
            "verdict":"APPROVE","report_ref":format!("review-{round}"),
            "review_independence":{"status":if case=="unverified" {"unverified"} else {"independent"}},
            "goal_coverage":[{"id":"prepare","delivered":false},{"id":"publish","delivered":true},
                             {"id":"sign","delivered":round==0 || case=="best"}]
        }).to_string()),
    )?;
    db.execute(
        "UPDATE runtime_tasks SET state='REVIEWING' WHERE task_id=?",
        [task],
    )?;
    lifecycle::review::advance_tx(db, task)
}

#[test]
fn repeated_goal_refuses_same_route_repair_even_with_new_guidance() {
    let (_p, store, task) = start();
    let mut next = support::with_goal(&test_plan());
    next["outcomes"] = json!([{"id":"deliver","statement":"The changes are delivered"}]);
    next["tasks"][0]["delivers"] = json!(["deliver"]);
    for round in 0..2 {
        store.write(|db| {
            plan::accept_tx(db, &task, "coordinator", &format!("plan-{round}"), &next)?;
            let revision = domain::task_tx(db, &task)?.1;
            db.execute(
                "INSERT INTO runtime_nodes (task_id,revision,node_id,role,objective,dependencies_json,scope_json,stage,status,result_json)
                 VALUES (?,?,'_review_1','code-reviewer','Review','[]','[]','review','completed',?)",
                (&task, revision, json!({"verdict":"APPROVE","report_ref":format!("review-{round}"),
                    "goal_coverage":[{"id":"deliver","delivered":false}]}).to_string()),
            )?;
            db.execute("UPDATE runtime_tasks SET state='REVIEWING' WHERE task_id=?", [&task])?;
            lifecycle::review::advance_tx(db, &task)?;
            if round == 0 {
                domain::settle_recovery_tx(db, &task, TaskState::Planning)?;
            }
            Ok(())
        }).unwrap();
    }
    // Let the failed admission roll back. The next call exercises the same
    // authenticated consultation with a genuinely different available action.
    let denied = store
        .write(|db| {
            let owed = automatic::owed(db, &task)?.unwrap();
            assert_eq!(
                owed.evidence["strategy_change_required"]["outcome_ids"],
                json!(["deliver"])
            );
            assert!(owed.evidence["technical_stop"]["text"]
                .as_str()
                .unwrap()
                .contains("undelivered"));
            assert!(owed.evidence["no_progress"].is_null());
            support::coordinator_selects_strategy(
                db,
                &task,
                "repair",
                "Repeat the same delivery with new wording.",
            )
        })
        .unwrap_err();
    assert_eq!(denied.code(), "technical_recovery_strategy_not_offered");
    store.write(|db| {
        support::coordinator_selects_strategy(db, &task, "reassign", "Separate the delivery work from preparation and give it an independent acceptance check.")?;
        let owed = automatic::owed(db, &task)?.unwrap();
        assert_eq!(owed.evidence["strategy"], "reassign");
        automatic::resume_tx(db, &task, owed.event)?.unwrap();
        assert_eq!(domain::task_tx(db, &task)?.0, TaskState::Planning);
        Ok(())
    }).unwrap();
    assert_eq!(count(&store, &task, "RETURNED_TO_COORDINATOR"), 1);
    assert_eq!(count(&store, &task, "VERIFICATION_PASSED"), 0);
}

#[test]
fn undelivered_goal_replans_use_the_ladder_without_waiving_delivery() {
    let (_p, store, task) = start();
    let mut next = support::with_goal(&test_plan());
    next["outcomes"] = json!([
        {"id":"prepare","statement":"The changes are prepared"},
        {"id":"deliver","statement":"The changes are delivered"}
    ]);
    next["tasks"][0]["delivers"] = json!(["prepare", "deliver"]);
    for (round, strategy) in [
        None,
        None,
        Some("repair"),
        Some("escalate_route"),
        Some("consult"),
        Some("reassign"),
        None,
    ]
    .into_iter()
    .enumerate()
    {
        store.write(|db| {
            plan::accept_tx(db, &task, "coordinator", &format!("plan-{round}"), &next)?;
            let revision = domain::task_tx(db, &task)?.1;
            db.execute(
                "INSERT INTO runtime_nodes (task_id,revision,node_id,role,objective,dependencies_json,scope_json,stage,status,result_json)
                 VALUES (?,?,'_review_1','code-reviewer','Review','[]','[]','review','completed',?)",
                (&task, revision, json!({
                    "verdict":"APPROVE","report_ref":format!("review-{round}"),
                    "goal_coverage":[{"id":"prepare","delivered":round > 0 && round != 2},
                        {"id":"deliver","delivered":round == 2}]
                }).to_string()),
            )?;
            db.execute("UPDATE runtime_tasks SET state='REVIEWING' WHERE task_id=?", [&task])?;
            lifecycle::review::advance_tx(db, &task)?;
            if round < 2 {
                assert!(automatic::owed(db, &task)?.is_none());
                domain::settle_recovery_tx(db, &task, TaskState::Planning)?;
            } else if let Some(strategy) = strategy {
                let evidence = automatic::owed(db,&task)?.unwrap().evidence;
                if round == 4 {
                    assert_eq!(evidence["available_recovery_strategies"], json!(["consult", "reassign"]));
                }
                if evidence["strategy"] == automatic::TECHNICAL_CONSULTATION {
                    support::coordinator_selects_strategy(db,&task,strategy,&format!("Keep the undelivered outcome and use the {strategy} approach to demonstrate its delivery."))?;
                }
                let owed = automatic::owed(db, &task)?.expect("owed goal recovery");
                assert_eq!(owed.evidence["strategy"], strategy);
                assert_eq!(owed.evidence["reason"], "goal_not_met");
                automatic::resume_tx(db, &task, owed.event)?.expect("resume goal recovery");
            } else {
                assert_eq!(domain::task_tx(db, &task)?.0, TaskState::WaitingUser);
                assert!(automatic::owed(db, &task)?.is_none());
            }
            Ok(())
        }).unwrap();
    }
    assert_eq!(count(&store, &task, "RETURNED_TO_COORDINATOR"), 2);
    assert_eq!(count(&store, &task, "VERIFICATION_PASSED"), 0);
    // Exhaustion goes directly to the delivery decision without a default repair.
    assert_eq!(count(&store, &task, "USER_QUESTION_REQUESTED"), 0);
    let report = latest(&store, &task, "OWNER_ROUTING_QUESTION_REQUESTED")["facts"].clone();
    assert_eq!(report["reason"], "goal_not_met");
    assert_eq!(
        latest(&store, &task, "LOOP_BROKEN")["action"],
        "delivery_decision"
    );
}

/// The real failed-verification shape (cortex store, `VERIFICATION_FAILED`), with a
/// checkout digest that changes on every attempt.
fn verification_failed(db: &Transaction<'_>, task: &str, attempt: i64) {
    let revision = domain::task_tx(db, task).unwrap().1;
    lifecycle::event_tx(
        db,
        task,
        "VERIFICATION_FAILED",
        json!({"checkout_digest":format!("{attempt:064}"),"checks":[
            {"argv":["scripts/cortex-xtask.sh","test-fast"],"complete":true,"exit_code":1,"failure":null,
             "owner_epoch":1,"receipt_ref":format!("native-command:{attempt:064x}"),"revision":revision,"signal":null},
            {"argv":["bash","-n","scripts/qualify-dev-deb.sh"],"complete":true,"exit_code":0,"failure":null,
             "owner_epoch":1,"receipt_ref":"native-command:d774bf42166b984776eb4","revision":revision,"signal":null}]}),
    )
    .unwrap();
}

/// Resume the owed continuation and accept a fresh plan: what every cycle passes
/// through (`AUTOMATIC_RESUMED`, `PLAN_ACCEPTED`, a new revision).
fn resume_and_plan(db: &Transaction<'_>, task: &str, n: i64) -> Value {
    let pending = automatic::owed(db, task).unwrap().unwrap();
    if pending.evidence["strategy_owner"] == "coordinator"
        && pending.evidence["strategy"] == automatic::TECHNICAL_CONSULTATION
    {
        let used = pending.evidence["loop"]["rungs_used"].as_array().unwrap();
        let next = automatic::STRATEGIES
            .iter()
            .find(|strategy| {
                !used.contains(&json!(strategy))
                    && pending.evidence["available_recovery_strategies"]
                        .as_array()
                        .unwrap()
                        .contains(&json!(strategy))
            })
            .unwrap();
        support::coordinator_selects_strategy(db,task,next,&format!("Use the retained failure to apply the {next} approach before repeating verification.")).unwrap();
    }
    let owed = automatic::owed(db, task).unwrap().unwrap();
    assert!(owed.waiting.is_empty(), "continuation {n} waits");
    automatic::resume_tx(db, task, owed.event).unwrap().unwrap();
    plan::accept_tx(
        db,
        task,
        "coordinator",
        &format!("plan-{n}"),
        &support::with_goal(&test_plan()),
    )
    .unwrap();
    owed.evidence
}

/// Walk the same verification failure over every rung (each cycle resumes and accepts
/// a fresh plan), then stop once more: the consultation finds nothing more and the
/// runtime requests a concrete delivery decision. Returns its evidence.
fn exhaust(s: &Store, task: &str) -> Value {
    let mut strategies = Vec::new();
    for n in 1..=4 {
        s.write(|db| {
            verification_failed(db, task, n);
            domain::stop_tx(db, task, "verification_failed")?;
            let evidence = resume_and_plan(db, task, n);
            strategies.push(evidence["strategy"].as_str().unwrap().to_owned());
            Ok(())
        })
        .unwrap();
    }
    // The window survived AUTOMATIC_RESUMED, PLAN_ACCEPTED and new revisions.
    assert_eq!(
        strategies,
        ["repair", "escalate_route", "consult", "reassign"]
    );
    s.write(|db| {
        verification_failed(db, task, 5);
        assert_eq!(
            domain::stop_tx(db, task, "verification_failed")?,
            TaskState::Recovering
        );
        assert_eq!(
            support::coordinator_asks_for_recovery(db, task)?,
            TaskState::WaitingUser
        );
        // The task waits without any model call and without an owner question.
        assert!(automatic::owed(db, task)?.is_none());
        let open: i64 = db.query_row(
            "SELECT count(*) FROM pending_questions WHERE task_id=? AND status='open'",
            [task],
            |r| r.get(0),
        )?;
        assert_eq!(open, 0);
        Ok(())
    })
    .unwrap();
    latest(s, task, "OWNER_ROUTING_QUESTION_REQUESTED")["facts"].clone()
}

/// The owner's Resume of a runtime pause.
fn resume_pause(s: &Store, task: &str) {
    s.write(|db| {
        let owner = db.query_row(
            "SELECT owner_ref,epoch FROM task_owners WHERE task_id=?",
            [task],
            |r| {
                Ok(cortex_core::ownership::OwnerEpoch {
                    owner: r.get(0)?,
                    epoch: r.get(1)?,
                })
            },
        )?;
        let version = domain::pause_version_tx(db, task)?;
        domain::owner_pause_tx(
            db,
            task,
            &owner,
            &format!("resume-{version}"),
            true,
            version,
        )?;
        Ok(())
    })
    .unwrap();
}

#[test]
fn the_same_stop_walks_every_rung_then_requests_a_delivery_decision() {
    let (_p, s, task) = start();
    // The owner works in Russian.
    s.write(|db| {
        lifecycle::event_tx(
            db,
            &task,
            "NATIVE_TASK_SETTINGS",
            json!({"settings":{"language":"ru"}}),
        )?;
        Ok(())
    })
    .unwrap();
    let report = exhaust(&s, &task);
    assert!(report["tried"].to_string().contains("более сильная модель"));
    assert_eq!(report["reason"], "verification_failed");
    let broken = latest(&s, &task, "LOOP_BROKEN");
    assert_eq!(broken["action"], "delivery_decision");
    assert_eq!(broken["count"], 5);
    assert_eq!(
        broken["rungs_used"],
        json!(["repair", "escalate_route", "consult", "reassign"])
    );
    assert_eq!(count(&s, &task, "USER_QUESTION_REQUESTED"), 0);
    assert_eq!(count(&s, &task, "OWNER_TASK_PAUSED"), 0);
    s.write(|db| {
        support::answer_delivery_input(db, &task)?;
        assert_eq!(domain::task_tx(db, &task)?.0, TaskState::Planning);
        assert!(automatic::owed(db, &task)?.is_none());
        plan::accept_tx(
            db,
            &task,
            "coordinator",
            "plan-9",
            &support::with_goal(&test_plan()),
        )?;
        Ok(())
    })
    .unwrap();
    let mut strategies = Vec::new();
    for n in 10..14 {
        s.write(|db| {
            verification_failed(db, &task, n);
            domain::stop_tx(db, &task, "verification_failed")?;
            strategies.push(resume_and_plan(db, &task, n)["strategy"].clone());
            Ok(())
        })
        .unwrap();
    }
    assert_eq!(
        strategies,
        ["repair", "escalate_route", "consult", "reassign"]
    );
    s.write(|db| {
        verification_failed(db, &task, 14);
        domain::stop_tx(db, &task, "verification_failed")?;
        assert_eq!(
            support::coordinator_asks_for_recovery(db, &task)?,
            TaskState::WaitingUser
        );
        Ok(())
    })
    .unwrap();
    assert_eq!(count(&s, &task, "OWNER_ROUTING_QUESTION_REQUESTED"), 2);
    assert_eq!(support::count(&s, "pending_questions"), 1);
}

/// A loop whose consultation already granted its bounded retries requests a decision
/// the next time it is exhausted, without another consultation.
#[test]
fn consultation_retries_are_bounded_then_the_delivery_decision_is_staged() {
    let (_p, s, task) = start();
    for n in 1..=4 {
        s.write(|db| {
            verification_failed(db, &task, n);
            domain::stop_tx(db, &task, "verification_failed")?;
            resume_and_plan(db, &task, n);
            Ok(())
        })
        .unwrap();
    }
    s.write(|db| {
        let key: String = db.query_row(
            "SELECT json_extract(payload_json,'$.key') FROM runtime_events WHERE task_id=? AND type='LOOP_OBSERVED' ORDER BY id DESC LIMIT 1",
            [&task],
            |r| r.get(0),
        )?;
        for _ in 0..automatic::CONSULTATION_RETRY_LIMIT {
            lifecycle::event_tx(db, &task, "AUTOMATIC_TECHNICAL_CONSULTATION_SETTLED",
                json!({"continuation_event":0,"admission":0,"decision":"retry","loop_key":key}))?;
        }
        verification_failed(db, &task, 5);
        assert_eq!(domain::stop_tx(db, &task, "verification_failed")?, TaskState::WaitingUser);
        assert!(automatic::owed(db, &task)?.is_none());
        Ok(())
    })
    .unwrap();
    assert_eq!(
        count(&s, &task, "AUTOMATIC_TECHNICAL_CONSULTATION_STARTED"),
        3
    );
    let report = latest(&s, &task, "OWNER_ROUTING_QUESTION_REQUESTED")["facts"].clone();
    assert_eq!(
        report["consultation"]["retries"],
        automatic::CONSULTATION_RETRY_LIMIT
    );
}

#[test]
fn fresh_diagnoses_alone_cannot_keep_a_stalled_coordinator_running() {
    let guidance = [
        "Use the retained reports to identify the missing outcome before scheduling further work.",
        "Check the recorded failure against the verification inputs and isolate the failing step.",
    ];
    for (reason, rungs) in [
        ("coordinator_no_progress_limit", 2),
        ("native_turn_degenerate", 3),
    ] {
        let (_p, store, task) = start();
        store
            .write(|db| {
                for n in 1..=rungs {
                    domain::stop_tx(db, &task, reason)?;
                    resume_and_plan(db, &task, n);
                }
                for (index, diagnosis) in guidance.iter().enumerate() {
                    domain::stop_tx(db, &task, reason)?;
                    let pending = automatic::owed(db, &task)?.unwrap();
                    assert!(automatic::consultation_is_coordinator_recovery(
                        &pending.evidence
                    ));
                    support::coordinator_retries_with_guidance(db, &task, diagnosis)?;
                    let evidence = resume_and_plan(db, &task, rungs + index as i64 + 1);
                    assert_eq!(evidence["consultation_guidance"], *diagnosis);
                }
                assert_eq!(domain::stop_tx(db, &task, reason)?, TaskState::WaitingUser);
                assert!(automatic::owed(db, &task)?.is_none());
                Ok(())
            })
            .unwrap();
        let report = latest(&store, &task, "OWNER_ROUTING_QUESTION_REQUESTED")["facts"].clone();
        assert_eq!(report["reason"], reason);
        assert_eq!(
            report["consultation"]["retries"],
            automatic::CONSULTATION_RETRY_LIMIT
        );
        assert_eq!(count(&store, &task, "USER_QUESTION_REQUESTED"), 0);
        store
            .write(|db| {
                support::answer_delivery_input(db, &task)?;
                assert_eq!(domain::task_tx(db, &task)?.0, TaskState::Planning);
                assert!(automatic::owed(db, &task)?.is_none());
                domain::stop_tx(db, &task, reason)?;
                assert_eq!(
                    automatic::owed(db, &task)?.unwrap().evidence["loop"]["count"],
                    1
                );
                Ok(())
            })
            .unwrap();
    }
}

#[test]
fn a_different_failure_and_the_owners_steering_start_the_ladder_again() {
    let (_p, s, task) = start();
    s.write(|db| {
        verification_failed(db, &task, 1);
        domain::stop_tx(db, &task, "verification_failed")?;
        assert_eq!(resume_and_plan(db, &task, 1)["strategy"], "repair");
        // Another failure has its own fingerprint and its own first rung.
        domain::stop_tx(db, &task, "coordinator_no_progress_limit")?;
        support::coordinator_selects_strategy(
            db,
            &task,
            "consult",
            "Check the missing plan against the recorded worker scope.",
        )?;
        assert_eq!(resume_and_plan(db, &task, 2)["strategy"], "consult");
        verification_failed(db, &task, 3);
        domain::stop_tx(db, &task, "verification_failed")?;
        assert_eq!(resume_and_plan(db, &task, 3)["strategy"], "escalate_route");
        lifecycle::event_tx(
            db,
            &task,
            "USER_STEERING",
            json!({"text":"Use the other API"}),
        )?;
        verification_failed(db, &task, 4);
        domain::stop_tx(db, &task, "verification_failed")?;
        assert_eq!(resume_and_plan(db, &task, 4)["strategy"], "repair");
        Ok(())
    })
    .unwrap();
}

#[test]
fn a_rung_whose_routes_would_not_change_is_skipped() {
    let (_p, s, task) = start();
    s.write(|db| {
        verification_failed(db, &task, 1);
        domain::stop_tx(db, &task, "verification_failed")?;
        assert_eq!(resume_and_plan(db, &task, 1)["strategy"], "repair");
        // Every worker of the failed revision already ran escalated (real
        // `NATIVE_ROUTE_SELECTED` decision shape): escalating again changes nothing.
        let revision = domain::task_tx(db, &task)?.1;
        lifecycle::event_tx(
            db,
            &task,
            "NATIVE_ROUTE_SELECTED",
            json!({"assignment_ref":"a1","node":"work","revision":revision,"engine":"claude-agent-acp",
                "decision":{"basis":"rank","candidates":[{"route":"claude-agent-acp/fable"},{"route":"codex-acp/gpt-6.2-astra"}],
                    "chosen":"claude-agent-acp/fable","escalated":true,"role":"backend-dev"}}),
        )?;
        verification_failed(db, &task, 2);
        domain::stop_tx(db, &task, "verification_failed")?;
        assert_eq!(resume_and_plan(db, &task, 2)["strategy"], "consult");
        Ok(())
    })
    .unwrap();
    assert_eq!(count(&s, &task, "AUTOMATIC_CONSULTATION_REQUESTED"), 1);
}

#[test]
fn a_review_dead_end_that_repeats_across_resumes_takes_reassign() {
    let (_p, s, task) = start();
    let dead_end = |item: &str| {
        s.write(|db| {
            let revision = domain::task_tx(db, &task)?.1;
            lifecycle::event_tx(
                db,
                &task,
                "REVIEW_DEAD_END_ROUTED",
                json!({"review":"_review_1","revision":revision,"report_ref":"r","verdict":"INCOMPLETE","blocked":[
                    {"item":item,"blocker":"tool_unavailable","reason":"cannot read it"},
                    {"item":"src/api.rs","blocker":"other_role_work","reason":"the backend role owns it"}]}),
            )?;
            domain::stop_tx(db, &task, "review_incomplete")?;
            let owed = automatic::owed(db, &task)?.unwrap();
            if owed.evidence["strategy_owner"] == "coordinator" {
                support::coordinator_selects_strategy(db,&task,"reassign","The retained unread review part requires a different decomposition.")?;
            }
            let owed=automatic::owed(db,&task)?.unwrap();
            let strategy = owed.evidence["strategy"].clone();
            resume_and_plan(db, &task, revision);
            Ok(strategy)
        })
        .unwrap()
    };
    assert_eq!(dead_end("assets/font.css (embedded base64)"), "repair");
    // AUTOMATIC_RESUMED in between no longer hides the repeat (defect: the dead end
    // count reset at every resume and `reassign` never fired).
    assert_eq!(dead_end("assets/font.css: lines too long"), "reassign");
    assert_eq!(count(&s, &task, "AUTOMATIC_PAUSED"), 0);
}

#[test]
fn owner_pauses_and_restarts_take_no_rung_and_resume_on_the_current_rung() {
    let (_p, s, task) = start();
    s.write(|db| {
        verification_failed(db, &task, 1);
        domain::stop_tx(db, &task, "verification_failed")?;
        resume_and_plan(db, &task, 1);
        verification_failed(db, &task, 2);
        domain::stop_tx(db, &task, "verification_failed")?;
        assert_eq!(resume_and_plan(db, &task, 2)["strategy"], "escalate_route");
        // Youtube 35448-35456: the owner paused during verification; the command's
        // outcome became unknown and the resumed task was stopped for it.
        lifecycle::event_tx(
            db,
            &task,
            "OWNER_TASK_PAUSED",
            json!({"blocker":null,"previous":"VERIFYING","questionIds":[],"resumeState":"VERIFYING","waitIds":[]}),
        )?;
        lifecycle::event_tx(
            db,
            &task,
            "NATIVE_RECOVERY_REQUIRED",
            json!({"previous":"PAUSED","reason":"native_verification_outcome_unknown","replayed":false}),
        )?;
        domain::stop_tx(db, &task, "native_verification_outcome_unknown")?;
        let owed = automatic::owed(db, &task)?.unwrap();
        assert_eq!(owed.evidence["class"], "infrastructure");
        assert_eq!(owed.evidence["infrastructure"], "owner_paused");
        assert_eq!(owed.evidence["strategy"], "escalate_route");
        assert_eq!(owed.evidence["count"], 2);
        assert_eq!(owed.evidence["switch_coordinator"], false);
        resume_and_plan(db, &task, 3);
        // A service restart (cortex 288531-288538): same rung, no new one.
        lifecycle::event_tx(
            db,
            &task,
            "NATIVE_RECOVERY_REQUIRED",
            json!({"code":"storage_unavailable","reason":"native_recovery_failed","replayed":false}),
        )?;
        domain::stop_tx(db, &task, "native_session_outcome_unknown")?;
        let owed = automatic::owed(db, &task)?.unwrap();
        assert_eq!(owed.evidence["infrastructure"], "runtime_restart");
        assert_eq!(owed.evidence["strategy"], "escalate_route");
        resume_and_plan(db, &task, 4);
        // The owner stopped a worker: no rung either.
        domain::stop_tx(db, &task, "worker_stopped_by_owner")?;
        assert_eq!(
            automatic::owed(db, &task)?.unwrap().evidence["infrastructure"],
            "owner_paused"
        );
        resume_and_plan(db, &task, 5);
        // The ladder then continues where it was.
        verification_failed(db, &task, 6);
        domain::stop_tx(db, &task, "verification_failed")?;
        assert_eq!(resume_and_plan(db, &task, 6)["strategy"], "consult");
        Ok(())
    })
    .unwrap();
    let rungs: i64 = s
        .read(|db| {
            Ok(db.query_row(
                "SELECT count(*) FROM runtime_events WHERE task_id=? AND type='AUTOMATIC_CONTINUATION'
                   AND json_extract(payload_json,'$.class')='technical'",
                [&task],
                |r| r.get(0),
            )?)
        })
        .unwrap();
    assert_eq!(rungs, 5);
    let projection = s
        .read(|db| automatic::projection(db, &task))
        .unwrap()
        .unwrap();
    assert_eq!(projection["continuationCount"], 3);
}

#[test]
fn the_same_interruption_repeating_without_progress_is_waited_out_by_the_runtime() {
    let (_p, s, task) = start();
    s.write(|db| {
        for n in 1..=2 {
            domain::stop_tx(db, &task, "native_service_interrupted")?;
            resume_and_plan(db, &task, n);
        }
        domain::stop_tx(db, &task, "native_service_interrupted")?;
        let owed = automatic::owed(db, &task)?.unwrap();
        assert_eq!(owed.evidence["pause_kind"], "infrastructure");
        assert_eq!(owed.waiting.len(), 1);
        assert!(automatic::resume_tx(db, &task, owed.event)?.is_none());
        // Once the wait elapsed the runtime resumes it itself, on the same rung.
        db.execute(
            "UPDATE runtime_events SET payload_json=json_set(payload_json,'$.not_before',0) WHERE id=?",
            [owed.event],
        )?;
        let owed = automatic::owed(db, &task)?.unwrap();
        assert!(owed.waiting.is_empty());
        assert_eq!(owed.evidence["strategy"], "repair");
        assert!(automatic::resume_tx(db, &task, owed.event)?.is_some());
        assert_eq!(domain::task_tx(db, &task)?.0, TaskState::Planning);
        Ok(())
    })
    .unwrap();
    assert_eq!(
        latest(&s, &task, "LOOP_BROKEN")["action"],
        "infrastructure_wait"
    );
    assert_eq!(count(&s, &task, "AUTOMATIC_CONSULTATION_REQUESTED"), 0);
}

fn finish_interruption_wait(db: &Transaction<'_>, task: &str) -> cortex_core::CoreResult<Value> {
    let owed = automatic::owed(db, task)?.unwrap();
    if !owed.waiting.is_empty() {
        assert!(automatic::resume_tx(db, task, owed.event)?.is_none());
        db.execute(
            "UPDATE runtime_events SET payload_json=json_set(payload_json,'$.not_before',0) WHERE id=?",
            [owed.event],
        )?;
    }
    Ok(automatic::resume_tx(db, task, owed.event)?.unwrap())
}

#[test]
fn real_progress_resets_the_coordinator_interruption_series_but_plan_acceptance_does_not() {
    let (_p, s, task) = start();
    let reason = "native_turn_outcome_unknown";
    s.write(|db| {
        for n in 1..=7 {
            assert_eq!(domain::stop_tx(db, &task, reason)?, TaskState::Recovering);
            let evidence = finish_interruption_wait(db, &task)?;
            assert_eq!(evidence["loop"]["count"], n);
            if n >= 3 {
                assert_eq!(evidence["pause_kind"], "infrastructure");
            }
            plan::accept_tx(
                db,
                &task,
                "coordinator",
                &format!("plan-{n}"),
                &support::with_goal(&test_plan()),
            )?;
        }
        lifecycle::event_tx(
            db,
            &task,
            "TASK_PROGRESS",
            json!({"kind":"node_completed","node":"work"}),
        )?;
        for n in 1..=3 {
            assert_eq!(domain::stop_tx(db, &task, reason)?, TaskState::Recovering);
            let evidence = finish_interruption_wait(db, &task)?;
            assert_eq!(evidence["loop"]["count"], n);
            assert_eq!(evidence["loop"]["breaks"], 0);
            if n == 3 {
                assert_eq!(evidence["backoff_seconds"], 300);
            } else {
                assert!(evidence["pause_kind"].is_null());
            }
        }
        Ok(())
    })
    .unwrap();
    assert_eq!(count(&s, &task, "USER_QUESTION_REQUESTED"), 0);
}

#[test]
fn coordinator_interruption_evidence_reaches_automatic_replanning_without_a_question() {
    for language in ["ru", "en"] {
        let (_p, s, task) = start();
        let reason = "native_turn_outcome_unknown";
        s.write(|db| {
            lifecycle::event_tx(
                db,
                &task,
                "NATIVE_TASK_SETTINGS",
                json!({"settings":{"language":language}}),
            )?;
            for _ in 0..7 {
                assert_eq!(domain::stop_tx(db, &task, reason)?, TaskState::Recovering);
                finish_interruption_wait(db, &task)?;
            }
            assert_eq!(domain::stop_tx(db, &task, reason)?, TaskState::Recovering);
            assert_eq!(
                support::coordinator_repairs_recovery(db, &task)?,
                TaskState::Recovering
            );
            Ok(())
        })
        .unwrap();
        let report = latest(&s, &task, "AUTOMATIC_CONTINUATION");
        assert_eq!(report["reason"], reason);
        let message = report["recovery_diagnosis"]["stop"]["text"]
            .as_str()
            .unwrap();
        if language == "ru" {
            assert!(
                message.contains("ход координатора был прерван"),
                "{message}"
            );
        } else {
            assert!(
                message.contains("the coordinator's turn was interrupted"),
                "{message}"
            );
        }
        assert!(report["consultation_guidance"]
            .as_str()
            .unwrap()
            .contains("original outcome"));
        assert_eq!(count(&s, &task, "USER_QUESTION_REQUESTED"), 0);
        assert!(s
            .read(|db| automatic::owner_accepted_commands(db, &task))
            .unwrap()
            .is_empty());
    }
}

#[test]
fn repeated_worker_interruptions_keep_cooling_down_past_the_coordinator_boundary() {
    let (_p, s, task) = start();
    s.write(|db| {
        for n in 1..=9 {
            assert_eq!(
                domain::stop_tx(db, &task, "lost_worker_action_outcome_unknown")?,
                TaskState::Recovering
            );
            let evidence = finish_interruption_wait(db, &task)?;
            assert_eq!(evidence["loop"]["count"], n);
            if n >= 8 {
                assert_eq!(evidence["pause_kind"], "infrastructure");
                assert_eq!(evidence["backoff_seconds"], 3600);
            }
        }
        Ok(())
    })
    .unwrap();
    assert_eq!(count(&s, &task, "USER_QUESTION_REQUESTED"), 0);
}

#[test]
fn a_sandbox_that_could_not_be_prepared_is_not_the_workers_failure() {
    let (_p, s, task) = start();
    s.write(|db| {
        plan::accept_tx(db, &task, "coordinator", "plan", &support::with_goal(&test_plan()))?;
        let revision = domain::task_tx(db, &task)?.1;
        lifecycle::event_tx(
            db,
            &task,
            "ASSIGNMENT_CREATED",
            json!({"assignment_ref":"679c77b7","node":"work","revision":revision}),
        )?;
        // Case_Unsealed 25199/25217: the receipt records the sandbox cause; the worker
        // names its tools unavailable.
        lifecycle::event_tx(
            db,
            &task,
            "NATIVE_COMMAND_FINISHED",
            json!({"receipt":{"argv":["python3","-B","approved-recut/source/audit.py"],
                "observation":{"cause":"sandbox_unavailable:git_context_unavailable","complete":false,
                    "exit_code":null,"failure":"command_not_started","launched":false,"outcome":"not_started"}}}),
        )?;
        lifecycle::event_tx(
            db,
            &task,
            "WORKER_FAILED",
            json!({"assignment_ref":"679c77b7","attempt_id":"xa_1","result":{"assignment_outcome":"failed",
                "blocker":{"kind":"tool_unavailable","detail":"After a complete candidate render, the command sandbox repeatedly failed to start both the corrected sample render and full decode/audit."}}}),
        )?;
        assert!(!automatic::node_escalated(db, &task, "work", revision)?);
        // Youtube 21005: the refusal code in the blocker is enough.
        lifecycle::event_tx(
            db,
            &task,
            "ASSIGNMENT_CREATED",
            json!({"assignment_ref":"12a0b253","node":"snap","revision":revision}),
        )?;
        lifecycle::event_tx(
            db,
            &task,
            "WORKER_FAILED",
            json!({"assignment_ref":"12a0b253","result":{"assignment_outcome":"failed",
                "blocker":{"kind":"tool_unavailable","detail":"The command broker refused mkdir with native_command_sandbox_unavailable; no change was made."}}}),
        )?;
        assert!(!automatic::node_escalated(db, &task, "snap", revision)?);
        // A retry of an infrastructure class from the contract does not escalate.
        for class in loop_guard::INFRASTRUCTURE_CLASSES {
            lifecycle::event_tx(
                db,
                &task,
                "ASSIGNMENT_RETRIED",
                json!({"node":"ui","failure_class":class,"revision":revision}),
            )?;
        }
        assert!(!automatic::node_escalated(db, &task, "ui", revision)?);
        // The stop takes no rung.
        domain::stop_tx(db, &task, "worker_failed")?;
        let owed = automatic::owed(db, &task)?.unwrap();
        assert_eq!(owed.evidence["infrastructure"], "sandbox_unavailable");
        Ok(())
    })
    .unwrap();
    assert_eq!(
        s.read(|db| automatic::projection(db, &task))
            .unwrap()
            .unwrap()["continuationCount"],
        0
    );
}

/// A review of `revision` that ended INCOMPLETE on dead ends, as `review::advance_tx`
/// leaves it before its stop.
fn incomplete_review(db: &Transaction<'_>, task: &str, revision: i64, blocked: Value) {
    db.execute(
        "UPDATE runtime_tasks SET state='REVIEWING',revision=?,plan_json=? WHERE task_id=?",
        (revision, test_plan().to_string(), task),
    )
    .unwrap();
    let not_covered = blocked.clone();
    let result = json!({"verdict":"INCOMPLETE","report_ref":format!("r{revision}"),"checks":[],
        "project_digest":"a".repeat(64),"not_covered":not_covered});
    db.execute(
        "INSERT INTO runtime_nodes VALUES (?,?,'_review_1','worker-code-reviewer','Review','[]','[]','review','completed',?,?)",
        (task, revision, format!("rv{revision}"), result.to_string()),
    )
    .unwrap();
    lifecycle::event_tx(
        db,
        task,
        "REVIEW_DEAD_END_ROUTED",
        json!({"review":"_review_1","revision":revision,"report_ref":format!("r{revision}"),
            "verdict":"INCOMPLETE","blocked":blocked}),
    )
    .unwrap();
}

#[test]
fn a_review_dead_end_on_every_rung_requests_input_and_is_never_verified() {
    let (_p, s, task) = start();
    let blocked = json!([
        {"blocker":"other_role_work","item":"channels/data/generated-index.json (66 KB generated)","reason":"generated by the build role"},
        {"blocker":"tool_unavailable","item":"assets/cover.png","reason":"image"}]);
    s.write(|db| {
        for n in 1..=4i64 {
            incomplete_review(db, &task, 10 + n, blocked.clone());
            domain::stop_tx(db, &task, "review_incomplete")?;
            resume_and_plan(db, &task, n);
        }
        incomplete_review(db, &task, 20, blocked.clone());
        // Every strategy met the same dead end: the review is not disclosed by the
        // runtime, verification does not run, and the runtime requests a decision.
        assert_eq!(
            domain::stop_tx(db, &task, "review_incomplete")?,
            TaskState::Recovering
        );
        assert_eq!(
            support::coordinator_asks_for_recovery(db, &task)?,
            TaskState::WaitingUser
        );
        Ok(())
    })
    .unwrap();
    assert_eq!(
        latest(&s, &task, "LOOP_BROKEN")["action"],
        "delivery_decision"
    );
    assert_eq!(count(&s, &task, "REVIEW_LIMIT_DISCLOSED"), 0);
    assert_eq!(
        count(&s, &task, "VERIFICATION_PASSED") + count(&s, &task, "VERIFICATION_FAILED"),
        0
    );
    let report = latest(&s, &task, "OWNER_ROUTING_QUESTION_REQUESTED")["facts"].clone();
    assert_eq!(report["reason"], "review_incomplete");
}

/// Insert the executing node `work` of `revision` beside its review.
fn work_node(db: &Transaction<'_>, task: &str, revision: i64) {
    db.execute(
        "INSERT INTO runtime_nodes VALUES (?,?,'work','worker-backend-dev','Correct the implementation','[]','[\"src\"]','execution','completed',?,?)",
        (task, revision, format!("w{revision}"),
            json!({"report_ref":format!("w{revision}"),"checks":[],"objective_status":"complete"}).to_string()),
    )
    .unwrap();
}

#[test]
fn an_incomplete_review_with_an_unowned_finding_goes_to_the_coordinator() {
    let (_p, s, task) = start();
    s.write(|db| {
        db.execute(
            "UPDATE runtime_tasks SET state='REVIEWING',revision=5,plan_json=?,review_cycle=1 WHERE task_id=?",
            (support::with_goal(&test_plan()).to_string(), &task),
        )?;
        work_node(db, &task, 5);
        let result = json!({"verdict":"INCOMPLETE","report_ref":"r5","checks":[],"project_digest":"a".repeat(64),
            "not_covered":[{"item":"assets/cover.png","blocker":"tool_unavailable","reason":"image"}],
            "findings":[{"node":"work","files":["src/lib.rs","docs/api.md"],"fix":"Keep the interface and its documentation in step","cross_cutting":true}]});
        db.execute(
            "INSERT INTO runtime_nodes VALUES (?,5,'_review_1','worker-code-reviewer','Review','[\"work\"]','[]','review','completed','rv5',?)",
            (&task, result.to_string()),
        )?;
        lifecycle::review::advance_tx(db, &task)?;
        assert_eq!(domain::task_tx(db, &task)?.0, TaskState::Recovering);
        Ok(())
    })
    .unwrap();
    let requested = latest(&s, &task, "REVIEW_CHANGES_REQUESTED");
    assert_eq!(requested["fallback"], "cross_cutting_unassigned");
    assert_eq!(requested["unowned_files"], json!(["docs/api.md"]));
    assert_eq!(requested["report_ref"], "r5");
    assert_eq!(requested["fixes"], json!([]));
    assert_eq!(count(&s, &task, "REVIEW_DEAD_END_ROUTED"), 0);
    assert_eq!(count(&s, &task, "REVIEW_LIMIT_DISCLOSED"), 0);
}

#[test]
fn unreachable_review_parts_get_one_narrow_follow_up_then_the_owner_decides() {
    let (_p, s, task) = start();
    let unreachable =
        json!([{"item":"assets/cover.png","blocker":"tool_unavailable","reason":"image"}]);
    s.write(|db| {
        db.execute(
            "UPDATE runtime_tasks SET state='REVIEWING',revision=5,plan_json=?,review_cycle=1 WHERE task_id=?",
            (support::with_goal(&test_plan()).to_string(), &task),
        )?;
        work_node(db, &task, 5);
        let result = json!({"verdict":"INCOMPLETE","report_ref":"r5","checks":[],"project_digest":"a".repeat(64),
            "not_covered":unreachable});
        db.execute(
            "INSERT INTO runtime_nodes VALUES (?,5,'_review_1','worker-code-reviewer','Review','[\"work\"]','[]','review','completed','rv5',?)",
            (&task, result.to_string()),
        )?;
        lifecycle::review::advance_tx(db, &task)?;
        // A follow-up review narrowed to the unreachable part, still reviewing.
        assert_eq!(domain::task_tx(db, &task)?.0, TaskState::Reviewing);
        let (objective, status): (String, String) = db.query_row(
            "SELECT objective,status FROM runtime_nodes WHERE task_id=? AND revision=5 AND node_id='_review_2'",
            [&task],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        assert_eq!(status, "pending");
        assert!(objective.contains("assets/cover.png") && objective.contains("different approach"), "{objective}");
        // The follow-up meets the same dead end: the owner decides, not the runtime.
        db.execute(
            "UPDATE runtime_nodes SET status='completed',assignment_ref='rv5b',result_json=? WHERE task_id=? AND node_id='_review_2'",
            (json!({"verdict":"INCOMPLETE","report_ref":"r5b","checks":[],"project_digest":"a".repeat(64),
                "not_covered":unreachable}).to_string(), &task),
        )?;
        lifecycle::review::advance_tx(db, &task)?;
        assert_ne!(domain::task_tx(db, &task)?.0, TaskState::Verifying);
        Ok(())
    })
    .unwrap();
    let rerun = latest(&s, &task, "REVIEW_RERUN");
    assert_eq!(
        (rerun["review"].as_str(), rerun["rerun"].as_str()),
        (Some("_review_1"), Some("_review_2"))
    );
    let routed = latest(&s, &task, "REVIEW_DEAD_END_ROUTED");
    assert_eq!(routed["blocked"][0]["blocker"], "owner_decision");
    assert_eq!(
        latest(&s, &task, "AUTOMATIC_CONTINUATION")["strategy"],
        "ask_owner"
    );
    assert_eq!(count(&s, &task, "REVIEW_LIMIT_DISCLOSED"), 0);
}

#[test]
fn repeated_replans_without_failure_evidence_do_not_escalate() {
    let (_p, s, task) = start();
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
            // A continuation resumed in between (every cycle passes through one).
            lifecycle::event_tx(db, &task, "AUTOMATIC_RESUMED", json!({"stop_event":0}))?;
        }
        let result = domain::propose_replan_tx(
            db,
            &task,
            "coordinator",
            "fourth",
            "replan_request",
            &json!({"reason":"Further repair"}),
        )?;
        assert_eq!(result["decision"], "replan");
        Ok(())
    })
    .unwrap();
}

#[test]
fn repeated_unobservable_project_replans_pause_with_a_report_and_resume_rechecks() {
    let (_p, s, task) = start();
    s.write(|db| {
        plan::accept_tx(
            db,
            &task,
            "coordinator",
            "path-limit-plan",
            &support::with_goal(&test_plan()),
        )?;
        lifecycle::event_tx(
            db,
            &task,
            "NATIVE_DRIVER_STOPPED",
            json!({"reason":"project_unobservable_too_many_paths"}),
        )?;
        assert_eq!(
            domain::stop_tx(db, &task, "project_unobservable_too_many_paths")?,
            TaskState::Recovering
        );
        assert_eq!(
            support::coordinator_asks_for_recovery(db, &task)?,
            TaskState::Paused
        );
        Ok(())
    })
    .unwrap();
    let report = latest(&s, &task, "TASK_PAUSED_BY_RUNTIME");
    let text = report["evidence"]["stop_text"].as_str().unwrap();
    assert!(
        text.contains("Confirmed driver stops: 1")
            || text.contains("Подтверждённых остановок драйвера: 1"),
        "{text}"
    );
    assert_eq!(count(&s, &task, "USER_QUESTION_REQUESTED"), 0);
    // Resume re-checks the stopped phase once, like the former retry answer.
    resume_pause(&s, &task);
    s.write(|db| {
        let owed = automatic::owed(db, &task)?.unwrap();
        assert_eq!(owed.evidence["runtime_pause"], true);
        assert_eq!(owed.evidence["strategy"], "retry_unblocked");
        automatic::resume_tx(db, &task, owed.event)?.unwrap();
        assert_eq!(domain::task_tx(db, &task)?.0, TaskState::PlanReady);
        Ok(())
    })
    .unwrap();
}

#[test]
fn obstacle_resume_reconciles_effects_from_earlier_consultation_attempts() {
    for another_write in [false, true] {
        let (_p, s, task) = start();
        s.write(|db| {
            plan::accept_tx(
                db,
                &task,
                "coordinator",
                "path-limit-plan",
                &support::with_goal(&test_plan()),
            )?;
            let write = |key: &str| {
                db.execute(
                    "INSERT INTO runtime_requests VALUES (?,?,'channel','project_write','-','{}')",
                    (&task, key),
                )
            };
            write("earlier")?;
            domain::stop_tx(db, &task, "project_unobservable_too_many_paths")?;
            support::coordinator_repairs_recovery(db, &task)?;
            assert!(automatic::unknown_effects(db, &task)?.is_empty());
            db.execute(
                "UPDATE runtime_events SET payload_json=json_set(payload_json,'$.not_before',0)
                 WHERE task_id=? AND type='AUTOMATIC_TECHNICAL_CONSULTATION_SETTLED'",
                [&task],
            )?;
            support::coordinator_repairs_recovery(db, &task)?;
            let owed = automatic::owed(db, &task)?.unwrap();
            assert_eq!(owed.evidence["resume_state"], "PLAN_READY");
            assert_eq!(owed.evidence["uncertainty"][0]["request"], "earlier");
            if another_write {
                write("later")?;
            }
            let resumed = automatic::resume_tx(db, &task, owed.event)?.unwrap();
            assert_eq!(domain::task_tx(db, &task)?.0, TaskState::Planning);
            assert_eq!(resumed["uncertainty"][0]["request"], "earlier");
            if another_write {
                assert_eq!(resumed["uncertainty"][1]["request"], "later");
            }
            assert!(automatic::resume_tx(db, &task, owed.event)?.is_none());
            Ok(())
        })
        .unwrap();
    }
}

#[test]
fn repeated_replans_for_one_handoff_require_new_evidence_or_owner_input() {
    let (_p, s, task) = start();
    s.write(|db| {
        for i in 0..3 {
            let assignment = format!("handoff-{i}");
            db.execute(
                "INSERT INTO runtime_nodes VALUES (?,?,?,?,?,?,?,'execution','failed',?,NULL)",
                (&task, i + 1, format!("blocked-{i}"), "worker-general", "Blocked handoff", "[]", format!("[\"scope-{i}\"]"), &assignment),
            )?;
            lifecycle::event_tx(
                db,
                &task,
                "RETURNED_TO_COORDINATOR",
                json!({"handoff":{"role":"worker-general","assignment_ref":assignment,"blocker":{"kind":"other_role_work","detail":format!("the evidence binding remains absent in scope {i}")}}}),
            )?;
            let result = domain::propose_replan_tx(
                db,
                &task,
                "coordinator",
                &format!("same-{i}"),
                "replan_request",
                &json!({"reason":format!("Try the same blocked chain {i}")}),
            )?;
            assert_eq!(result["decision"], "replan");
            domain::settle_recovery_tx(db, &task, TaskState::Planning)?;
            if i == 0 {
                // Repeating the exact same failed handoff is one identity, not a
                // new unit of evidence for the bounded window.
                let duplicate = domain::propose_replan_tx(
                    db,
                    &task,
                    "coordinator",
                    "same-duplicate",
                    "replan_request",
                    &json!({"reason":"Repeat the unchanged handoff"}),
                )?;
                assert_eq!(duplicate["decision"], "replan");
                domain::settle_recovery_tx(db, &task, TaskState::Planning)?;
            }
        }
        let assignment = "handoff-3";
        db.execute(
            "INSERT INTO runtime_nodes VALUES (?,?,?,?,?,?,?,'execution','failed',?,NULL)",
            (&task, 4, "blocked-3", "worker-general", "Blocked handoff", "[]", "[\"scope-3\"]", assignment),
        )?;
        lifecycle::event_tx(
            db,
            &task,
            "RETURNED_TO_COORDINATOR",
            json!({"handoff":{"role":"worker-general","assignment_ref":assignment,"blocker":{"kind":"other_role_work","detail":"the evidence binding remains absent in scope 3"}}}),
        )?;
        let waiting = domain::propose_replan_tx(
            db,
            &task,
            "coordinator",
            "same-fourth",
            "replan_request",
            &json!({"reason":"The wording changed, but the handoff did not"}),
        )?;
        assert_eq!(waiting["state"], "RECOVERING");
        assert_eq!(waiting["decision"], "technical_consultation");
        assert_eq!(support::coordinator_repairs_recovery(db, &task)?, TaskState::Recovering);
        assert!(waiting["question_id"].is_null());
        assert_eq!(db.query_row("SELECT count(*) FROM pending_questions WHERE task_id=? AND status='open'", [&task], |r|r.get::<_,i64>(0))?, 0);
        // A grounded technical diagnosis returns to planning without a generic
        // owner authorization. Different factual bindings still reset the guard.
        let owed = automatic::owed(db, &task)?.expect("resume must owe a continuation");
        automatic::resume_tx(db, &task, owed.event)?.expect("resume must continue");
        assert_eq!(domain::task_tx(db, &task)?.0, TaskState::Planning);
        // A different factual binding is also new evidence, even with the same
        // worker role and broad blocker class.
        db.execute(
            "INSERT INTO runtime_nodes VALUES (?,?,?,?,?,?,?,'execution','failed',?,NULL)",
            (&task, 5, "blocked-4", "worker-general", "Blocked handoff", "[]", "[\"different-scope\"]", "handoff-4"),
        )?;
        lifecycle::event_tx(
            db,
            &task,
            "RETURNED_TO_COORDINATOR",
            json!({"handoff":{"role":"worker-general","assignment_ref":"handoff-4","blocker":{"kind":"other_role_work","detail":"a different evidence binding is now required"}}}),
        )?;
        let accepted = domain::propose_replan_tx(
            db,
            &task,
            "coordinator",
            "new-evidence",
            "replan_request",
            &json!({"reason":"Use the newly available evidence"}),
        )?;
        assert_eq!(accepted["decision"], "replan");
        domain::settle_recovery_tx(db, &task, TaskState::Planning)?;
        db.execute(
            "INSERT INTO runtime_nodes VALUES (?,?,?,?,?,?,?,'execution','failed',?,?)",
            (&task, 6, "blocked-5", "worker-general", "Blocked handoff", "[]", "[\"scope-5\"]", "handoff-5", "{}"),
        )?;
        lifecycle::event_tx(
            db,
            &task,
            "RETURNED_TO_COORDINATOR",
            json!({"handoff":{"role":"worker-general","assignment_ref":"handoff-5","blocker":{"kind":"other_role_work","detail":"awaiting the same binding"}}}),
        )?;
        lifecycle::event_tx(db, &task, "TASK_PROGRESS", json!({"kind":"node_completed","node":"blocked-5"}))?;
        let progress_accept = domain::propose_replan_tx(
            db,
            &task,
            "coordinator",
            "accepted-progress",
            "replan_request",
            &json!({"reason":"Continue after an accepted blocked-node result"}),
        )?;
        assert_eq!(progress_accept["decision"], "replan");
        Ok(())
    })
    .unwrap();
}

#[test]
fn replan_budget_counts_legacy_events_and_ignores_unrelated_progress() {
    let (_p, s, task) = start();
    s.write(|db| {
        // A modern replan with no failed handoff is not evidence for this
        // guard, even though it also lacks handoff fields.
        lifecycle::event_tx(
            db,
            &task,
            "REPLAN_REQUEST_ACCEPTED",
            json!({"operation":"replan_request", "forward_progress": false}),
        )?;
        // These records predate the handoff fields added to accepted replan
        // events. They still represent autonomous replans in this task's
        // current no-owner-input window and must not erase the safety bound.
        lifecycle::event_tx(
            db,
            &task,
            "REPLAN_REQUEST_ACCEPTED",
            json!({"operation":"scope_request", "forward_progress": false}),
        )?;
        for n in 0..3 {
            let assignment = format!("legacy-handoff-{n}");
            db.execute(
                "INSERT INTO runtime_nodes VALUES (?,?,?,?,?,?,?,'execution','failed',?,NULL)",
                (
                    &task,
                    n + 1,
                    format!("blocked-{n}"),
                    "worker-general",
                    "Blocked handoff",
                    "[]",
                    format!("[\"scope-{n}\"]"),
                    &assignment,
                ),
            )?;
            lifecycle::event_tx(
                db,
                &task,
                "RETURNED_TO_COORDINATOR",
                json!({"handoff":{"assignment_ref":assignment,"role":"worker-general"}}),
            )?;
            lifecycle::event_tx(
                db,
                &task,
                "REPLAN_REQUEST_ACCEPTED",
                json!({"operation":"replan_request", "revision": n,
                    "forward_progress": false}),
            )?;
            let return_id: i64 = db.query_row(
                "SELECT max(id) FROM runtime_events WHERE task_id=? AND type='RETURNED_TO_COORDINATOR'",
                [&task],
                |row| row.get(0),
            )?;
            // A modern record for this same return must share the recovered
            // identity rather than double-counting it.
            lifecycle::event_tx(
                db,
                &task,
                "REPLAN_REQUEST_ACCEPTED",
                json!({"operation":"replan_request", "handoff_id": return_id,
                    "forward_progress": false}),
            )?;
        }
        // Progress on an unrelated node is not progress on the failed handoff.
        lifecycle::event_tx(
            db,
            &task,
            "TASK_PROGRESS",
            json!({"kind":"node_completed", "node":"unrelated"}),
        )?;
        let waiting = domain::propose_replan_tx(
            db,
            &task,
            "coordinator",
            "legacy-fourth",
            "replan_request",
            &json!({"reason":"The same unresolved handoff remains"}),
        )?;
        assert_eq!(waiting["state"], "RECOVERING");
        assert_eq!(waiting["decision"], "technical_consultation");
        assert_eq!(support::coordinator_repairs_recovery(db, &task)?, TaskState::Recovering);
        Ok(())
    })
    .unwrap();
}

#[test]
fn legacy_replan_does_not_cross_a_newer_nonfailed_return() {
    let (_p, s, task) = start();
    s.write(|db| {
        for n in 0..2 {
            let assignment = format!("failed-{n}");
            db.execute(
                "INSERT INTO runtime_nodes VALUES (?,?,?,?,?,?,?,'execution','failed',?,NULL)",
                (
                    &task,
                    n + 1,
                    format!("blocked-{n}"),
                    "worker-general",
                    "Blocked handoff",
                    "[]",
                    format!("[\"scope-{n}\"]"),
                    &assignment,
                ),
            )?;
            lifecycle::event_tx(
                db,
                &task,
                "RETURNED_TO_COORDINATOR",
                json!({"handoff":{"assignment_ref":assignment}}),
            )?;
            lifecycle::event_tx(
                db,
                &task,
                "REPLAN_REQUEST_ACCEPTED",
                json!({"operation":"replan_request", "forward_progress":false}),
            )?;
        }
        db.execute(
            "INSERT INTO runtime_nodes VALUES (?,?,?,?,?,?,?,'execution','completed',?,NULL)",
            (
                &task,
                3,
                "completed",
                "worker-general",
                "Completed handoff",
                "[]",
                "[\"scope-completed\"]",
                "completed-return",
            ),
        )?;
        lifecycle::event_tx(
            db,
            &task,
            "RETURNED_TO_COORDINATOR",
            json!({"handoff":{"assignment_ref":"completed-return"}}),
        )?;
        // This legacy event must not walk back across the newer nonfailed
        // return and attach itself to failed-1.
        lifecycle::event_tx(
            db,
            &task,
            "REPLAN_REQUEST_ACCEPTED",
            json!({"operation":"replan_request", "forward_progress":false}),
        )?;
        let assignment = "failed-current";
        db.execute(
            "INSERT INTO runtime_nodes VALUES (?,?,?,?,?,?,?,'execution','failed',?,NULL)",
            (
                &task,
                4,
                "blocked-current",
                "worker-general",
                "Blocked handoff",
                "[]",
                "[\"scope-current\"]",
                assignment,
            ),
        )?;
        lifecycle::event_tx(
            db,
            &task,
            "RETURNED_TO_COORDINATOR",
            json!({"handoff":{"assignment_ref":assignment}}),
        )?;
        let accepted = domain::propose_replan_tx(
            db,
            &task,
            "coordinator",
            "nonfailed-boundary",
            "replan_request",
            &json!({"reason":"Continue with the current failed handoff"}),
        )?;
        assert_eq!(accepted["decision"], "replan");
        Ok(())
    })
    .unwrap();
}

#[test]
fn an_untyped_empty_handoff_does_not_share_a_replan_budget() {
    let (_p, s, task) = start();
    s.write(|db| {
        lifecycle::event_tx(db, &task, "RETURNED_TO_COORDINATOR", json!({"handoff":{}}))?;
        for i in 0..4 {
            let accepted = domain::propose_replan_tx(
                db,
                &task,
                "coordinator",
                &format!("empty-{i}"),
                "replan_request",
                &json!({"reason":format!("No structured blocker {i}")}),
            )?;
            assert_eq!(accepted["decision"], "replan");
            domain::settle_recovery_tx(db, &task, TaskState::Planning)?;
        }
        Ok(())
    })
    .unwrap();
}

/// A review that failed only because another actor kept changing the checkout waits
/// on the runtime's timer and is then run again directly: no rung, no coordinator.
#[test]
fn a_review_ended_by_checkout_drift_is_rerun_without_a_coordinator_turn() {
    let (_p, s, task) = start();
    s.write(|db| {
        db.execute(
            "UPDATE runtime_tasks SET state='REVIEWING',revision=3,plan_json=? WHERE task_id=?",
            (test_plan().to_string(), &task),
        )?;
        db.execute(
            "INSERT INTO runtime_nodes VALUES (?,3,'_review_1','worker-code-reviewer','Review','[]','[]','review','failed','rv3',NULL)",
            [&task],
        )?;
        lifecycle::event_tx(db, &task, "REVIEW_STARTED", json!({"assignment_ref":"rv3","revision":3}))?;
        // cortex t_bd86114cf610 254951-255263: refusals for a changed revision while
        // another process wrote outside the task's files.
        for _ in 0..2 {
            lifecycle::event_tx(
                db,
                &task,
                "WORKER_RESULT_REFUSED",
                json!({"assignment_ref":"rv3","attempt":"xa_r","channel_id":"ch_r","code":"review_project_revision_changed"}),
            )?;
        }
        domain::stop_tx(db, &task, "review_blocked")?;
        let owed = automatic::owed(db, &task)?.unwrap();
        assert_eq!(owed.evidence["pause_kind"], "obstacle");
        assert_eq!(owed.evidence["resume_state"], "EXECUTING");
        assert_eq!(owed.evidence["resume_review"], "_review_1");
        assert!(!owed.waiting.is_empty());
        let id = owed.waiting[0].as_str().unwrap().to_owned();
        assert!(lifecycle::obstacles::record_recheck_tx(db, &task, &id, false, i64::MAX / 2, "")?);
        let owed = automatic::owed(db, &task)?.unwrap();
        assert!(owed.waiting.is_empty());
        let evidence = automatic::resume_tx(db, &task, owed.event)?.unwrap();
        assert_eq!(evidence["resume"], "execution");
        assert_eq!(domain::task_tx(db, &task)?.0, TaskState::Reviewing);
        let status: String = db.query_row(
            "SELECT status FROM runtime_nodes WHERE task_id=? AND revision=3 AND node_id='_review_1'",
            [&task],
            |r| r.get(0),
        )?;
        assert_eq!(status, "pending");
        Ok(())
    })
    .unwrap();
    assert_eq!(count(&s, &task, "AUTOMATIC_CONTINUATION"), 0);
    assert_eq!(count(&s, &task, "LOOP_OBSERVED"), 0);
}

#[test]
fn exhausted_delivery_accepts_one_grounded_change_then_requires_a_real_input() {
    use cortex_core::{channels, lifecycle::question_routing as routing, ownership::OwnerEpoch};
    let (_p, s, task) = start();
    exhaust(&s, &task);
    s.write(|db| {
        let owner = db.query_row(
            "SELECT owner_ref,epoch FROM task_owners WHERE task_id=?",
            [&task],
            |r| {
                Ok(OwnerEpoch {
                    owner: r.get(0)?,
                    epoch: r.get(1)?,
                })
            },
        )?;
        let issue = |request: &routing::Consultation| {
            let channel = channels::issue_tx(
                db,
                &task,
                &owner,
                channels::Principal::TechnicalRecovery {
                    request: &request.key,
                    action: request.action,
                },
            )?;
            channels::bind_session_tx(db, &channel, &format!("delivery-{}", request.key))?;
            let identity = channels::authenticate(db, &channel.channel_id, channel.secret(), true)?;
            Ok::<_, cortex_core::CoreError>((channel, identity))
        };
        let request = routing::begin(db, &task, &owner)?.unwrap();
        assert_eq!(request.action, "retry");
        assert_eq!(request.packet["facts"]["retry"], true);
        let reference = request.packet["facts"]["references"][0].as_str().unwrap();
        let (channel, identity) = issue(&request)?;
        for reason in [
            "Try again",
            "Use a different approach without citing any evidence",
        ] {
            let result = channels::record_technical_recovery_tx(
                db,
                &identity,
                &channel.channel_id,
                &json!({"decision":"retry","reason":reason}),
            );
            assert_eq!(result.unwrap_err().code(), "consultation_same_approach");
        }
        let proposal = format!(
            "Use the newly supplied offline fixtures to isolate the failed check {reference}."
        );
        channels::record_technical_recovery_tx(
            db,
            &identity,
            &channel.channel_id,
            &json!({"decision":"retry","reason":proposal}),
        )?;
        channels::revoke_tx(db, &channel.channel_id)?;
        db.execute(
            "UPDATE delegation_provisioning SET status='terminated' WHERE channel_id=?",
            [&channel.channel_id],
        )?;
        routing::settle(db, &task, &owner, &request.key, "retry")?;
        routing::settle(db, &task, &owner, &request.key, "retry")?;
        let owed = automatic::owed(db, &task)?.unwrap();
        assert_eq!(owed.evidence["consultation_guidance"], proposal);
        automatic::resume_tx(db, &task, owed.event)?.unwrap();
        plan::accept_tx(
            db,
            &task,
            "coordinator",
            "changed",
            &support::with_goal(&test_plan()),
        )?;
        verification_failed(db, &task, 6);
        domain::stop_tx(db, &task, "verification_failed")?;
        if automatic::owed(db, &task)?.is_some() {
            support::coordinator_asks_for_recovery(db, &task)?;
        }
        let request = routing::begin(db, &task, &owner)?.unwrap();
        assert_eq!(request.action, "ask_owner");
        assert_eq!(request.packet["facts"]["retry"], false);
        let (channel, identity) = issue(&request)?;
        let ask = |text: &str, choice: &str| {
            json!({"decision":"ask_owner","reason":"The offline fixture is not available.",
            "question":{"text":text,"options":[
                {"action":"specify_input","label":choice},
                {"action":"clarify_scope","label":"Use the documented local sample format"}]}})
        };
        let menu = channels::record_technical_recovery_tx(
            db,
            &identity,
            &channel.channel_id,
            &ask("How should recovery continue?", "Retry now"),
        );
        assert_eq!(menu.unwrap_err().code(), "owner_question_process_matter");
        channels::record_technical_recovery_tx(
            db,
            &identity,
            &channel.channel_id,
            &ask(
                "Which input format does the local fixture need?",
                "Provide the partner export format",
            ),
        )?;
        channels::revoke_tx(db, &channel.channel_id)?;
        routing::settle(db, &task, &owner, &request.key, "ask_owner")?;
        assert_eq!(domain::task_tx(db, &task)?.0, TaskState::WaitingUser);
        let id: String = db.query_row(
            "SELECT id FROM pending_questions WHERE task_id=? AND status='open'",
            [&task],
            |r| r.get(0),
        )?;
        assert!(lifecycle::waits::answer_tx(
            db,
            &task,
            &id,
            "Use a JSON array with local fixtures.",
            "text",
            None
        )?);
        assert_eq!(domain::task_tx(db, &task)?.0, TaskState::Planning);
        assert!(automatic::owner_accepted_commands(db, &task)?.is_empty());
        Ok(())
    })
    .unwrap();
    assert_eq!(count(&s, &task, "DELIVERY_APPROACH_SELECTED"), 1);
    assert_eq!(count(&s, &task, "NATIVE_COORDINATOR_RELAUNCH_REQUIRED"), 1);
    assert_eq!(count(&s, &task, "VERIFICATION_PASSED"), 0);
}

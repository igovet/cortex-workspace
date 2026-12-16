mod support;
use cortex_core::{
    lifecycle::{
        self, completion::*, domain::*, reconciliation::*, skill_proposals, waits, TaskMachine,
    },
    ownership::OwnerEpoch,
    ports::CommandObservation,
    CoreError, Store,
};
use serde_json::{json, Value};
use support::*;
fn setup() -> (Project, Store, OwnerEpoch, EvidenceSnapshot) {
    let e = EvidenceSnapshot {
        project_digest: Some("a".repeat(64)),
        ignored_digest: Some("1".repeat(64)),
        ..Default::default()
    };
    setup_with_baseline(e, None)
}
fn setup_with_baseline(
    e: EvidenceSnapshot,
    prior: Option<&EvidenceSnapshot>,
) -> (Project, Store, OwnerEpoch, EvidenceSnapshot) {
    let p = Project::new();
    let s = p.open();
    let o = TaskMachine::new(&s).create("t", "goal", "owner").unwrap();
    s.write(|db|{
        db.execute("UPDATE runtime_tasks SET state='PLAN_READY',revision=1,plan_json=? WHERE task_id='t'",
            [json!({"verification":[["true"]],"tasks":[]}).to_string()])?;
        if let Some(prior) = prior {
            db.execute("INSERT INTO runtime_requests VALUES ('t','prior-draft','old-channel','draft_write','digest',?)", [json!({"status":"pending"}).to_string()])?;
            lifecycle::automatic::settle_unknown_effects_tx(db,"t")?;
            execution_baseline_tx(db, "t", prior)?;
            lifecycle::event_tx(db, "t", "TASK_REOPENED", json!({}))?;
            db.execute("UPDATE runtime_tasks SET state='PLAN_READY',revision=2 WHERE task_id='t'", [])?;
        }
        execution_baseline_tx(db,"t",&e)?;
        db.execute("INSERT INTO runtime_nodes VALUES ('t',(SELECT revision FROM runtime_tasks WHERE task_id='t'),'work','worker-backend-dev','Work','[]','[\"src\"]','execution','completed','a',?)",
            [json!({"report_ref":"r","report_digest":"f".repeat(64),"checks":[]}).to_string()])?;
        db.execute("INSERT INTO reports VALUES ('r','t','report','r.md','now')",[])?;
        add_review_tx(db,"t",&e)?;
        Ok(())
    }).unwrap();
    (p, s, o, e)
}
#[test]
fn first_baseline_proves_no_net_checkout_change_only_with_current_verified_completion() {
    let checkout = "a".repeat(64);
    let baseline = || EvidenceSnapshot {
        project_digest: Some(checkout.clone()),
        head: Some("1".repeat(40)),
        ignored_digest: Some("1".repeat(64)),
        ..Default::default()
    };
    for (incomplete, metadata_only, cap_reached, matches_first) in [
        (false, false, false, true),
        (true, false, false, true),
        (false, true, false, true),
        (false, false, true, true),
        (false, false, false, false),
    ] {
        let initial = EvidenceSnapshot {
            project_digest: Some(if matches_first {
                checkout.clone()
            } else {
                "b".repeat(64)
            }),
            incomplete,
            metadata_only,
            cap_reached,
            ..baseline()
        };
        // Exercise a current generation whose own baseline always matches, so
        // prior drift and incomplete initial coverage cannot be hidden by rework.
        let (_p, s, o, mut final_checkout) = setup_with_baseline(baseline(), Some(&initial));
        let ready = |digest: &str| {
            s.read(|db| first_baseline_matches_verified_checkout(db, "t", digest))
                .unwrap()
        };
        assert!(!ready(&checkout));
        final_checkout.artifacts.insert("r".into(), "f".repeat(64));
        verify(&s, &o, &final_checkout, "pass", 0);
        assert!(!ready(&checkout));
        s.write(|db| {
            submit_synthesis_tx(
                db,
                "t",
                &json!({"outcomes":[{"id":"goal","status":"done","evidence":"r"}],"text":"Done"}),
            )?;
            complete_tx(db, "t", &final_checkout)?;
            Ok(())
        })
        .unwrap();
        assert_eq!(
            ready(&checkout),
            matches_first && !incomplete && !metadata_only && !cap_reached
        );
        assert!(!ready(&"c".repeat(64)));
        s.write(|db| {
            lifecycle::event_tx(db, "t", "VERIFICATION_REVISED", json!({}))?;
            Ok(())
        })
        .unwrap();
        assert!(!ready(&checkout));
    }
}
fn verify(s: &Store, o: &OwnerEpoch, e: &EvidenceSnapshot, key: &str, code: i32) {
    s.write(|db| {
        let raw: String = db.query_row(
            "SELECT plan_json FROM runtime_tasks WHERE task_id='t'",
            [],
            |r| r.get(0),
        )?;
        let plan: Value = serde_json::from_str(&raw)?;
        let argv = plan["verification"][0]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s.as_str().unwrap().to_owned())
            .collect::<Vec<_>>();
        retain_check_tx(
            db,
            "t",
            o,
            key,
            &argv,
            &CommandObservation {
                complete: true,
                exit_code: Some(code),
                receipt_ref: key.into(),
            },
            e,
        )?;
        record_verification_tx(db, "t", &[key.into()], e)?;
        Ok(())
    })
    .unwrap();
}
#[test]
fn checkout_drift_after_verification_reaches_the_recovery_capsule() {
    use sha2::{Digest, Sha256};

    let fingerprint = |bytes: &[u8]| format!("{:x}", Sha256::digest(bytes));
    let before = b"reviewed fixture contents";
    let initial = fingerprint(before);
    let mut verified = EvidenceSnapshot {
        project_digest: Some(initial.clone()),
        ignored_digest: Some("1".repeat(64)),
        ..Default::default()
    };
    let (project, store, owner, _) = setup_with_baseline(
        EvidenceSnapshot {
            project_digest: verified.project_digest.clone(),
            ignored_digest: verified.ignored_digest.clone(),
            ..Default::default()
        },
        None,
    );
    let foreign_file = project.0.join("foreign.txt");
    std::fs::write(&foreign_file, before).unwrap();
    verified.artifacts.insert("r".into(), "f".repeat(64));
    verify(&store, &owner, &verified, "pass", 0);
    store
        .write(|db| {
            submit_synthesis_tx(
                db,
                "t",
                &json!({
                    "outcomes":[{"id":"goal","status":"done","evidence":"r"}],"text":"Done"
                }),
            )?;
            Ok(())
        })
        .unwrap();

    // A write outside this task produces no task writer event.
    let after = b"independent writer's fixture contents";
    std::fs::write(&foreign_file, after).unwrap();
    let observed = fingerprint(&std::fs::read(&foreign_file).unwrap());
    verified.project_digest = Some(observed.clone());
    let refused = store
        .write(|db| complete_tx(db, "t", &verified))
        .unwrap_err();
    assert_eq!(refused.code(), "completion_project_revision_changed");
    assert_eq!(refused.to_string(), "completion_project_revision_changed");
    store
        .write(|db| {
            assert_eq!(task_tx(db, "t")?.0, cortex_core::TaskState::Reconciling);
            record_driver_stop_tx(db, "t", &refused)?;
            stop_tx(db, "t", refused.code())?;
            Ok(())
        })
        .unwrap();
    store.read(|db| {
        let classified: String = db.query_row(
            "SELECT payload_json FROM runtime_events WHERE task_id='t' AND type='FAILURE_CLASSIFIED' ORDER BY id DESC LIMIT 1",
            [], |row| row.get(0),
        )?;
        let classified: Value = serde_json::from_str(&classified)?;
        let capsule = cortex_core::recovery_context::snapshot(db, "t")?;
        let drift = &capsule["completion_drift"]["comparison_evidence"];
        assert_eq!(classified["completion_drift"], *drift);
        assert_eq!(drift["comparison"], "binding_vs_completion_snapshot");
        assert_eq!(drift["scope"], "checkout");
        assert_eq!(drift["expected_digest"], initial);
        assert_eq!(drift["observed_digest"], observed);
        assert!(drift["binding_event"].is_i64());
        assert!(drift["verification_event"].is_i64());
        assert!(drift["inputs"].is_null()); // The fixture only retained an aggregate.
        assert!(!capsule.to_string().contains("independent writer's fixture contents"));
        Ok(())
    }).unwrap();
    store
        .write(|db| {
            lifecycle::event_tx(db, "t", "VERIFICATION_REVISED", json!({}))?;
            let capsule = cortex_core::recovery_context::snapshot(db, "t")?;
            assert!(capsule["completion_drift"].is_null());
            Ok(())
        })
        .unwrap();
}

#[test]
fn reconciling_capsule_names_exact_synthesis_gaps_before_submission() {
    use cortex_core::{
        channels::{self, Principal},
        recovery_context::{delivery_tx, generation_tx, snapshot, snapshot_for},
    };
    let (_p, store, owner, evidence) = setup();
    verify(&store, &owner, &evidence, "pass", 0);
    store.write(|db| {
        let checks = json!([
            {"name":"Live β","outcome":"not_run"},
            {"name":"Already covered","outcome":"not_run","command":["true"]},
            {"name":"Already passed","outcome":"passed"},
            {"name":"A".repeat(2200),"outcome":"unverified"}
        ]);
        db.execute(
            "UPDATE runtime_nodes SET result_json=json_set(result_json,'$.checks',json(?),'$.project_digest',?)
             WHERE task_id='t' AND node_id='work'",
            (checks.to_string(), &evidence.project_digest),
        )?;
        let capsule = snapshot(db, "t")?;
        assert_eq!(capsule["required_not_verified"], json!(["Live β"]));
        assert!(capsule["clipping"].as_array().unwrap().iter().any(|row|
            row["section"] == "required_not_verified" && row["omitted"] == 1));
        assert!(snapshot_for(db, "t", Some("a"))?.get("required_not_verified").is_none());
        let channel = channels::issue_tx(db, "t", &owner, Principal::Coordinator)?;
        channels::bind_session_tx(db, &channel, "wire")?;
        generation_tx(db, &channel, "session_open", None)?;
        let (id, body) = delivery_tx(db, &channel)?;
        assert!(body.contains("required_not_verified"));
        db.execute("UPDATE capsule_deliveries SET state='delivery_confirmed' WHERE id=?", [&id])?;
        let (_, reference) = delivery_tx(db, &channel)?;
        assert!(reference.contains(r#"required_not_verified: ["Live β"]"#));
        assert!(reference.contains("names exceeding the budget"));
        db.execute("UPDATE runtime_tasks SET state='PLANNING' WHERE task_id='t'", [])?;
        assert!(snapshot(db, "t")?.get("required_not_verified").is_none());
        Ok(())
    }).unwrap();
}

#[test]
fn synthesis_disclosures_conflicts_and_certified_completion() {
    let (_p, s, o, mut e) = setup();
    e.artifacts.insert("r".into(), "f".repeat(64));
    assert_eq!(
        s.write(|db| submit_synthesis_tx(
            db,
            "t",
            &json!({"outcomes":[{"id":"goal","status":"done","evidence":"r"}],"text":"Too soon"})
        ))
        .unwrap_err()
        .code(),
        "synthesis_not_expected"
    );
    verify(&s, &o, &e, "pass", 0);
    s.write(|db|{db.execute("UPDATE runtime_nodes SET result_json=? WHERE task_id='t'",
        [json!({"report_ref":"r","report_digest":"f".repeat(64),"checks":[{"name":"Live check","outcome":"not_run","blocker":"No owner approval"}]}).to_string()])?;Ok(())}).unwrap();
    let refusal = s
        .write(|db| {
            submit_synthesis_tx(
                db,
                "t",
                &json!({"outcomes":[{"id":"goal","status":"done","evidence":"r"}],"text":"Done",
                "not_verified":[{"item":"Unrecognized item","blocker":"Fixture blocker"}]}),
            )
        })
        .unwrap_err();
    assert!(
        matches!(refusal, cortex_core::CoreError::SynthesisCheckNames {
        code: "synthesis_gaps_undisclosed", missing, unknown,
    } if missing == ["Live check"] && unknown == ["Unrecognized item"])
    );
    let args = json!({"outcomes":[{"id":"goal","status":"done","evidence":"r"}],"text":"Done","not_verified":[{"item":"Live check","description":"Live behavior","blocker":"Paid call not authorized"}]});
    s.write(|db| {
        let first = submit_synthesis_tx(db, "t", &args)?;
        assert_eq!(submit_synthesis_tx(db, "t", &args)?, first);
        for (path, replacement) in [
            ("/outcomes/0/evidence", "another report"),
            ("/not_verified/0/item", "LIVE CHECK"),
            ("/not_verified/0/blocker", "a different limitation"),
        ] {
            let mut changed = args.clone();
            *changed.pointer_mut(path).unwrap() = json!(replacement);
            assert_eq!(
                submit_synthesis_tx(db, "t", &changed).unwrap_err().code(),
                "synthesis_conflict"
            );
        }
        let (count, evidence): (i64, String) = db.query_row(
            "SELECT count(*), json_extract(payload_json,'$.outcomes[0].evidence')
             FROM runtime_events WHERE task_id='t' AND type='SYNTHESIS_SUBMITTED'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        assert_eq!((count, evidence.as_str()), (1, "r"));
        Ok(())
    })
    .unwrap();
    assert_eq!(
        s.write(|db| submit_synthesis_tx(
            db,
            "t",
            &json!({"outcomes":[{"id":"goal","status":"done","evidence":"r"}],"text":"Different","not_verified":args["not_verified"]})
        ))
        .unwrap_err()
        .code(),
        "synthesis_conflict"
    );
    let mut drift = EvidenceSnapshot {
        project_digest: Some("b".repeat(64)),
        artifacts: e.artifacts.clone(),
        ..Default::default()
    };
    assert_eq!(
        s.write(|db| complete_tx(db, "t", &drift))
            .unwrap_err()
            .code(),
        "completion_project_revision_changed"
    );
    drift.artifacts.clear();
    assert_eq!(
        s.write(|db| complete_tx(db, "t", &drift))
            .unwrap_err()
            .code(),
        "completion_artifact_changed_or_missing"
    );
    s.write(|db| {
        db.execute("INSERT INTO runtime_requests VALUES ('t','ambiguous','channel','draft_write','digest',?)", [json!({"status":"pending"}).to_string()])?;
        Ok(())
    }).unwrap();
    assert_eq!(
        s.write(|db| complete_tx(db, "t", &e)).unwrap_err().code(),
        "completion_effect_unsettled"
    );
    s.write(|db| lifecycle::automatic::settle_unknown_effects_tx(db, "t"))
        .unwrap();
    assert_eq!(
        s.write(|db| complete_tx(db, "t", &e)).unwrap_err().code(),
        "completion_effect_unsettled"
    );
    s.write(|db| {
        db.execute("UPDATE runtime_requests SET result_json=? WHERE request_key='ambiguous'",[json!({"status":"refused","settled":true,"launched":false,"outcome":"not_started","failure":"draft_marker_missing"}).to_string()])?;
        Ok(())
    }).unwrap();
    s.write(|db| complete_tx(db, "t", &e)).unwrap();
}
/// A verification receipt kept only `complete` and `exit_code`, so a timed-out or
/// signalled command reached the coordinator and the owner as a bare "no exit
/// code". The retained cause of the same run now stays with the check.
#[test]
fn legacy_synthesis_replay_cannot_introduce_new_evidence() {
    let project = Project::new();
    let store = project.open();
    TaskMachine::new(&store)
        .create("t", "goal", "owner")
        .unwrap();
    store
        .write(|db| {
            db.execute(
                "UPDATE runtime_tasks SET state='RECONCILING',synthesis='Done' WHERE task_id='t'",
                [],
            )?;
            let text = json!({"text":"Done","not_verified":[]});
            let with_evidence =
                json!({"text":"Done","outcomes":[{"id":"goal","status":"done","evidence":"new"}]});
            for has_event in [false, true] {
                if has_event {
                    lifecycle::event_tx(db, "t", "SYNTHESIS_SUBMITTED", json!({"text":"Done"}))?;
                }
                assert_eq!(submit_synthesis_tx(db, "t", &text)?["recorded"], true);
                assert_eq!(
                    submit_synthesis_tx(db, "t", &with_evidence)
                        .unwrap_err()
                        .code(),
                    "synthesis_conflict"
                );
            }
            Ok(())
        })
        .unwrap();
}

#[test]
fn a_failed_verification_keeps_the_retained_cause_of_its_run() {
    let (_p, s, o, e) = setup();
    s.write(|db| {
        lifecycle::request_tx(db, "t", "native-verifier-output", "out", "native_command_output",
            &json!({"tool_call_ref":"slow"}),
            || Ok(json!({"tool_call_ref":"slow","observation":{"complete":false,"exit_code":null,"failure":"timeout","signal":9}})))?;
        retain_check_tx(db, "t", &o, "slow", &["true".to_owned()],
            &CommandObservation { complete: false, exit_code: None, receipt_ref: "slow".into() }, &e)?;
        record_verification_tx(db, "t", &["slow".into()], &e)?;
        Ok(())
    })
    .unwrap();
    let failed: Value = serde_json::from_str(
        &s.read(|db| {
            Ok(db.query_row(
                "SELECT payload_json FROM runtime_events WHERE type='VERIFICATION_FAILED'",
                [],
                |r| r.get::<_, String>(0),
            )?)
        })
        .unwrap(),
    )
    .unwrap();
    assert_eq!(failed["checks"][0]["failure"], "timeout");
    assert_eq!(failed["checks"][0]["signal"], 9);
    assert_eq!(failed["checks"][0]["exit_code"], Value::Null);
}
#[test]
fn runtime_exact_command_closes_gap_but_unrelated_or_failed_runs_do_not() {
    let (_p, s, o, e) = setup();
    s.write(|db| {
        db.execute(
            "UPDATE runtime_nodes SET result_json=? WHERE task_id='t' AND stage='execution'",
            [json!({"project_digest":e.project_digest,"checks":[
                {"name":"same","outcome":"not_run","command":["true"]},
                {"name":"other","outcome":"not_run","command":["false"]},
                {"name":"unknown","outcome":"unverified","command":["true"],"tool_call_ref":"unknown"},
                {"name":"manual","outcome":"not_run"}
            ]}).to_string()],
        )?;
        Ok(())
    }).unwrap();
    verify(&s, &o, &e, "pass", 0);
    let open = s.read(|db| gaps(db, "t")).unwrap();
    assert!(!open.contains_key("same"));
    assert!(open.contains_key("other"));
    assert!(open.contains_key("unknown"));
    assert!(open.contains_key("manual"));
    let disclosures = json!([
        {"item":"other","blocker":"Unrelated command"},
        {"item":"unknown","blocker":"Unknown execution"},
        {"item":"manual","blocker":"Human observation"},
        {"item":"same","blocker":"Waiting for the runtime"}
    ]);
    assert_eq!(
        s.read(|db| disclosed(db, "t", "Result", &disclosures))
            .unwrap_err()
            .code(),
        "not_verified_not_a_check"
    );
    s.write(|db| {
        db.execute("UPDATE runtime_nodes SET result_json=json_set(result_json,'$.project_digest',?) WHERE task_id='t' AND stage='execution'",
            ["b".repeat(64)])?;
        assert!(gaps(db, "t")?.contains_key("same"));
        db.execute("UPDATE runtime_nodes SET result_json=json_set(result_json,'$.project_digest',?) WHERE task_id='t' AND stage='execution'",
            [e.project_digest.as_deref()])?;
        Ok(())
    }).unwrap();
    s.write(|db| {
        lifecycle::event_tx(
            db,
            "t",
            "VERIFICATION_FAILED",
            json!({"revision":1,"checks":[{"argv":["true"],"complete":true,"exit_code":0}]}),
        )?;
        Ok(())
    })
    .unwrap();
    assert!(s.read(|db| gaps(db, "t")).unwrap().contains_key("same"));
}
#[test]
fn disclosure_labels_use_effective_language() {
    for (setting, goal, expected) in [
        (Some("en"), "Исправить проверку", false),
        (Some("ru"), "Fix the check", true),
        (Some("auto"), "Исправить проверку", true),
        (Some("auto"), "Fix the check", false),
        (None, "Исправить проверку", true),
    ] {
        let (_p, s, _, _) = setup();
        s.write(|db| {
            lifecycle::event_tx(db, "t", "NATIVE_START_ADMITTED", json!({"goal":goal}))?;
            if let Some(language) = setting {
                lifecycle::event_tx(
                    db,
                    "t",
                    "NATIVE_TASK_SETTINGS",
                    json!({"settings":{"language":language}}),
                )?;
            }
            Ok(())
        })
        .unwrap();
        record_checks(&s, &["a"]);
        let gaps = json!([{"item":"a","description":"Exact label","blocker":"Exact reason"}]);
        let body = s
            .read(|db| disclosed(db, "t", "Exact prose", &gaps))
            .unwrap();
        assert_eq!(
            body,
            if expected {
                "Exact prose\n\n## Не проверено\n\n- Exact label — причина: Exact reason"
            } else {
                "Exact prose\n\n## Not verified\n\n- Exact label — blocker: Exact reason"
            },
            "{setting:?}: {goal}",
        );
    }
}
/// Record `names` as unverified checks of the work node: real check gaps.
fn record_checks(s: &Store, names: &[&str]) {
    let checks: Vec<Value> = names
        .iter()
        .map(|n| json!({"name":n,"outcome":"unverified","blocker":"No device"}))
        .collect();
    s.write(|db| {
        db.execute(
            "UPDATE runtime_nodes SET result_json=json_set(result_json,'$.checks',json(?)) WHERE task_id='t' AND node_id='work'",
            [json!(checks).to_string()],
        )?;
        Ok(())
    })
    .unwrap();
}
#[test]
fn localized_single_disclosure_and_heading_refusal() {
    let (_p, s, _, _) = setup();
    record_checks(&s, &["a", "b"]);
    let gaps = json!([{"item":"a","description":"Проверка","blocker":"Нет устройства"},{"item":"b","blocker":"Нет устройства"}]);
    s.write(|db| {
        lifecycle::event_tx(
            db,
            "t",
            "NATIVE_TASK_SETTINGS",
            json!({"settings":{"language":"ru"}}),
        )?;
        Ok(())
    })
    .unwrap();
    let body = s.read(|db| disclosed(db, "t", "Готово", &gaps)).unwrap();
    assert_eq!(body.matches("## Не проверено").count(), 1);
    assert_eq!(body.matches("Нет устройства").count(), 1);
    for text in [
        "Done\n## Not verified\nextra",
        "Done\n## **Что не проверено**",
        "Done\n## Не проверено",
        "Done\nUnverified checks\n---",
    ] {
        assert_eq!(
            s.read(|db| disclosed(db, "t", text, &gaps))
                .unwrap_err()
                .code(),
            "synthesis_disclosure_in_text"
        );
    }
    assert!(s
        .read(|db| disclosed(db, "t", "Example\n```md\n## Not verified\n```", &gaps))
        .is_ok());
    assert_eq!(
        s.read(|db| disclosed(db, "t", "Done", &json!([{"item":"a","blocker":" "}])))
            .unwrap_err()
            .code(),
        "synthesis_blocker_required"
    );
}
#[test]
fn verification_repair_is_idempotent_preserves_review_and_dropped_failures() {
    let (_p, s, o, e) = setup();
    verify(&s, &o, &e, "failed", 1);
    let args = json!({"verification":[["true"]],"request_key":"repair"});
    assert_eq!(
        s.write(|db| submit_verification_tx(db, "t", "coordinator", "repair", &args))
            .unwrap_err()
            .code(),
        "verification_unchanged"
    );
    // The failed observation remains in history. A recorded owner intervention
    // permits one recheck without changing the existing review.
    s.write(|db| {
        lifecycle::event_tx(
            db,
            "t",
            "USER_STEERING",
            json!({"text":"I restored the check's prerequisite. Verify again."}),
        )?;
        Ok(())
    })
    .unwrap();
    let receipt = s
        .write(|db| submit_verification_tx(db, "t", "coordinator", "repair", &args))
        .unwrap();
    assert_eq!(receipt["state"], "VERIFYING");
    assert_eq!(
        s.write(|db| submit_verification_tx(db, "t", "coordinator", "repair", &args))
            .unwrap(),
        receipt
    );
    assert_eq!(
        s.write(|db| submit_verification_tx(
            db,
            "t",
            "coordinator",
            "repair",
            &json!({"verification":[["false"]]})
        ))
        .unwrap_err()
        .code(),
        "payload_conflict"
    );
    verify(&s, &o, &e, "fixed", 0);
    assert_eq!(
        s.write(|db| submit_verification_tx(db, "t", "coordinator", "late", &args))
            .unwrap_err()
            .code(),
        "verification_repair_not_expected"
    );
}
#[test]
fn reconciling_question_answer_returns_to_planning_and_cannot_skip_certification() {
    let (p, s, o, mut e) = setup();
    verify(&s, &o, &e, "pass", 0);
    let q = s
        .write(|db| {
            skill_proposals::request(
                db,
                &p.0,
                "t",
                "coordinator",
                "q",
                &json!({"question":"Continue?","recommended":1,"options":["Explain","Change"],"request_key":"q"}),
            )
        })
        .unwrap();
    assert!(s
        .write(|db| submit_synthesis_tx(
            db,
            "t",
            &json!({"outcomes":[{"id":"goal","status":"done","evidence":"r"}],"text":"Too soon"})
        ))
        .is_err());
    s.write(|db| {
        assert!(waits::answer_tx(
            db,
            "t",
            q["question_id"].as_str().unwrap(),
            "Explain",
            "text",
            Some("client")
        )?);
        Ok(())
    })
    .unwrap();
    s.write(|db| {
        lifecycle::reconciliation::submit_answer_tx(
            db,
            "t",
            "coordinator",
            "answer",
            &json!({"outcomes":[{"id":"goal","status":"done","evidence":"r"}],"text":"Explained","request_key":"answer"}),
            Some(&e),
        )
    })
    .unwrap();
    assert_eq!(
        s.write(|db| complete_tx(db, "t", &e)).unwrap_err().code(),
        "completion_artifact_changed_or_missing"
    );
    e.artifacts.insert("r".into(), "f".repeat(64));
    s.write(|db| complete_tx(db, "t", &e)).unwrap();
}
fn approved_for_owner_close() -> (Project, Store, OwnerEpoch, EvidenceSnapshot) {
    let (p, s, o, e) = approval_for_close();
    verify(&s, &o, &e, "original-pass", 0);
    (p, s, o, e)
}

fn approval_for_close() -> (Project, Store, OwnerEpoch, EvidenceSnapshot) {
    let (p, s, o, mut e) = setup();
    e.artifacts.extend([
        ("r".into(), "f".repeat(64)),
        ("review".into(), "e".repeat(64)),
    ]);
    s.write(|db| {
        let approval = json!({"report_ref":"review","report_digest":"e".repeat(64),
            "verdict":"APPROVE","review_digest":e.project_digest});
        db.execute(
            "INSERT INTO runtime_nodes VALUES ('t',1,'_review_1','worker-code-reviewer','Review','[]','[]','review','completed','review-assignment',?)",
            [approval.to_string()],
        )?;
        db.execute("INSERT INTO reports VALUES ('review','t','report','review.md','now')", [])?;
        lifecycle::event_tx(db, "t", "WORKER_COMPLETED",
            json!({"assignment_ref":"review-assignment","result":approval}))?;
        Ok(())
    }).unwrap();
    (p, s, o, e)
}

#[test]
fn scoped_review_covers_a_worker_gap_only_for_the_same_observed_command_inputs() {
    let (_p, s, o, mut e) = setup();
    e.task_files
        .insert("src/lib.rs".into(), format!("file:644:{}", "a".repeat(64)));
    let digest = task_files_digest(&["src/lib.rs".into()], &e).unwrap();
    let check = json!({"name":"build","outcome":"not_run","command":["cargo","check"]});
    s.write(|db| {
        db.execute(
            "UPDATE runtime_tasks SET plan_json=? WHERE task_id='t'",
            [json!({"verification":[check["command"]],"tasks":[]}).to_string()],
        )?;
        db.execute(
            "UPDATE runtime_nodes SET result_json=? WHERE node_id='work'",
            [json!({"project_digest":e.project_digest,"report_ref":"r",
                "report_digest":"f".repeat(64),"checks":[check]}).to_string()],
        )?;
        let approval = json!({"report_ref":"review","report_digest":"e".repeat(64),
            "verdict":"APPROVE","review_digest":digest});
        db.execute(
            "INSERT INTO runtime_nodes VALUES ('t',1,'_review_1','worker-code-reviewer','Review','[]','[]','review','completed','review-assignment',?)",
            [approval.to_string()],
        )?;
        db.execute("INSERT INTO reports VALUES ('review','t','report','review.md','now')", [])?;
        lifecycle::event_tx(db, "t", "REVIEW_PACKET", json!({
            "assignment_ref":"review-assignment","binding":{"kind":"task_files","paths":["src/lib.rs"]}
        }))?;
        lifecycle::event_tx(db, "t", "WORKER_COMPLETED",
            json!({"assignment_ref":"review-assignment","result":approval}))?;
        lifecycle::request_tx(db, "t", "native-verifier-output", "out", "native_command_output",
            &json!({"tool_call_ref":"pass"}), || Ok(json!({
                "tool_call_ref":"pass","observation":{"complete":true,"exit_code":0},
                "source_evidence":{"kind":"live_checkout","before_checkout_digest":e.project_digest,
                    "after_checkout_digest":e.project_digest,"preflight_checkout_digest":e.project_digest}
            })))?;
        assert!(gaps(db, "t")?.contains_key("build"));
        Ok(())
    })
    .unwrap();
    verify(&s, &o, &e, "pass", 0);
    s.read(|db| {
        let pass = current_reviewed_verification(db, "t")?.unwrap();
        assert_eq!(pass["revision_digest"], digest);
        assert!(!gaps(db, "t")?.contains_key("build"));
        let covers =
            |v: &Value| covered_by_reviewed_verification(v, e.project_digest.as_deref(), 1, &check);
        for field in [
            "before_checkout_digest",
            "after_checkout_digest",
            "preflight_checkout_digest",
        ] {
            let mut changed = pass.clone();
            changed["checks"][0]["source_evidence"][field] = json!("c".repeat(64));
            assert!(!covers(&changed));
        }
        let mut snapshot = pass.clone();
        snapshot["checks"][0]["source_evidence"] =
            json!({"kind":"immutable_snapshot","source_digest":e.project_digest});
        assert!(covers(&snapshot));
        snapshot["checks"][0]["source_evidence"]["source_digest"] = json!("b".repeat(64));
        assert!(!covers(&snapshot));
        snapshot["checks"][0]["source_evidence"] = json!({
            "kind":"npm_source_snapshot","source_digest":e.project_digest,
            "after_checkout_digest":e.project_digest,"preflight_checkout_digest":e.project_digest,
            "cleanup_confirmed":true,"dependency_directories_stable":true
        });
        assert!(covers(&snapshot));
        snapshot["checks"][0]["source_evidence"]["cleanup_confirmed"] = json!(false);
        assert!(!covers(&snapshot));
        let mut changed = pass;
        changed["observed_checkout_digest"] = Value::Null;
        assert!(!covers(&changed));
        Ok(())
    })
    .unwrap();
}

#[test]
fn planned_answers_require_provider_confirmation_except_for_owner_closed_unfinished_work() {
    use lifecycle::reconciliation::submit_answer_tx;

    for owner_close in [false, true] {
        let (p, s, o, e) = approval_for_close();
        s.write(|db| {
            let plan = json!({
                "review_policy":{"intermediate":true},
                "outcomes":[{"id":"fix","statement":"Close issue 7",
                    "ready_action":{"repository":"org/repo","issue":7}}],
                "tasks":[{"id":"work","delivers":["fix"]}],
                "verification":[["cargo","test","--","regression"]],
                "verification_outcomes_by_command":[{"argv":["cargo","test","--","regression"],"outcomes":["fix"]}]
            });
            db.execute("UPDATE runtime_tasks SET plan_json=? WHERE task_id='t'", [plan.to_string()])?;
            Ok(())
        })
        .unwrap();
        verify(&s, &o, &e, "pass", 0);
        s.write(|db| {
            if owner_close {
                let q = skill_proposals::request(
                    db,
                    &p.0,
                    "t",
                    "coordinator",
                    "q",
                    &json!({"question":"The issue is still open. Close as is?","recommended":1,
                        "options":["Close as is","Wait"],"request_key":"q"}),
                )?;
                assert!(waits::answer_selected_tx(
                    db,
                    "t",
                    q["question_id"].as_str().unwrap(),
                    "Close as is",
                    "text",
                    Some("client"),
                    Some(0)
                )?);
            } else {
                lifecycle::event_tx(
                    db,
                    "t",
                    "USER_STEERING",
                    json!({"text":"Summarize","request":"m1","delivery":"boundary"}),
                )?;
                assert!(lifecycle::steering::apply_pending_tx(db, "t")?);
            }
            Ok(())
        })
        .unwrap();
        let done =
            json!({"text":"Closed","outcomes":[{"id":"fix","status":"done","evidence":"r"}]});
        assert_eq!(
            s.write(|db| submit_answer_tx(db, "t", "coordinator", "done", &done, Some(&e)))
                .unwrap_err()
                .code(),
            "outcome_provider_unconfirmed"
        );
        // A stored answer from an earlier runtime must pass the same gate.
        let error = s.write(|db| {
                db.execute("UPDATE runtime_tasks SET state='ANSWER_READY',synthesis='Closed' WHERE task_id='t'", [])?;
                lifecycle::event_tx(db, "t", "ANSWER_SUBMITTED", done.clone())?;
                complete_tx(db, "t", &e)
            }).unwrap_err();
        assert_eq!(error.code(), "outcome_provider_unconfirmed");
        let CoreError::CompletionGap { detail, .. } = error else {
            panic!("expected provider confirmation gap");
        };
        assert_eq!(detail["outcome_gaps"][0]["id"], "fix");
        assert_eq!(detail["outcome_gaps"][0]["required"], "current_provider_confirmation");
        if owner_close {
            s.write(|db| {
                submit_answer_tx(
                    db,
                    "t",
                    "coordinator",
                    "unfinished",
                    &json!({"text":"Still open","outcomes":[{"id":"fix","status":"not_done"}]}),
                    Some(&e),
                )?;
                complete_tx(db, "t", &e)
            })
            .unwrap();
        }
    }
}

#[test]
fn owner_close_repeats_only_changed_comparison_inputs() {
    comparison_recheck(true, false);
}

#[test]
fn scoped_review_rechecks_only_changed_comparison_inputs() {
    comparison_recheck(false, false);
}

#[test]
fn scoped_review_binds_each_comparison_to_its_committing_owner() {
    comparison_recheck(false, true);
}

fn comparison_recheck(owner_close: bool, reacquire: bool) {
    use sha2::{Digest, Sha256};
    use std::os::unix::fs::MetadataExt;
    let file_identity = |path: &std::path::Path| {
        let mode = path.metadata().unwrap().mode() & 0o777;
        format!(
            "file:{mode:o}:{:x}",
            Sha256::digest(std::fs::read(path).unwrap())
        )
    };
    for changed in [false, true] {
        let (p, s, o, mut evidence) = if owner_close {
            approval_for_close()
        } else {
            setup()
        };
        let pairs = [["changed", "expected"], ["stable", "reference"]];
        let commands = pairs.map(|[a, b]| {
            vec![
                "/usr/bin/cmp".into(),
                "--".into(),
                a.to_owned(),
                b.to_owned(),
            ]
        });
        for path in pairs.into_iter().flatten() {
            std::fs::write(p.0.join(path), "old").unwrap();
            evidence
                .verification_files
                .insert(path.to_owned(), "fixture-path-identity".into());
            evidence
                .task_files
                .insert(path.to_owned(), file_identity(&p.0.join(path)));
        }
        let plan = json!({"verification":commands,"tasks":[]});
        let retain_comparison = |db: &rusqlite::Transaction<'_>,
                                 owner: &OwnerEpoch,
                                 argv: &[String],
                                 key: &str,
                                 observed: &EvidenceSnapshot| {
            let status = std::process::Command::new(&argv[0])
                .args(&argv[1..])
                .current_dir(&p.0)
                .status()
                .unwrap();
            let observation = CommandObservation {
                complete: true,
                exit_code: status.code(),
                receipt_ref: key.to_owned(),
            };
            let payload = json!({"tool_call_ref":key,"observed_checkout_digest":observed.project_digest,
                "source_evidence":{"kind":"live_checkout","after_checkout_digest":observed.project_digest},
                "observation":{"complete":true,"exit_code":status.code(),"output_truncated":false}});
            lifecycle::request_tx(
                db,
                "t",
                "native-verifier-output",
                key,
                "native_command_output",
                &payload,
                || Ok(payload.clone()),
            )?;
            retain_check_with_inputs_tx(
                db,
                "t",
                owner,
                key,
                argv,
                &observation,
                observed,
                Some(observed),
            )
        };
        s.write(|db| {
            db.execute("UPDATE runtime_tasks SET plan_json=? WHERE task_id='t'", [plan.to_string()])?;
            if !owner_close {
                let digest = task_files_digest(&["stable".into()], &evidence)?;
                let approval = json!({"report_ref":"review","report_digest":"e".repeat(64),
                    "verdict":"APPROVE","review_digest":digest});
                db.execute(
                    "INSERT INTO runtime_nodes VALUES ('t',1,'_review_1','worker-code-reviewer','Review','[]','[]','review','completed','review-assignment',?)",
                    [approval.to_string()],
                )?;
                db.execute("INSERT INTO reports VALUES ('review','t','report','review.md','now')", [])?;
                lifecycle::event_tx(db, "t", "REVIEW_PACKET", json!({
                    "assignment_ref":"review-assignment","binding":{"kind":"task_files","paths":["stable"]}
                }))?;
                lifecycle::event_tx(db, "t", "WORKER_COMPLETED",
                    json!({"assignment_ref":"review-assignment","result":approval}))?;
            }
            retain_comparison(db, &o, &commands[0], "prior-affected", &evidence)?;
            retain_comparison(db, &o, &commands[1], "prior-stable", &evidence)?;
            assert!(record_verification_tx(db, "t", &["prior-affected".into(), "prior-stable".into()], &evidence)?);
            if !owner_close {
                return Ok(());
            }
            let q = skill_proposals::request(db, &p.0, "t", "coordinator", "q",
                &json!({"question":"Close the task?","recommended":1,"options":["Close","Continue"],"request_key":"q"}))?;
            assert!(waits::answer_tx(db, "t", q["question_id"].as_str().unwrap(), "Close", "text", Some("client"))?);
            Ok(())
        }).unwrap();
        if changed {
            for path in pairs[0] {
                std::fs::write(p.0.join(path), "new").unwrap();
                evidence
                    .task_files
                    .insert(path.to_owned(), file_identity(&p.0.join(path)));
            }
            evidence.project_digest = Some("b".repeat(64));
        }
        s.write(|db| {
            if !owner_close {
                assert_eq!(refresh_sealed_verification_tx(db, "t", &evidence)?, changed);
                if changed {
                    assert_eq!(verification_commands(db, "t", &plan)?, vec![commands[0].clone()]);
                    let active = if reacquire {
                        let successor = cortex_core::ownership::acquire_tx(db, "t", "second", Some(o.epoch))?;
                        let stale = CommandObservation {
                            complete: true, exit_code: Some(0), receipt_ref: "old-command".into(),
                        };
                        assert_eq!(retain_check_tx(db, "t", &o, "old-command", &commands[0], &stale, &evidence).unwrap_err().code(), "stale_owner");
                        successor
                    } else {
                        o.clone()
                    };
                    verification_preflight_tx(db, "t", &evidence)?;
                    retain_comparison(db, &active, &commands[0], "affected-rerun", &evidence)?;
                    assert!(record_verification_tx(db, "t", &["affected-rerun".into()], &evidence)?);
                    assert!(!refresh_sealed_verification_tx(db, "t", &evidence)?);
                }
                if reacquire {
                    let epoch = if changed { o.epoch + 1 } else { o.epoch };
                    cortex_core::ownership::acquire_tx(db, "t", "third", Some(epoch))?;
                    let (event, raw): (i64, String) = db.query_row(
                        "SELECT id,payload_json FROM runtime_events WHERE task_id='t'
                         AND type='VERIFICATION_PASSED' ORDER BY id DESC LIMIT 1",
                        [], |r| Ok((r.get(0)?, r.get(1)?)),
                    )?;
                    let mut pass: Value = serde_json::from_str(&raw)?;
                    assert_eq!(pass["owner_epoch"], epoch);
                    assert!(retained_verification_pass(db, "t", event, &pass)?);
                    assert!(!retained_verification_pass(db, "t", event + 1, &pass)?);
                    pass["owner_epoch"] = json!(epoch + 1);
                    assert!(!retained_verification_pass(db, "t", event, &pass)?);
                }
                let pass = current_reviewed_verification(db, "t")?.unwrap();
                assert_eq!(pass["checks"][0]["receipt_ref"], if changed { "affected-rerun" } else { "prior-affected" });
                assert_eq!(pass["checks"][1]["receipt_ref"], "prior-stable");
                let observations: i64 = db.query_row("SELECT count(*) FROM runtime_requests WHERE actor='runtime-verifier' AND operation='verification_command'", [], |r| r.get(0))?;
                assert_eq!(observations, if changed { 3 } else { 2 });
                return Ok(());
            }
            let args = json!({"text":"Finished","outcomes":[{"id":"goal","status":"done","evidence":"r"}]});
            let answer = lifecycle::reconciliation::submit_answer_tx(
                db, "t", "coordinator", "close", &args, Some(&evidence),
            )?;
            assert_eq!(answer["state"], if changed { "VERIFYING" } else { "ANSWER_READY" });
            if changed {
                assert_eq!(verification_commands(db, "t", &plan)?, vec![commands[0].clone()]);
                retain_comparison(db, &o, &commands[0], "affected-rerun", &evidence)?;
                assert!(record_verification_tx(db, "t", &["affected-rerun".into()], &evidence)?);
            }
            close_answer_tx(db, "t", &evidence)?;
            assert_eq!(task_tx(db, "t")?.0, cortex_core::TaskState::Completed);
            let observations: i64 = db.query_row("SELECT count(*) FROM runtime_requests WHERE actor='runtime-verifier' AND operation='verification_command'", [], |r| r.get(0))?;
            assert_eq!(observations, if changed { 3 } else { 2 });
            let payload: String = db.query_row("SELECT payload_json FROM runtime_events WHERE task_id='t' AND type='ANSWER_SUBMITTED' ORDER BY id DESC LIMIT 1", [], |r| r.get(0))?;
            let answer: Value = serde_json::from_str(&payload)?;
            if changed {
                assert_eq!(answer["owner_close"]["changed_paths"], json!(["changed","expected"]));
                assert_eq!(answer["owner_close"]["invalidated_checks"][0]["receipt_ref"], "prior-affected");
                assert_eq!(answer["owner_close"]["reused_checks"][0]["receipt_ref"], "prior-stable");
                assert!(answer["text"].as_str().unwrap().contains("not independently reviewed"));
            } else {
                assert!(answer["owner_close"].is_null());
            }
            Ok(())
        }).unwrap();
    }
}

#[test]
fn explicit_owner_close_reuses_or_rechecks_the_bound_bytes_without_a_reviewer() {
    for (changed, code, final_drift) in [
        (false, 0, false),
        (true, 0, false),
        (true, 1, false),
        (false, 0, true),
        (true, 0, true),
    ] {
        let variant = if changed { "drift" } else { "unchanged" };
        if std::env::var("CORTEX_ORCH_F5")
            .is_ok_and(|wanted| wanted != variant || code != 0 || final_drift)
        {
            continue;
        }
        let (p, s, o, mut e) = approved_for_owner_close();
        let q = s.write(|db| skill_proposals::request(db, &p.0, "t", "coordinator", "q",
            &json!({"question":"Close the task?","recommended":1,"options":["Close","Continue"],"request_key":"q"})
        )).unwrap();
        s.write(|db| {
            assert!(waits::answer_tx(
                db,
                "t",
                q["question_id"].as_str().unwrap(),
                "Close",
                "text",
                Some("client")
            )?);
            Ok(())
        })
        .unwrap();
        if changed {
            e.project_digest = Some("b".repeat(64));
        }
        let args =
            json!({"text":"Finished","outcomes":[{"id":"goal","status":"done","evidence":"r"}]});
        let receipt = s.write(|db| {
            lifecycle::reconciliation::submit_answer_tx(
                db,
                "t",
                "coordinator",
                "close",
                &args,
                Some(&e),
            )
        });
        if let Err(error) = &receipt {
            capture_owner_close(variant, &p, &s, Some(error.code()));
        }
        let receipt = receipt.unwrap();
        assert_eq!(
            receipt["state"],
            if changed { "VERIFYING" } else { "ANSWER_READY" }
        );
        assert_eq!(
            receipt,
            s.write(|db| lifecycle::reconciliation::submit_answer_tx(
                db,
                "t",
                "coordinator",
                "close",
                &args,
                None
            ))
            .unwrap()
        );
        if changed {
            s.write(|db| verification_preflight_tx(db, "t", &e))
                .unwrap();
            verify(&s, &o, &e, "fast-close-check", code);
        }
        if code == 0 {
            if final_drift {
                e.project_digest = Some("c".repeat(64));
            }
            s.write(|db| close_answer_tx(db, "t", &e)).unwrap();
        }
        let closed = code == 0 && !final_drift;
        capture_owner_close(variant, &p, &s, None);
        s.read(|db| {
            let (state, _) = task_tx(db, "t")?;
            assert_eq!(state, if closed { cortex_core::TaskState::Completed } else { cortex_core::TaskState::Planning });
            let reviews: i64 = db.query_row("SELECT count(*) FROM runtime_nodes WHERE stage='review'", [], |r| r.get(0))?;
            assert_eq!(reviews, 1);
            let observations: i64 = db.query_row("SELECT count(*) FROM runtime_events WHERE type IN ('VERIFICATION_PASSED','VERIFICATION_FAILED')", [], |r| r.get(0))?;
            assert_eq!(observations, if changed { 2 } else { 1 });
            let synthesis: Option<String> = db.query_row("SELECT synthesis FROM runtime_tasks WHERE task_id='t'", [], |r| r.get(0))?;
            assert_eq!(synthesis.as_deref().is_some_and(|s| s.contains("not independently reviewed")), changed && closed);
            let (id, raw): (i64,String) = db.query_row("SELECT id,payload_json FROM runtime_events WHERE type IN ('VERIFICATION_PASSED','VERIFICATION_FAILED') ORDER BY id DESC LIMIT 1", [], |r| Ok((r.get(0)?,r.get(1)?)))?;
            let payload: Value = serde_json::from_str(&raw)?;
            assert_eq!(payload["owner_close_event"].is_number(), changed);
            assert_eq!(retained_verification_pass(db, "t", id, &payload)?, !changed);
            if code != 0 {
                assert_eq!(payload["unresolved_commands"], json!([["true"]]));
            }
            Ok(())
        }).unwrap();
    }
}

fn capture_owner_close(variant: &str, project: &Project, store: &Store, refusal: Option<&str>) {
    if std::env::var_os("CORTEX_ORCH_F5").is_none() {
        return;
    }
    let evidence = store
        .read(|db| {
            let (state, _) = task_tx(db, "t")?;
            let mut query = db.prepare(
                "SELECT id,type,created_at,json_extract(payload_json,'$.question_id'),
                    json_extract(payload_json,'$.state')
             FROM runtime_events WHERE task_id='t' AND type IN (
                 'USER_ANSWER_RECEIVED','VERIFICATION_PASSED','VERIFICATION_FAILED',
                 'VERIFICATION_OWNER_CLOSE_RECORDED','TASK_STATE_CHANGED')
             ORDER BY id",
            )?;
            let boundaries = query
                .query_map([], |r| {
                    Ok(json!({
                        "id":r.get::<_, i64>(0)?,
                        "type":r.get::<_, String>(1)?,
                        "at":r.get::<_, String>(2)?,
                        "question":r.get::<_, Option<String>>(3)?,
                        "state":r.get::<_, Option<String>>(4)?,
                    }))
                })?
                .collect::<Result<Vec<_>, _>>()?;
            let answers: Vec<_> = boundaries
                .iter()
                .filter(|e| e["type"] == "USER_ANSWER_RECEIVED")
                .collect();
            assert_eq!(answers.len(), 1);
            assert!(answers[0]["question"].is_string());
            Ok(json!({
                "state":state.as_str(),
                "owner_intervention_count":answers.len(),
                "owner_interventions":answers,
                "event_boundaries":boundaries
            }))
        })
        .unwrap();
    println!(
        "orchestration_slice {}",
        json!({
            "scenario":if variant == "drift" {"F5b-drift"} else {"F5a-unchanged"},
            "runtime_task":"t",
            "run_id":project.0.file_name().unwrap().to_string_lossy(),
            "input":"seeded approval, checkout digests, and check receipts; real task-store transition",
            "refusal":refusal,
            "total_duration_ms":Value::Null,
            "observed_orchestration_wait_ms":Value::Null,
            "model_dispatch_count":Value::Null,
            "evidence":evidence
        })
    );
}

#[test]
fn owner_as_is_choice_survives_a_failed_recheck_without_inventing_a_handoff() {
    let (p, s, o, mut evidence) = approved_for_owner_close();
    let question = s
        .write(|db| {
            skill_proposals::request(
                db,
                &p.0,
                "t",
                "coordinator",
                "q",
                &json!({"question":"Как поступить со статьями?","recommended":1,
            "options":["Не трогать статьи, закрыть задачу","Обновить статьи"],"request_key":"q"}),
            )
        })
        .unwrap();
    s.write(|db| {
        assert!(waits::answer_tx(db, "t", question["question_id"].as_str().unwrap(),
            "Не трогать статьи, закрыть задачу", "elicitation", Some("client"))?);
        let repeated = skill_proposals::request(db, &p.0, "t", "coordinator", "q-repeated",
            &json!({"question":"Что делать с результатом после новой проверки?",
                "recommended":1,"options":["Закрыть задачу","Исправлять тесты"],"request_key":"q-repeated"}));
        assert_eq!(repeated.unwrap_err().code(), "owner_close_decision_already_recorded");
        Ok(())
    }).unwrap();
    evidence.project_digest = Some("b".repeat(64));
    let args = json!({"text":"Finished","outcomes":[{"id":"goal","status":"done","evidence":"r"}]});
    s.write(|db| {
        let answer = lifecycle::reconciliation::submit_answer_tx(
            db,
            "t",
            "coordinator",
            "close",
            &args,
            Some(&evidence),
        )?;
        assert_eq!(answer["state"], "VERIFYING");
        Ok(())
    })
    .unwrap();
    verify(&s, &o, &evidence, "close-check", 1);
    s.write(|db| {
        assert_eq!(task_tx(db, "t")?.0, cortex_core::TaskState::AnswerReady);
        close_answer_tx(db, "t", &evidence)?;
        assert_eq!(task_tx(db, "t")?.0, cortex_core::TaskState::Completed);
        let latest: String = db.query_row(
            "SELECT type FROM runtime_events WHERE task_id='t'
             AND type IN ('VERIFICATION_PASSED','VERIFICATION_FAILED') ORDER BY id DESC LIMIT 1",
            [], |r| r.get(0),
        )?;
        assert_eq!(latest, "VERIFICATION_FAILED");
        let handoff: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM runtime_events WHERE type='VERIFICATION_HANDOFF_RECEIVED')",
            [], |r| r.get(0),
        )?;
        assert!(!handoff);
        let synthesis: String = db.query_row("SELECT synthesis FROM runtime_tasks WHERE task_id='t'", [], |r| r.get(0))?;
        assert!(synthesis.contains("failed checks"));
        assert!(synthesis.contains("true"));
        Ok(())
    }).unwrap();
}

#[test]
fn changed_bytes_require_an_actual_finish_choice_and_preserve_unverified_checks() {
    for (answer, expected) in [
        (None, "direct_answer_not_allowed"),
        (Some("Continue"), "answer_project_revision_changed"),
        (Some("Close"), "synthesis_gaps_undisclosed"),
    ] {
        let (p, s, _, mut e) = approved_for_owner_close();
        let q = s.write(|db| skill_proposals::request(db, &p.0, "t", "coordinator", "q",
            &json!({"question":"Close the task?","recommended":1,"options":["Close","Continue"],"request_key":"q"})
        )).unwrap();
        s.write(|db| {
            db.execute("UPDATE runtime_nodes SET result_json=json_set(result_json,'$.checks',json(?)) WHERE node_id='work'",
                [json!([{"name":"Additional check","outcome":"unverified","command":["true"]}]).to_string()])?;
            if let Some(answer) = answer {
                assert!(waits::answer_tx(db,"t",q["question_id"].as_str().unwrap(),answer,"text",Some("client"))?);
            }
            Ok(())
        }).unwrap();
        e.project_digest = Some("b".repeat(64));
        let args =
            json!({"text":"Finished","outcomes":[{"id":"goal","status":"done","evidence":"r"}]});
        assert_eq!(
            s.write(|db| lifecycle::reconciliation::submit_answer_tx(
                db,
                "t",
                "coordinator",
                "close",
                &args,
                Some(&e)
            ))
            .unwrap_err()
            .code(),
            expected
        );
        if answer == Some("Close") {
            s.read(|db| {
                assert_eq!(
                    answer_gaps(db, "t", Some(&e))?
                        .into_values()
                        .collect::<Vec<_>>(),
                    ["Additional check"]
                );
                Ok(())
            })
            .unwrap();
        }
    }
}

#[test]
fn owner_answers_to_unrelated_or_mixed_questions_cannot_waive_review() {
    for (question, options, answer) in [
        ("Close the file?", json!(["Close", "Continue"]), "Close"),
        (
            "Close the file?",
            json!(["Close", "Continue"]),
            "Yes, close it",
        ),
        ("Close the task?", json!(["Yes", "No", "Continue"]), "Yes"),
        (
            "Я отвечаю «закрыть», но после последней проверки файлы менялись. Что делать?",
            json!(["Прогнать только быструю проверку, без ревью", "Продолжить"]),
            "Прогнать только быструю проверку, без ревью",
        ),
        (
            "Закрыть задачу?",
            json!(["Закрыть задачу", "Продолжить"]),
            "Закрыть задачу\n\nПередумал, продолжай работу.",
        ),
    ] {
        let (p, s, _, mut e) = approved_for_owner_close();
        let q = s.write(|db| skill_proposals::request(db, &p.0, "t", "coordinator", "q",
            &json!({"question":question,"recommended":1,"options":options,"request_key":"q"})
        )).unwrap();
        s.write(|db| {
            assert!(waits::answer_tx(
                db,
                "t",
                q["question_id"].as_str().unwrap(),
                answer,
                "text",
                Some("client")
            )?);
            assert_eq!(
                answer_grounds(db, "t")?,
                Some("answered_after_verification")
            );
            Ok(())
        })
        .unwrap();
        e.project_digest = Some("b".repeat(64));
        let args =
            json!({"text":"Finished","outcomes":[{"id":"goal","status":"done","evidence":"r"}]});
        assert_eq!(
            s.write(|db| lifecycle::reconciliation::submit_answer_tx(
                db,
                "t",
                "coordinator",
                "close",
                &args,
                Some(&e)
            ))
            .unwrap_err()
            .code(),
            "answer_project_revision_changed"
        );
    }
}

#[test]
fn owner_can_explicitly_choose_close_in_free_text() {
    for (question, answer) in [
        ("Закрыть задачу?", "да, закрыть"),
        ("Закрыть задачу?", "да закрыть"),
        ("Close the task?", "Yes, close it"),
    ] {
        let (p, s, _, mut e) = approved_for_owner_close();
        let q = s
            .write(|db| {
                skill_proposals::request(
                    db,
                    &p.0,
                    "t",
                    "coordinator",
                    "q",
                    &json!({"question":question,"recommended":1,
                "options":["Close","Continue"],"request_key":"q"}),
                )
            })
            .unwrap();
        e.project_digest = Some("b".repeat(64));
        s.write(|db| {
            assert!(waits::answer_tx(db, "t", q["question_id"].as_str().unwrap(),
                answer, "text", Some("client"))?);
            let args = json!({"text":"Finished","outcomes":[{"id":"goal","status":"done","evidence":"r"}]});
            let receipt = lifecycle::reconciliation::submit_answer_tx(
                db, "t", "coordinator", "close", &args, Some(&e)
            )?;
            assert_eq!(receipt["state"], "VERIFYING");
            Ok(())
        }).unwrap();
    }
}

#[test]
fn selected_close_as_is_option_is_typed_and_replay_safe() {
    let (p, s, _, mut e) = approved_for_owner_close();
    let q = s
        .write(|db| {
            skill_proposals::request(
                db,
                &p.0,
                "t",
                "coordinator",
                "q-typed-close",
                &json!({"question":"What should I do?",
                    "options":["Close as is","Continue"],"recommended":1,"request_key":"q-typed-close"}),
            )
        })
        .unwrap();
    let qid = q["question_id"].as_str().unwrap().to_owned();
    e.project_digest = Some("b".repeat(64));
    s.write(|db| {
        assert!(waits::answer_selected_tx(
            db, "t", &qid, "Close as is", "text", Some("client"), Some(0)
        )?);
        let payload: String = db.query_row(
            "SELECT payload_json FROM runtime_events WHERE task_id='t' AND type='USER_ANSWER_RECEIVED' ORDER BY id DESC LIMIT 1",
            [], |r| r.get(0))?;
        let payload: Value = serde_json::from_str(&payload)?;
        assert_eq!(payload["selected_option_index"], json!(0));
        let args = json!({"text":"Finished","outcomes":[{"id":"goal","status":"done","evidence":"r"}]});
        let receipt = lifecycle::reconciliation::submit_answer_tx(
            db, "t", "coordinator", "close-typed", &args, Some(&e)
        )?;
        assert_eq!(receipt["state"], "VERIFYING");
        Ok(())
    }).unwrap();
}

#[test]
fn owner_close_requires_the_prior_verification_receipt() {
    let (p, s, _, mut e) = approved_for_owner_close();
    let q = s
        .write(|db| {
            skill_proposals::request(
                db,
                &p.0,
                "t",
                "coordinator",
                "q",
                &json!({"question":"Завершаем задачу?","recommended":1,
            "options":["Закрыть задачу","Продолжить"],"request_key":"q"}),
            )
        })
        .unwrap();
    s.write(|db| {
        assert!(waits::answer_tx(
            db,
            "t",
            q["question_id"].as_str().unwrap(),
            "Закрыть задачу",
            "text",
            Some("client")
        )?);
        assert_eq!(answer_grounds(db, "t")?, Some("owner_closed"));
        db.execute(
            "DELETE FROM runtime_requests WHERE task_id='t' AND operation='verification_command'",
            [],
        )?;
        Ok(())
    })
    .unwrap();
    let args = json!({"text":"Finished","outcomes":[{"id":"goal","status":"done","evidence":"r"}]});
    assert_eq!(
        s.write(|db| lifecycle::reconciliation::submit_answer_tx(
            db,
            "t",
            "coordinator",
            "close",
            &args,
            Some(&e)
        ))
        .unwrap_err()
        .code(),
        "completion_verification_missing"
    );
    e.project_digest = Some("b".repeat(64));
    assert_eq!(
        s.write(|db| lifecycle::reconciliation::submit_answer_tx(
            db,
            "t",
            "coordinator",
            "close",
            &args,
            Some(&e)
        ))
        .unwrap_err()
        .code(),
        "answer_project_revision_changed"
    );
}

#[test]
fn owner_close_requires_the_exact_reviewer_assignment() {
    for event_assignment in [None, Some("other-assignment")] {
        let (p, s, _, mut e) = approved_for_owner_close();
        let q = s
            .write(|db| {
                skill_proposals::request(
                    db,
                    &p.0,
                    "t",
                    "coordinator",
                    "q",
                    &json!({"question":"Close the task?","recommended":1,
                "options":["Close","Continue"],"request_key":"q"}),
                )
            })
            .unwrap();
        s.write(|db| {
            assert!(waits::answer_tx(
                db,
                "t",
                q["question_id"].as_str().unwrap(),
                "Close",
                "text",
                Some("client")
            )?);
            db.execute(
                "UPDATE runtime_events SET payload_json=json_set(payload_json,'$.assignment_ref',?)
                 WHERE task_id='t' AND type='WORKER_COMPLETED'",
                [event_assignment],
            )?;
            Ok(())
        })
        .unwrap();
        e.project_digest = Some("b".repeat(64));
        let args =
            json!({"text":"Finished","outcomes":[{"id":"goal","status":"done","evidence":"r"}]});
        assert_eq!(
            s.write(|db| lifecycle::reconciliation::submit_answer_tx(
                db,
                "t",
                "coordinator",
                "close",
                &args,
                Some(&e)
            ))
            .unwrap_err()
            .code(),
            "completion_review_missing"
        );
        s.read(|db| {
            assert_eq!(task_tx(db, "t")?.0, cortex_core::TaskState::Planning);
            let submitted: bool = db.query_row(
                "SELECT EXISTS(SELECT 1 FROM runtime_events WHERE task_id='t' AND type='ANSWER_SUBMITTED')",
                [], |r| r.get(0),
            )?;
            assert!(!submitted);
            Ok(())
        }).unwrap();
    }
}

#[test]
fn released_answer_with_changed_project_fails_without_fabricated_certification() {
    let (p, s, o, e) = setup();
    verify(&s, &o, &e, "pass", 0);
    let q = s
        .write(|db| {
            skill_proposals::request(
                db,
                &p.0,
                "t",
                "coordinator",
                "q",
                &json!({"question":"Explain?","recommended":1,"options":["Yes","Change"],"request_key":"q"}),
            )
        })
        .unwrap();
    s.write(|db| {
        waits::answer_tx(
            db,
            "t",
            q["question_id"].as_str().unwrap(),
            "Yes",
            "text",
            Some("client"),
        )?;
        Ok(())
    })
    .unwrap();
    let changed = EvidenceSnapshot {
        project_digest: Some("b".repeat(64)),
        artifacts: std::collections::BTreeMap::from([("r".into(), "f".repeat(64))]),
        ..Default::default()
    };
    let args = json!({"outcomes":[{"id":"goal","status":"done","evidence":"r"}],"text":"Explained","request_key":"answer"});
    assert_eq!(
        s.write(|db| lifecycle::reconciliation::submit_answer_tx(
            db,
            "t",
            "coordinator",
            "answer",
            &args,
            Some(&changed),
        ))
        .unwrap_err()
        .code(),
        "answer_project_revision_changed"
    );
    s.write(|db| {
        assert_eq!(task_tx(db, "t")?.0, cortex_core::TaskState::Planning);
        let submitted: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM runtime_events WHERE task_id='t' AND type='ANSWER_SUBMITTED')",
            [],
            |row| row.get(0),
        )?;
        assert!(!submitted);
        let first = lifecycle::reconciliation::submit_answer_tx(
            db, "t", "coordinator", "answer", &args, Some(&e),
        )?;
        let replay = lifecycle::reconciliation::submit_answer_tx(
            db, "t", "coordinator", "answer", &args, None,
        )?;
        assert_eq!(first, replay);
        Ok(())
    })
    .unwrap();
    // A later change still fails the final certification gate.
    s.write(|db| close_answer_tx(db, "t", &changed)).unwrap();
    let (state, blocker): (String, String) = s
        .read(|db| {
            Ok(db.query_row(
                "SELECT state,blocker FROM runtime_tasks WHERE task_id='t'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?)
        })
        .unwrap();
    assert_eq!(state, "FAILED");
    assert_eq!(
        blocker,
        "answer_not_certified:completion_project_revision_changed"
    );
    s.read(|db| {
        let capsule = cortex_core::recovery_context::snapshot(db, "t")?;
        let drift = &capsule["completion_drift"]["comparison_evidence"];
        assert_eq!(drift["comparison"], "binding_vs_completion_snapshot");
        assert_eq!(
            drift["expected_digest"].as_str(),
            e.project_digest.as_deref()
        );
        assert_eq!(
            drift["observed_digest"].as_str(),
            changed.project_digest.as_deref()
        );
        Ok(())
    })
    .unwrap();
}
#[test]
fn shortening_verification_retains_removed_failure() {
    let (_p, s, _, _) = setup();
    s.write(|db| {
        db.execute(
            "UPDATE runtime_tasks SET state='PLANNING',plan_json=? WHERE task_id='t'",
            [json!({"verification":[["false"],["true"]]}).to_string()],
        )?;
        lifecycle::event_tx(
            db,
            "t",
            "VERIFICATION_FAILED",
            json!({"revision":1,"checks":[{"argv":["false"],"exit_code":1,"complete":true}]}),
        )?;
        submit_verification_tx(
            db,
            "t",
            "coordinator",
            "shorten",
            &json!({"verification":[["true"]],"request_key":"shorten"}),
        )?;
        assert_eq!(dropped_failures_tx(db, "t")?, vec![json!(["false"])]);
        Ok(())
    })
    .unwrap();
}
fn failed_cargo_test(s: &Store) {
    s.write(|db| {
        db.execute(
            "UPDATE runtime_tasks SET state='PLANNING',plan_json=? WHERE task_id='t'",
            [json!({"verification":[["cargo","test"]],"tasks":[]}).to_string()],
        )?;
        lifecycle::event_tx(
            db,
            "t",
            "VERIFICATION_FAILED",
            json!({"revision":1,"checks":[{"argv":["cargo","test"],"exit_code":101,"complete":true}]}),
        )?;
        Ok(())
    })
    .unwrap();
}
#[test]
fn equal_length_trivial_replacement_of_a_failed_check_is_refused() {
    let (_p, s, _, _) = setup();
    failed_cargo_test(&s);
    for argv in [
        vec!["true"],
        vec![":"],
        vec!["echo", "ok"],
        vec!["sh", "-c", "exit 0"],
    ] {
        let err = s
            .write(|db| {
                submit_verification_tx(
                    db,
                    "t",
                    "coordinator",
                    "swap",
                    &json!({"verification":[argv],"request_key":"swap"}),
                )
            })
            .unwrap_err();
        assert_eq!(err.code(), "verification_trivial_replacement", "{argv:?}");
    }
    let (state, revised): (String, i64) = s
        .read(|db| {
            Ok((
                db.query_row(
                    "SELECT state FROM runtime_tasks WHERE task_id='t'",
                    [],
                    |r| r.get(0),
                )?,
                db.query_row(
                    "SELECT count(*) FROM runtime_events WHERE type='VERIFICATION_REVISED'",
                    [],
                    |r| r.get(0),
                )?,
            ))
        })
        .unwrap();
    assert_eq!((state.as_str(), revised), ("PLANNING", 0));
}

#[test]
fn failed_verification_survives_multiple_plan_revisions_until_exact_pass() {
    let (_p, s, _owner, _e) = setup();
    let argv = json!(["cargo", "test", "-p", "fixture"]);
    let plan_with = json!({
        "tasks":[{"id":"repair","role":"backend-dev","objective":"Repair the failing check","dependencies":[],"scope":["src"]}],
        "verification":[argv.clone()]
    });
    let plan_without = json!({
        "tasks":[{"id":"repair-again","role":"backend-dev","objective":"Continue the repair","dependencies":[],"scope":["src"]}],
        "verification":[["cargo","test","-p","fixture-unit"]]
    });

    // The first revision records a real failed command.
    s.write(|db| {
        db.execute("UPDATE runtime_tasks SET state='PLANNING',revision=1", [])?;
        lifecycle::event_tx(
            db,
            "t",
            "VERIFICATION_FAILED",
            json!({
                "revision":1,
                "checks":[{"argv":argv,"exit_code":101,"complete":true,"receipt_ref":"failed-r1"}]
            }),
        )?;
        Ok(())
    })
    .unwrap();

    // A repair plan that keeps the exact command is accepted.
    s.write(|db| {
        lifecycle::plan::accept_tx(
            db,
            "t",
            "coordinator",
            "repair-r1",
            &support::with_goal(&plan_with),
        )
    })
    .unwrap();

    // Another replan before verification cannot make the previous revision's failure disappear.
    s.write(|db| {
        db.execute(
            "UPDATE runtime_tasks SET state='PLANNING' WHERE task_id='t'",
            [],
        )?;
        Ok(())
    })
    .unwrap();
    let accepted = s
        .write(|db| {
            lifecycle::plan::accept_tx(
                db,
                "t",
                "coordinator",
                "drop-r2",
                &support::with_goal(&plan_without),
            )
        })
        .unwrap();
    assert_eq!(accepted["verification_kept_by_runtime"][0]["argv"], argv);
    let stored: String = s
        .read(|db| {
            Ok(db.query_row(
                "SELECT plan_json FROM runtime_tasks WHERE task_id='t'",
                [],
                |r| r.get(0),
            )?)
        })
        .unwrap();
    let stored: serde_json::Value = serde_json::from_str(&stored).unwrap();
    assert_eq!(
        stored["verification"],
        json!([["cargo", "test", "-p", "fixture-unit"], argv])
    );

    // The exact command later passes, allowing a subsequent plan to remove it.
    s.write(|db| {
        let revision: i64 = db.query_row(
            "SELECT revision FROM runtime_tasks WHERE task_id='t'",
            [],
            |r| r.get(0),
        )?;
        lifecycle::event_tx(
            db,
            "t",
            "VERIFICATION_PASSED",
            json!({
                "revision":revision,
                "checks":[{"argv":argv,"exit_code":0,"complete":true,"receipt_ref":"passed-r2"}]
            }),
        )?;
        db.execute("UPDATE runtime_tasks SET state='PLANNING'", [])?;
        Ok(())
    })
    .unwrap();
    s.write(|db| {
        lifecycle::plan::accept_tx(
            db,
            "t",
            "coordinator",
            "drop-after-pass",
            &support::with_goal(&plan_without),
        )
    })
    .unwrap();
}
#[test]
fn a_legacy_failed_run_keeps_commands_without_receipts() {
    let (_project, store, _, _) = setup();
    let plan = json!({"tasks":[{"id":"repair","role":"backend-dev","objective":"Repair","dependencies":[],"scope":["src"]}],
        "verification":[["cargo","check"],["cargo","test"]]});
    store.write(|db| {
        db.execute("UPDATE runtime_tasks SET state='PLANNING' WHERE task_id='t'", [])?;
        let accepted = lifecycle::plan::accept_tx(db,"t","coordinator","initial",&support::with_goal(&plan))?;
        let revision = &accepted["revision"];
        lifecycle::event_tx(db,"t","VERIFICATION_FAILED",json!({"revision":revision,"revision_digest":"d","review_event":7,
            "checks":[{"argv":["cargo","check"],"exit_code":0,"complete":true,"revision":revision,"revision_digest":"d","review_event":7}]}))?;
        db.execute("UPDATE runtime_tasks SET state='PLANNING' WHERE task_id='t'", [])?;
        Ok(())
    }).unwrap();
    let mut shortened = plan.clone();
    shortened["verification"] = json!([["cargo", "check"]]);
    let kept = store
        .write(|db| {
            lifecycle::plan::accept_tx(
                db,
                "t",
                "coordinator",
                "drop",
                &support::with_goal(&shortened),
            )
        })
        .unwrap();
    assert_eq!(
        kept["verification_kept_by_runtime"],
        json!([{"argv":["cargo","test"],"reason":"failed_check"}])
    );
}

#[test]
fn equal_length_nontrivial_replacement_records_the_dropped_failure() {
    let (_p, s, _, _) = setup();
    failed_cargo_test(&s);
    s.write(|db| {
        submit_verification_tx(
            db,
            "t",
            "coordinator",
            "swap",
            &json!({"verification":[["cargo","check"]],"request_key":"swap"}),
        )?;
        assert_eq!(
            dropped_failures_tx(db, "t")?,
            vec![json!(["cargo", "test"])]
        );
        Ok(())
    })
    .unwrap();
}
/// The trivial-command detector is a denylist and can be bypassed. The policy does not
/// rest on it: whatever replaces a failed check is an open obligation, and completion
/// stays refused until the owner answers or the exact failed command passes.
#[test]
fn any_replacement_of_a_failed_check_needs_the_owner_to_complete() {
    for argv in [
        vec!["sh", "-o", "pipefail", "-c", "true"],
        vec!["bash", "-O", "extglob", "-c", "true"],
        vec!["ruby", "-e", "1"],
        vec!["cmp", "/dev/null", "/dev/null"],
        vec!["expr", "1"],
        vec!["perl", "-e", "1"],
        vec!["xargs", "true"],
        vec!["busybox", "true"],
        vec!["cargo", "check"],
    ] {
        let (_p, s, o, mut e) = setup();
        failed_cargo_test(&s);
        s.write(|db| {
            db.execute("UPDATE runtime_nodes SET status='completed'", [])?;
            submit_verification_tx(
                db,
                "t",
                "coordinator",
                "swap",
                &json!({"verification":[argv.clone()],"request_key":"swap"}),
            )
            .map(|_| ())
            .or_else(|e| {
                if e.code() == "verification_trivial_replacement" {
                    Ok(())
                } else {
                    Err(e)
                }
            })?;
            Ok(())
        })
        .unwrap();
        let refused = s
            .read(|db| {
                Ok(db.query_row(
                    "SELECT count(*) FROM runtime_events WHERE type='VERIFICATION_REVISED'",
                    [],
                    |r| r.get::<_, i64>(0),
                )?)
            })
            .unwrap()
            == 0;
        if refused {
            continue; // the extra trivial-command signal caught it
        }
        // Accepted: the failed command is recorded as dropped ...
        assert_eq!(
            s.write(|db| dropped_failures_tx(db, "t")).unwrap(),
            vec![json!(["cargo", "test"])],
            "{argv:?}"
        );
        // ... so a passing run of the replacement cannot complete the task.
        e.artifacts.insert("r".into(), "f".repeat(64));
        s.write(|db| {
            retain_check_tx(
                db,
                "t",
                &o,
                "run",
                &argv.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
                &CommandObservation {
                    complete: true,
                    exit_code: Some(0),
                    receipt_ref: "run".into(),
                },
                &e,
            )?;
            record_verification_tx(db, "t", &["run".into()], &e)?;
            db.execute(
                "UPDATE runtime_tasks SET synthesis='Done' WHERE task_id='t'",
                [],
            )?;
            Ok(())
        })
        .unwrap();
        assert_eq!(
            s.write(|db| complete_tx(db, "t", &e)).unwrap_err().code(),
            "completion_dropped_failed_check",
            "{argv:?}"
        );
    }
}
#[test]
fn replan_scope_policy_and_explicit_escalation_injection() {
    let (_p, s, o, e) = setup();
    verify(&s, &o, &e, "pass", 0);
    let plan = json!({"tasks":[{"id":"next","role":"backend-dev","objective":"Continue","dependencies":[],"scope":["src"]}],"verification":[["cargo","test"]]});
    for n in 0..3 {
        let op = if n == 0 {
            "escalation_request"
        } else {
            "replan_request"
        };
        let proposal = json!({"reason":"Existing results do not explain the failure","question":"Which alternative should the plan take?","report_ids":["r_missing"],"request_key":format!("r{n}")});
        s.write(|db| {
            let receipt =
                propose_replan_tx(db, "t", "coordinator", &format!("r{n}"), op, &proposal)?;
            assert_eq!(
                propose_replan_tx(db, "t", "coordinator", &format!("r{n}"), op, &proposal)?,
                receipt
            );
            settle_recovery_tx(db, "t", cortex_core::TaskState::Planning)?;
            lifecycle::plan::accept_tx(db, "t", "coordinator", &format!("p{n}"), &support::with_goal(&plan))?;
            if n == 0 {
                // plan_json and PLAN_ACCEPTED carry the inserted node and its edges, so
                // the plan agrees with the runtime node list.
                let stored: Value = serde_json::from_str(&db.query_row(
                    "SELECT plan_json FROM runtime_tasks", [], |r| r.get::<_, String>(0))?).unwrap();
                let accepted: Value = serde_json::from_str(&db.query_row(
                    "SELECT payload_json FROM runtime_events WHERE type='PLAN_ACCEPTED' ORDER BY id DESC LIMIT 1",
                    [], |r| r.get::<_, String>(0))?).unwrap();
                assert_eq!(stored["tasks"], accepted["plan"]["tasks"]);
                let tasks = stored["tasks"].as_array().unwrap();
                assert_eq!(tasks[0]["id"], "_consultation");
                assert_eq!(tasks[1]["dependencies"], json!(["_consultation"]));
                assert_eq!(
                    db.query_row("SELECT count(*) FROM runtime_nodes WHERE revision=(SELECT revision FROM runtime_tasks)", [], |r| r.get::<_, i64>(0))?,
                    tasks.len() as i64
                );
            }
            db.execute(
                "UPDATE runtime_nodes SET status='completed' WHERE task_id='t'",
                [],
            )?;
            Ok(())
        })
        .unwrap();
    }
    // A scope request remains a scope request after several plans.
    assert_eq!(
        s.write(|db| propose_replan_tx(
            db,
            "t",
            "coordinator",
            "r4",
            "scope_request",
            &json!({"scope":["src"]})
        ))
        .unwrap()["decision"],
        "replan"
    );
    s.write(|db| {
        lifecycle::event_tx(
            db,
            "t",
            "USER_STEERING",
            json!({"deny_write":["protected"]}),
        )?;
        Ok(())
    })
    .unwrap();
    for scope in ["../escape", "a\\b", "protected/file"] {
        assert!(s
            .write(|db| propose_replan_tx(
                db,
                "t",
                "coordinator",
                "invalid",
                "scope_request",
                &json!({"scope":[scope]})
            ))
            .is_err());
    }
    s.write(|db| {
        propose_replan_tx(
            db,
            "t",
            "coordinator",
            "allowed",
            "scope_request",
            &json!({"scope":["src"]}),
        )
    })
    .unwrap();
    assert_eq!(
        s.read(|db| Ok(db.query_row(
            "SELECT count(*) FROM runtime_nodes WHERE node_id='_consultation'",
            [],
            |r| r.get::<_, i64>(0)
        )?))
        .unwrap(),
        1
    );
    let packet = s
        .read(|db| {
            Ok(db.query_row(
                "SELECT payload_json FROM runtime_events WHERE type='CONSULTATION_REQUIRED'",
                [],
                |r| r.get::<_, String>(0),
            )?)
        })
        .unwrap();
    assert!(packet.contains("unavailable"));
}

#[test]
fn consultation_requires_a_question_and_new_basis_but_replays_the_same_key() {
    let (_p, s, _, _) = setup();
    let request = |key: &str, proposal: &Value| {
        s.write(|db| propose_replan_tx(db, "t", "coordinator", key, "escalation_request", proposal))
    };
    let proposal = json!({"question":"What changes the decision?", "reason":"Existing evidence is incomplete"});
    for invalid in [
        json!({"reason":proposal["reason"]}),
        json!({"question":proposal["question"],"reason":"  "}),
    ] {
        assert_eq!(
            request("invalid", &invalid).unwrap_err().code(),
            "consultation_question_and_reason_required"
        );
    }
    let first = request("first-escalation", &proposal).unwrap();
    assert_eq!(request("first-escalation", &proposal).unwrap(), first);
    assert_eq!(
        request("same-under-new-key", &proposal).unwrap_err().code(),
        "consultation_request_already_recorded"
    );
    assert_eq!(
        request(
            "whitespace",
            &json!({"question":" What  changes the decision?  ",
        "reason":proposal["reason"],"report_ids":["report-not-in-this-task"]})
        )
        .unwrap_err()
        .code(),
        "consultation_request_already_recorded"
    );
    let changed = json!({"question":proposal["question"],"reason":"The result changed after the chosen procedure"});
    assert_eq!(
        request("new-basis", &changed).unwrap_err().code(),
        "consultation_request_pending"
    );
    s.write(|db| {
        propose_replan_tx(db, "t", "coordinator", "scope", "scope_request", &json!({"scope":["src"]}))?;
        settle_recovery_tx(db, "t", cortex_core::TaskState::Planning)?;
        lifecycle::plan::accept_tx(db, "t", "coordinator", "plan", &support::with_goal(&json!({
            "tasks":[{"id":"work","role":"backend-dev","objective":"Proceed","dependencies":[],"scope":["src"]}],
            "verification":[["cargo","test"]]
        })))?;
        let raw: String = db.query_row("SELECT objective FROM runtime_nodes WHERE task_id='t'
            AND revision=2 AND node_id='_consultation'", [], |row| row.get(0))?;
        assert!(raw.contains("What changes the decision?"));
        Ok(())
    }).unwrap();
    assert_eq!(
        request("new-basis", &changed).unwrap()["decision"],
        "senior_consultation"
    );
}

fn with_outcomes(s: &Store) {
    s.write(|db| {
        db.execute(
            "UPDATE runtime_tasks SET plan_json=json_set(plan_json,'$.outcomes',json(?)) WHERE task_id='t'",
            [json!([{"id":"prepare","statement":"The changes are prepared"},
                {"id":"push","statement":"The changes are pushed to GitHub"}]).to_string()],
        )?;
        Ok(())
    })
    .unwrap();
}
/// Business store t_4797cc4c: a synthesis that began "the push to GitHub was not
/// done" completed the task, its unmet goal listed as eleven not-verified items. A
/// final result now reports every goal outcome, and one not done is refused.
#[test]
fn a_synthesis_with_an_unmet_goal_outcome_is_refused_and_a_met_goal_completes() {
    let (_p, s, o, mut e) = setup();
    e.artifacts.insert("r".into(), "f".repeat(64));
    with_outcomes(&s);
    verify(&s, &o, &e, "pass", 0);
    let refused = |args: Value| {
        s.write(|db| submit_synthesis_tx(db, "t", &args))
            .unwrap_err()
            .code()
    };
    assert_eq!(refused(json!({"text":"Done"})), "final_outcomes_required");
    assert_eq!(
        refused(
            json!({"text":"Done","outcomes":[{"id":"prepare","status":"done","evidence":"r"}]})
        ),
        "final_outcomes_required"
    );
    assert_eq!(
        refused(
            json!({"text":"Done","outcomes":[{"id":"prepare","status":"done","evidence":"r"},
            {"id":"push","status":"done","evidence":"r"},{"id":"other","status":"done","evidence":"r"}]})
        ),
        "final_outcome_unknown"
    );
    assert_eq!(
        refused(
            json!({"text":"Push not done","outcomes":[{"id":"prepare","status":"done","evidence":"r"},
            {"id":"push","status":"not_done"}]})
        ),
        "completion_goal_not_met"
    );
    assert_eq!(
        refused(
            json!({"text":"Done","outcomes":[{"id":"prepare","status":"done","evidence":"r"},
            {"id":"push","status":"done"}]})
        ),
        "final_outcome_evidence_required"
    );
    // Unfinished work is not a check gap.
    assert_eq!(
        refused(
            json!({"text":"Done","not_verified":[{"item":"Push to GitHub","blocker":"Not done"}],
            "outcomes":[{"id":"prepare","status":"done","evidence":"r"},{"id":"push","status":"done","evidence":"r"}]})
        ),
        "not_verified_not_a_check"
    );
    // Nothing was recorded by the refusals; the met goal completes.
    assert_eq!(
        s.read(|db| Ok(db.query_row(
            "SELECT count(*) FROM runtime_events WHERE type='SYNTHESIS_SUBMITTED'",
            [],
            |r| r.get::<_, i64>(0)
        )?))
        .unwrap(),
        0
    );
    s.write(|db| {
        submit_synthesis_tx(db, "t", &json!({"text":"Done","outcomes":[
            {"id":"prepare","status":"done","evidence":"r"},{"id":"push","status":"done","evidence":"https://github.com/o/r/pull/1"}]}))
    })
    .unwrap();
    s.write(|db| complete_tx(db, "t", &e)).unwrap();
    assert_eq!(
        s.write(|db| Ok(task_tx(db, "t")?.0)).unwrap(),
        cortex_core::TaskState::Completed
    );
}
/// complete_tx reads the goal itself: a recorded final result whose outcome is not
/// done (or that leaves a plan outcome out) never completes.
#[test]
fn completion_refuses_a_recorded_result_that_leaves_the_goal_unmet() {
    let (_p, s, o, mut e) = setup();
    e.artifacts.insert("r".into(), "f".repeat(64));
    with_outcomes(&s);
    verify(&s, &o, &e, "pass", 0);
    for (outcomes, field, ids) in [
        (json!(null), "missing_outcome_ids", json!(["prepare","push"])),
        (json!([{"id":"prepare","status":"done","evidence":"r"}]),
            "missing_outcome_ids", json!(["push"])),
        (json!([{"id":"prepare","status":"done","evidence":"r"},{"id":"push","status":"not_done"}]),
            "not_done_outcome_ids", json!(["push"])),
        (json!([{"id":"prepare","status":"done","evidence":"r"},{"id":"push","status":"done","evidence":"  "}]),
            "missing_evidence_for", json!(["push"])),
        (json!([{"id":"prepare","status":"done","evidence":"r"},
            {"id":"prepare","status":"done","evidence":"r"},{"id":"push","status":"done","evidence":"r"}]),
            "duplicate_outcome_ids", json!(["prepare"])),
    ] {
        s.write(|db| {
            db.execute(
                "UPDATE runtime_tasks SET synthesis='Done' WHERE task_id='t'",
                [],
            )?;
            lifecycle::event_tx(
                db,
                "t",
                "SYNTHESIS_SUBMITTED",
                json!({"text":"Done","outcomes":outcomes}),
            )?;
            Ok(())
        })
        .unwrap();
        let error = s.write(|db| complete_tx(db, "t", &e)).unwrap_err();
        assert_eq!(error.code(), "completion_goal_not_met", "{outcomes}");
        let CoreError::CompletionGap { detail, .. } = error else {
            panic!("expected completion gap");
        };
        assert_eq!(detail[field], ids, "{outcomes}");
    }
}

#[test]
fn final_certification_requires_retained_review_and_exact_mandatory_receipts() {
    let (_p, store, owner, mut snapshot) = setup();
    snapshot.artifacts.insert("r".into(), "f".repeat(64));
    verify(&store, &owner, &snapshot, "pass", 0);
    store.write(|db| {
        submit_synthesis_tx(db, "t", &json!({"text":"Done","outcomes":[
            {"id":"goal","status":"done","evidence":"r"}
        ]}))?;
        Ok(())
    }).unwrap();
    for (sql, code, field, expected) in [
        ("DELETE FROM runtime_events WHERE task_id='t' AND type='REVIEW_NOT_REQUIRED'",
            "completion_review_missing", "required", json!("current_review_binding")),
        ("DELETE FROM runtime_events WHERE task_id='t' AND type='VERIFICATION_PASSED'",
            "completion_verification_missing", "missing_verification", json!([["true"]])),
        ("UPDATE runtime_events SET payload_json=json_set(payload_json,'$.checks',json('[]'))
            WHERE task_id='t' AND type='VERIFICATION_PASSED'",
            "completion_verification_missing", "verification_gaps",
            json!([{"command_index":0,"argv":["true"],"reason":"missing_receipt"}])),
        ("DELETE FROM runtime_requests WHERE task_id='t' AND operation='verification_command'",
            "completion_verification_missing", "verification_gaps",
            json!([{"command_index":0,"argv":["true"],"reason":"receipt_missing_or_replayed","receipt":"pass"}])),
    ] {
        // The entire attempted certification rolls back after the refusal.
        let error = store.write(|db| {
            db.execute(sql, [])?;
            complete_tx(db, "t", &snapshot)
        }).unwrap_err();
        assert_eq!(error.code(), code);
        let CoreError::CompletionGap { detail, .. } = error else {
            panic!("expected completion gap");
        };
        assert_eq!(detail[field], expected);
    }
    store.write(|db| complete_tx(db, "t", &snapshot)).unwrap();
}
/// A direct answer after planned work reports the goal outcomes too; only the
/// owner's own close-as-is answer lets one stay not done, and it is disclosed.
#[test]
fn an_answer_after_planned_work_needs_outcomes_and_discloses_an_owner_closed_gap() {
    let (p, s, o, mut e) = setup();
    e.artifacts.insert("r".into(), "f".repeat(64));
    with_outcomes(&s);
    verify(&s, &o, &e, "pass", 0);
    let q = s
        .write(|db| {
            skill_proposals::request(db, &p.0, "t", "coordinator", "q",
                &json!({"question":"The push needs credentials. Close as is?","recommended":1,"options":["Close as is","Wait"],"request_key":"q"}))
        })
        .unwrap();
    s.write(|db| {
        assert!(waits::answer_tx(
            db,
            "t",
            q["question_id"].as_str().unwrap(),
            "Close as is",
            "text",
            Some("client")
        )?);
        Ok(())
    })
    .unwrap();
    let answer = |key: &str, outcomes: Value| {
        s.write(|db| {
            lifecycle::reconciliation::submit_answer_tx(db, "t", "coordinator", key,
                &json!({"text":"Prepared; the push was not done","request_key":key,"outcomes":outcomes}), Some(&e))
        })
    };
    assert_eq!(
        answer("a1", Value::Null).unwrap_err().code(),
        "final_outcomes_required"
    );
    answer(
        "a2",
        json!([{"id":"prepare","status":"done","evidence":"r"},{"id":"push","status":"not_done"}]),
    )
    .unwrap();
    let text: String = s
        .read(|db| {
            Ok(db.query_row(
                "SELECT synthesis FROM runtime_tasks WHERE task_id='t'",
                [],
                |r| r.get(0),
            )?)
        })
        .unwrap();
    assert!(
        text.contains("## Goal not fully met (owner's decision)")
            && text.contains("pushed to GitHub"),
        "{text}"
    );
    s.write(|db| complete_tx(db, "t", &e)).unwrap();
}

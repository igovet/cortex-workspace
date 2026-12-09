//! Sprint impact checks: an owner change of a sprint member with unstarted drafts
//! left requires a verdict before the task may finish.
mod support;
use cortex_core::{
    lifecycle::{
        self,
        completion::{complete_tx, EvidenceSnapshot},
        review, sprint_impact, TaskMachine,
    },
    Store,
};
use serde_json::json;
use support::Project;

fn setup() -> (Project, Store) {
    let p = Project::new();
    let s = p.open();
    TaskMachine::new(&s).create("t", "goal", "owner").unwrap();
    s.write(|db| {
        db.execute("INSERT INTO workspace_projects VALUES ('p',?,'owner','now',1)", [p.0.to_str()])?;
        for id in ["d1", "d2"] {
            db.execute(
                "INSERT INTO workspace_tasks(task_id,project_id,description,created_at) VALUES (?,'p','Draft','now')",
                [id],
            )?;
        }
        db.execute("UPDATE runtime_tasks SET state='RECONCILING',synthesis='Done' WHERE task_id='t'", [])?;
        Ok(())
    })
    .unwrap();
    (p, s)
}

fn checks(s: &Store) -> i64 {
    s.read(|db| {
        Ok(db.query_row(
            "SELECT count(*) FROM runtime_events WHERE task_id='t' AND type='SPRINT_IMPACT_CHECK_REQUIRED'",
            [],
            |r| r.get(0),
        )?)
    })
    .unwrap()
}

fn complete(s: &Store) -> String {
    s.write(|db| {
        Ok(complete_tx(db, "t", &EvidenceSnapshot::default())
            .err()
            .map(|e| e.code().to_owned()))
    })
    .unwrap()
    .unwrap_or_default()
}

#[test]
fn only_owner_triggers_with_unstarted_members_require_a_check() {
    let (_p, s) = setup();
    // Not bound to a sprint: nothing.
    s.write(|db| lifecycle::event_tx(db, "t", "USER_ANSWER_RECEIVED", json!({})).map(|_| ()))
        .unwrap();
    assert_eq!(checks(&s), 0);
    s.write(|db| sprint_impact::bind_tx(db, "t", "sp", &["d1".into(), "d2".into()]))
        .unwrap();
    // A worker scope request and a non-owner reopen are not triggers.
    s.write(|db| {
        lifecycle::event_tx(db, "t", "SCOPE_REQUEST_RECORDED", json!({}))?;
        lifecycle::event_tx(db, "t", "TASK_REOPENED", json!({"origin":"verification"}))?;
        Ok(())
    })
    .unwrap();
    assert_eq!(checks(&s), 0);
    let trigger = s
        .write(|db| lifecycle::event_tx(db, "t", "STEERING_DELIVERED", json!({"request":"m1"})))
        .unwrap();
    assert_eq!(checks(&s), 1);
    assert_eq!(
        s.read(|db| sprint_impact::pending(db, "t")).unwrap(),
        Some(trigger)
    );
    // Every recorded member started: no check.
    s.write(|db| {
        db.execute("UPDATE workspace_tasks SET execution_id='x'", [])?;
        lifecycle::event_tx(db, "t", "TASK_REOPENED", json!({"origin":"owner_rework"}))?;
        Ok(())
    })
    .unwrap();
    assert_eq!(checks(&s), 1);
}

#[test]
fn completion_waits_for_a_verdict_and_unchanged_clears_it() {
    let (_p, s) = setup();
    s.write(|db| sprint_impact::bind_tx(db, "t", "sp", &["d1".into()]))
        .unwrap();
    let trigger = s
        .write(|db| lifecycle::event_tx(db, "t", "WORKER_USER_ANSWER_RECEIVED", json!({})))
        .unwrap();
    assert_eq!(complete(&s), "sprint_impact_pending");
    s.write(|db| sprint_impact::record_pending_tx(db, "t"))
        .unwrap();
    assert!(s
        .read(|db| sprint_impact::prompt(db, "t"))
        .unwrap()
        .contains(&format!("trigger {trigger}")));
    // A stale trigger is refused; the newest one records the verdict.
    let args = |key: &str, t: i64| json!({"request_key":key,"trigger":t,"verdict":"unchanged","reason":"Not affected"});
    let stale = s
        .write(|db| sprint_impact::submit_tx(db, "t", "c", "k0", &args("k0", trigger - 1), None))
        .unwrap_err();
    assert_eq!(stale.code(), "sprint_impact_trigger_stale");
    let reply = s
        .write(|db| sprint_impact::submit_tx(db, "t", "c", "k1", &args("k1", trigger), None))
        .unwrap();
    assert_eq!(reply["verdict"], "unchanged");
    assert_eq!(s.read(|db| sprint_impact::pending(db, "t")).unwrap(), None);
    assert_ne!(complete(&s), "sprint_impact_pending");
    assert_eq!(
        s.read(|db| sprint_impact::feed_line(db, "t"))
            .unwrap()
            .unwrap()["outcome"],
        "unchanged"
    );
}

fn revise(s: &Store, key: &str, trigger: i64) -> serde_json::Value {
    let checked = sprint_impact::Checked {
        revision_id: format!("sr_{key}"),
        sprint_id: "sp".into(),
        base_graph_revision: "g".into(),
        changes: json!([{"op":"update","member_id":"d1","expected_version":"1","description":"New"}]),
        affected: vec!["d1".into()],
        cancel: vec![],
        started_affected: vec![],
        context: json!([]),
        review_projection: json!([]),
        review_complexity: "normal".into(),
    };
    let args = json!({"request_key":key,"trigger":trigger,"verdict":"revise","reason":"Changed"});
    s.write(|db| sprint_impact::submit_tx(db, "t", "c", key, &args, Some(checked)))
        .unwrap()
}

fn finish_review(s: &Store, verdict: &str) {
    s.write(|db| {
        db.execute(
            "UPDATE runtime_nodes SET status='completed',result_json=? WHERE task_id='t' AND status='pending'",
            [json!({"verdict":verdict,"findings":[{"node":"d1","files":[],"fix":"Name the verification criterion"}],"report_ref":"r"}).to_string()],
        )?;
        review::advance_tx(db, "t")
    })
    .unwrap();
}

fn state(s: &Store) -> String {
    s.read(|db| {
        Ok(db.query_row(
            "SELECT state FROM runtime_tasks WHERE task_id='t'",
            [],
            |r| r.get(0),
        )?)
    })
    .unwrap()
}

#[test]
fn a_revision_is_reviewed_and_resolved_only_once_settled() {
    let (_p, s) = setup();
    s.write(|db| sprint_impact::bind_tx(db, "t", "sp", &["d1".into()]))
        .unwrap();
    let trigger = s
        .write(|db| lifecycle::event_tx(db, "t", "USER_ANSWER_RECEIVED", json!({})))
        .unwrap();
    assert_eq!(revise(&s, "a", trigger)["review"], "scheduled");
    assert_eq!(state(&s), "REVIEWING");
    s.write(|db| {
        db.execute(
            "UPDATE runtime_nodes SET assignment_ref='review' WHERE task_id='t' AND status='pending'",
            [],
        )?;
        let empty = review::finding_scope_errors(db, "t", "review", &[], true)?;
        assert!(empty.sprint_findings_required);
        let valid = review::finding_scope_errors(
            db, "t", "review",
            &[json!({"node":"d1","files":[],"fix":"Name the verification criterion"})], true,
        )?;
        assert!(valid.references.is_empty() && valid.files.is_empty());
        let invalid = review::finding_scope_errors(
            db, "t", "review",
            &[json!({"node":"d2","files":[],"fix":"Name the verification criterion"})], true,
        )?;
        assert_eq!(invalid.references.len(), 1);
        Ok(())
    }).unwrap();
    let held = s.read(|db| sprint_impact::revisions(db, "t")).unwrap();
    assert_eq!(held[0]["held"], json!(["d1"]));
    // Findings return it to the coordinator's state; the check stays open.
    finish_review(&s, "REQUEST_CHANGES");
    assert_eq!(state(&s), "RECONCILING");
    assert_eq!(
        s.read(|db| sprint_impact::revisions(db, "t")).unwrap()[0]["status"],
        "changes_requested"
    );
    assert!(s
        .read(|db| sprint_impact::prompt(db, "t"))
        .unwrap()
        .contains("requested changes"));
    // A new revision supersedes it; approval still waits for the service.
    revise(&s, "b", trigger);
    let objective: String = s
        .read(|db| {
            Ok(db.query_row(
                "SELECT objective FROM runtime_nodes WHERE task_id='t' AND status='pending'",
                [],
                |r| r.get(0),
            )?)
        })
        .unwrap();
    assert!(objective.contains("Previous independent review findings"));
    assert!(objective.contains("Name the verification criterion"));
    finish_review(&s, "APPROVE");
    let all = s.read(|db| sprint_impact::revisions(db, "t")).unwrap();
    assert_eq!(
        (all[0]["status"].as_str(), all[1]["status"].as_str()),
        (Some("superseded"), Some("approved"))
    );
    assert_eq!(complete(&s), "sprint_impact_pending");
    s.write(|db| {
        sprint_impact::settle_tx(
            db,
            "t",
            "sr_b",
            sprint_impact::Settlement::Applied {
                actor: "runtime",
                payload: json!({"updated":["d1"],"added":[]}),
            },
        )
    })
    .unwrap();
    assert_eq!(s.read(|db| sprint_impact::pending(db, "t")).unwrap(), None);
    let line = s
        .read(|db| sprint_impact::feed_line(db, "t"))
        .unwrap()
        .unwrap();
    assert_eq!(
        (line["outcome"].as_str(), line["updated"].clone()),
        (Some("applied"), json!(["d1"]))
    );
    assert_eq!(
        s.read(|db| sprint_impact::revisions(db, "t")).unwrap()[1]["held"],
        json!([])
    );
}

#[test]
fn a_revision_review_never_binds_the_tasks_own_completion() {
    let (_p, s) = setup();
    s.write(|db| sprint_impact::bind_tx(db, "t", "sp", &["d1".into()]))
        .unwrap();
    let trigger = s
        .write(|db| lifecycle::event_tx(db, "t", "USER_ANSWER_RECEIVED", json!({})))
        .unwrap();
    revise(&s, "a", trigger);
    finish_review(&s, "APPROVE");
    s.write(|db| {
        sprint_impact::settle_tx(
            db,
            "t",
            "sr_a",
            sprint_impact::Settlement::AwaitingOwner {
                reason: "owner_decision",
            },
        )
    })
    .unwrap();
    // The revision's approval is not the task's review: completion still has its own gates.
    let code = complete(&s);
    assert!(
        !code.is_empty() && code != "sprint_impact_pending",
        "{code}"
    );
}

#[test]
fn later_graph_approval_keeps_the_code_review_binding_and_still_detects_file_drift() {
    use cortex_core::{
        lifecycle::completion::{self, task_files_digest},
        ownership::OwnerEpoch,
        ports::CommandObservation,
    };

    for (sealed, task_file_changed, checkout_changed) in [
        (false, false, true), // An unbound checkout change does not invalidate this live check.
        (false, true, true),
        (true, false, false),
        (true, false, true), // The sealed check also binds the whole source snapshot.
    ] {
        let (_p, s) = setup();
        let owner = OwnerEpoch {
            owner: "owner".into(),
            epoch: 1,
        };
        let report_digest = "r".repeat(64);
        let mut evidence = EvidenceSnapshot {
            project_digest: Some("a".repeat(64)),
            task_files: [("src/lib.rs".into(), "sha256:reviewed".into())].into(),
            artifacts: [("r".into(), report_digest.clone())].into(),
            ..Default::default()
        };
        let paths = ["src/lib.rs".to_owned()];
        let reviewed_digest = task_files_digest(&paths, &evidence).unwrap();
        let argv: Vec<String> = if sealed {
            vec!["cortex-verify-container".into()]
        } else {
            vec!["test".into(), "-f".into(), "src/lib.rs".into()]
        };
        let trigger = s.write(|db| {
            sprint_impact::bind_tx(db, "t", "sp", &["d1".into()])?;
            db.execute("UPDATE runtime_tasks SET state='VERIFYING',revision=1,plan_json=? WHERE task_id='t'",
                [json!({"verification":[argv]}).to_string()])?;
            db.execute("INSERT INTO reports VALUES ('r','t','report','review.md','now')", [])?;
            let result = json!({"verdict":"APPROVE","report_ref":"r","report_digest":report_digest,
                "review_digest":reviewed_digest,"review_binding":"task_files","checks":[]});
            db.execute(
                "INSERT INTO runtime_nodes VALUES ('t',1,'_review_1','worker-code-reviewer','Review','[]','[]','review','completed','code-review',?)",
                [result.to_string()],
            )?;
            lifecycle::event_tx(db, "t", "REVIEW_PACKET",
                json!({"assignment_ref":"code-review","binding":{"kind":"task_files","paths":paths}}))?;
            let approved = lifecycle::event_tx(db, "t", "WORKER_COMPLETED",
                json!({"assignment_ref":"code-review","result":result}))?;
            if sealed {
                let output = json!({
                    "tool_call_ref":"check",
                    "source_evidence":{"kind":"immutable_snapshot","source_digest":evidence.project_digest},
                    "observation":{"complete":true,"exit_code":0,"output_truncated":false}
                });
                lifecycle::request_tx(db, "t", "native-verifier-output", "check",
                    "native_command_output", &output, || Ok(output.clone()))?;
            }
            let check = completion::retain_check_tx(db, "t", &owner, "check", &argv,
                &CommandObservation { complete: true, exit_code: Some(0), receipt_ref: "check".into() },
                &evidence)?;
            assert_eq!(check["review_event"], approved);
            assert!(completion::record_verification_tx(db, "t", &["check".into()], &evidence)?);
            lifecycle::event_tx(db, "t", "USER_ANSWER_RECEIVED", json!({}))
        }).unwrap();
        assert_eq!(revise(&s, "a", trigger)["review"], "scheduled");
        s.write(|db| {
            let graph_result = json!({"verdict":"APPROVE","report_ref":"r","report_digest":report_digest,
                "review_digest":"b".repeat(64),"review_binding":"task_files","checks":[]});
            assert_eq!(db.execute("UPDATE runtime_nodes SET status='completed',assignment_ref='graph-review',result_json=?
                WHERE task_id='t' AND status='pending'", [graph_result.to_string()])?, 1);
            lifecycle::event_tx(db, "t", "REVIEW_PACKET", json!({"assignment_ref":"graph-review",
                "binding":{"kind":"task_files","paths":["sprint-graph"]}}))?;
            lifecycle::event_tx(db, "t", "WORKER_COMPLETED",
                json!({"assignment_ref":"graph-review","result":graph_result}))?;
            review::advance_tx(db, "t")?;
            sprint_impact::settle_tx(db, "t", "sr_a", sprint_impact::Settlement::Applied {
                actor: "runtime", payload: json!({"updated":["d1"],"added":[]}),
            })?;
            assert_eq!(completion::bound_files_tx(db, "t")?.into_iter().collect::<Vec<_>>(), paths);
            assert_eq!(completion::current_binding_digest(db, "t", &evidence)?, reviewed_digest);
            Ok(())
        }).unwrap();
        if task_file_changed {
            evidence
                .task_files
                .insert("src/lib.rs".into(), "sha256:changed".into());
        }
        if checkout_changed {
            evidence.project_digest = Some("c".repeat(64));
        }
        let result = s.write(|db| complete_tx(db, "t", &evidence));
        if task_file_changed || (sealed && checkout_changed) {
            let refusal = result.unwrap_err();
            assert_eq!(refusal.code(), "completion_project_revision_changed");
            let cortex_core::CoreError::CompletionRevisionDrift(evidence) = refusal else {
                panic!("expected structured drift evidence");
            };
            if task_file_changed {
                assert_eq!(evidence["scope"], "task_files");
                assert_eq!(evidence["expected_digest"], reviewed_digest);
                assert_ne!(evidence["observed_digest"], reviewed_digest);
                assert_eq!(evidence["inputs"]["changed_paths"], json!(["src/lib.rs"]));
                assert_eq!(evidence["inputs"]["changed_path_count"], 1);
            } else {
                assert_eq!(
                    evidence["comparison"],
                    "sealed_source_vs_completion_snapshot"
                );
                assert_eq!(evidence["scope"], "checkout");
                assert_eq!(evidence["expected_digest"], "a".repeat(64));
                assert_eq!(evidence["observed_digest"], "c".repeat(64));
                assert_eq!(evidence["check_index"], 0);
                assert!(evidence["inputs"].is_null());
            }
            assert_eq!(state(&s), "RECONCILING");
        } else {
            result.unwrap();
            assert_eq!(state(&s), "COMPLETED");
        }
    }
}

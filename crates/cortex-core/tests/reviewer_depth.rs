//! Reviewer coverage choices and coordinator decisions at the review limit.
mod support;

use cortex_core::lifecycle::{completion, event_tx, TaskMachine};
use serde_json::json;
use sha2::{Digest, Sha256};
use support::Project;

#[test]
fn review_limit_exposes_prior_reports_before_the_coordinator_can_choose_a_new_approach() {
    use cortex_core::lifecycle::{automatic, domain};
    use cortex_core::TaskState;

    let project = Project::new();
    let store = project.open();
    TaskMachine::new(&store)
        .create("t", "Align implementation with guide", "owner")
        .unwrap();
    store.write(|db| {
        event_tx(db, "t", "AUTOMATIC_POLICY_BOUND", json!({"policy":automatic::POLICY}))?;
        let plan = json!({"tasks":[
            {"id":"api","role":"worker-general","scope":["src"],"objective":"API","dependencies":[]},
            {"id":"guide","role":"worker-general","scope":["docs"],"objective":"Guide","dependencies":[]}
        ],"verification":[["make","check"]]});
        db.execute("UPDATE runtime_tasks SET state='REVIEWING',revision=1,review_cycle=2,plan_json=? WHERE task_id='t'",
            [plan.to_string()])?;
        for node in &["api","guide"] {
            let scope = if *node == "api" { "src" } else { "docs" };
            db.execute("INSERT INTO runtime_nodes VALUES ('t',1,?,'worker-general',?,'[]',?,'execution','completed',?,?)",
                (*node, *node, json!([scope]).to_string(), format!("writer-{node}"),
                    json!({"report_ref":format!("report-{node}")}).to_string()))?;
        }
        for (cycle, fix) in [(1,"Verify defaults"),(2,"Use one port in both places")] {
            let result = json!({"verdict":"REQUEST_CHANGES","report_ref":format!("review-report-{cycle}"),
                "findings":[{"node":"api","cross_cutting":true,"files":["src/api.rs","docs/api.md"],"fix":fix}]});
            db.execute("INSERT INTO runtime_nodes VALUES ('t',1,?,'worker-code-reviewer','Review',
                '[]','[\"**\"]','review','completed',?,?)",
                (format!("_review_{cycle}"),format!("review-{cycle}"),result.to_string()))?;
        }
        domain::stop_tx(db, "t", "review_cycle_limit")?;
        let decision = automatic::owed(db, "t")?.expect("coordinator decision");
        let packet = &decision.evidence["review_recovery"];
        assert_eq!(packet["report_ref"], "review-report-2");
        assert_eq!(packet["history"][0]["report_ref"], "review-report-1");
        assert_eq!(packet["history"][0]["first_finding_preview"], "Verify defaults");
        assert_eq!(packet["findings"][0]["fix"], "Use one port in both places");
        assert_eq!(packet["assignments"], json!([
            {"node":"api","files":["src/api.rs"]},{"node":"guide","files":["docs/api.md"]}
        ]));
        assert!(automatic::resume_tx(db, "t", decision.event)?.is_none());
        support::coordinator_selects_strategy(
            db, "t", "repair", "Replace the split with one shared contract test before changing either file.",
        )?;
        let chosen = automatic::owed(db, "t")?.expect("chosen recovery strategy");
        assert_eq!(chosen.evidence["strategy"], "repair");
        automatic::resume_tx(db, "t", chosen.event)?.expect("return to planning");
        assert_eq!(domain::task_tx(db, "t")?, (TaskState::Planning, 1));
        let fixes: i64 = db.query_row("SELECT count(*) FROM runtime_nodes WHERE task_id='t' AND node_id GLOB '_fix_*'",
            [], |r| r.get(0))?;
        assert_eq!(fixes, 0);
        Ok(())
    }).unwrap();
}

#[test]
fn reviewer_can_choose_ranges_context_or_complete_text_within_the_same_access() {
    let path = "source.rs";
    let hash = format!("{:x}", Sha256::digest(b"1\n2\n3\n4\n5\n6\n7\n8\n9\n10\n"));
    let key = format!("file-read:{:x}", Sha256::digest(path.as_bytes()));
    for (name, complete, lines, stale, accepted) in [
        ("mandatory ranges", false, vec![2, 3, 7, 8], false, true),
        ("extra context", false, (1..=9).collect(), false, true),
        ("whole file", true, vec![], false, true),
        ("missing line", false, vec![2, 3, 8], false, false),
        ("old version", true, vec![], true, false),
    ] {
        let project = Project::new();
        let store = project.open();
        TaskMachine::new(&store)
            .create("t", "Review", "owner")
            .unwrap();
        store.write(|db| {
            db.execute_batch(
                "UPDATE runtime_tasks SET state='REVIEWING',revision=1 WHERE task_id='t';
                 INSERT INTO runtime_nodes VALUES ('t',1,'_review_1','worker-code-reviewer','Review',
                    '[]','[\"source.rs\"]','review','running','a',NULL);
                 INSERT INTO trusted_channels(channel_id,secret_hash,task_id,principal_thread_id,role,
                    assignment_id,attempt_id,owner_epoch,issued_at)
                    VALUES ('channel','fixture','t','thread','worker','a','attempt',1,'now');",
            )?;
            event_tx(db, "t", "REVIEW_PACKET", json!({
                "assignment_ref":"a","node":"_review_1",
                "packet":{"read_scope_covers_change":true,"read_scope":[path],
                    "changed_files":{"complete":true,"attribution_complete":true,"files":[
                        {"path":path,"required":true,"current_sha256":hash,
                         "review_lines":[[2,3],[7,8]],"read_windows":[[2,8]]},
                        {"path":"optional.md","required":false,"current_sha256":"b".repeat(64)}
                    ]}}
            }))?;
            let read_hash = if stale { "c".repeat(64) } else { hash.clone() };
            db.execute("INSERT INTO runtime_requests VALUES ('t',?,'channel','native_file_read',?,?)",
                (&key, &read_hash, json!({"observed":true,"complete":complete,
                    "sha256":read_hash,"lines":lines}).to_string()))?;
            let status = completion::review_coverage_status_tx(
                db, "t", "a", None, |file| file == path, |file| {
                    assert_eq!(file, path);
                    Some(hash.clone())
                },
            )?;
            assert_eq!(status["all_current_versions_read"], accepted, "{name}");
            let gap = completion::outstanding_tx(db, "t", "a", "review",
                &json!({"verdict":"APPROVE","checks":[]}))?;
            assert_eq!(gap.map(|(code, _)| code),
                (!accepted).then_some("review_file_coverage_required"), "{name}");
            let denied = completion::review_coverage_status_tx(
                db, "t", "a", None, |_| false, |_| panic!("denied read"),
            )?;
            assert_eq!(denied["redacted_required"], 1);
            assert_eq!(denied["all_current_versions_read"], false);
            Ok(())
        }).unwrap();
    }
}

#[tokio::test]
async fn unstable_checkout_accepts_only_noncertifying_review_handoff() {
    let (root, store, _, _) = fixture("review");
    struct Scratch(std::path::PathBuf);
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let _scratch = Scratch(root.clone());
    let path = root.join("source.txt");
    std::fs::write(&path, "original revision\n").unwrap();
    let baseline = crate::native_effects::observe(root.clone()).await.unwrap();
    let predecessor = json!({"summary":"Previously retained result","checks":[]});
    let owner = cortex_core::ownership::OwnerEpoch {
        owner: "owner".into(),
        epoch: 1,
    };
    let credential = store.write(|db| {
        db.execute("UPDATE runtime_tasks SET state='REVIEWING',revision=1,plan_json='{}' WHERE task_id='t'", [])?;
        db.execute("INSERT INTO runtime_nodes VALUES ('t',1,'work','worker-backend-dev','Work','[]','[]','execution','completed','prior',?)",
            [predecessor.to_string()])?;
        db.execute("INSERT INTO runtime_nodes VALUES ('t',1,'_review_1','worker-code-reviewer','Review','[]','[]','review','running','a',NULL)", [])?;
        completion::start_review_tx(db, "t", "a", &baseline)?;
        channels::issue_tx(db, "t", &owner, channels::Principal::Worker { assignment:"a" })
    }).unwrap();
    store
        .write(|db| channels::bind_session_tx(db, &credential, "unstable-review-session"))
        .unwrap();
    let identity = store
        .read(|db| channels::authenticate(db, &credential.channel_id, credential.secret(), true))
        .unwrap();
    let report_text = cortex_core::assignment_brief::skeleton("worker-code-reviewer", "review")
        ["sections"]
        .as_array()
        .unwrap()
        .iter()
        .fold(String::from("# Review\n"), |mut text, section| {
            text.push_str(&format!(
                "\n{}\n\nThe observed checkout kept changing.\n",
                section["heading"].as_str().unwrap()
            ));
            text
        });
    let mut args = json!({"request_key":"approve","report":report_text,"summary":"Review remains incomplete because the checkout keeps changing.",
        "verdict":"APPROVE","checks":[],"goal_coverage":[]});
    let schema = cortex_engine::schema::catalogue(
        "worker",
        identity.profile.as_deref(),
        identity.stage.as_deref(),
    )
    .unwrap()
    .into_iter()
    .find(|tool| tool["name"] == "result_submit")
    .unwrap()["inputSchema"]
        .clone();
    let submit_current = |args: &Value, snapshot| {
        cortex_engine::schema::validate(&schema, args).unwrap();
        submit(&store, &credential, &identity, args, snapshot, &[])
    };
    let max = lifecycle::MAX_REVIEW_REBINDS;
    for n in 1..=max + 1 {
        std::fs::write(&path, format!("distinct revision {n}\n")).unwrap();
        let snapshot = crate::native_effects::observe(root.clone()).await.unwrap();
        args["request_key"] = json!(format!("approve-{n}"));
        let err = submit_current(&args, snapshot).unwrap_err();
        assert_eq!(
            err.code(),
            if n <= max {
                "review_project_revision_changed"
            } else {
                "review_project_revision_unstable"
            }
        );
    }
    let bindings = || {
        store.read(|db| {
        let mut rows = db.prepare("SELECT id,payload_json FROM runtime_events WHERE task_id='t' AND type='REVIEW_STARTED' ORDER BY id")?;
        let rows = rows.query_map([], |row| Ok((row.get::<_,i64>(0)?,row.get::<_,String>(1)?)))?;
        Ok(rows.collect::<Result<Vec<_>,_>>()?)
    }).unwrap()
    };
    let retained_bindings = bindings();
    args["verdict"] = json!("INCOMPLETE");
    args["not_covered"] = json!([{"item":"Current checkout","blocker":"other_role_work",
        "reason":"The checkout revision keeps changing between verdict submissions."}]);
    std::fs::write(&path, "the checkout changed before refused-key replay\n").unwrap();
    let replay = crate::native_effects::observe(root.clone()).await.unwrap();
    assert_eq!(
        submit_current(&args, replay).unwrap_err().code(),
        "review_resubmit_required"
    );
    std::fs::write(&path, "the checkout changed before a claim\n").unwrap();
    args["request_key"] = json!("handoff-with-claim");
    args["goal_coverage"] = json!([{"id":"work","delivered":true}]);
    let claim = crate::native_effects::observe(root.clone()).await.unwrap();
    assert_eq!(
        submit_current(&args, claim).unwrap_err().code(),
        "review_project_revision_unstable"
    );
    let unstable_event = store
        .read(|db| {
            Ok(db.query_row(
        "SELECT max(id) FROM runtime_events WHERE task_id='t' AND type='REVIEW_REVISION_UNSTABLE'",
        [], |row| row.get::<_,i64>(0),
    )?)
        })
        .unwrap();
    std::fs::write(&path, "the checkout changed again before handoff\n").unwrap();
    args["request_key"] = json!("handoff");
    args["goal_coverage"] = json!([]);
    let snapshot = crate::native_effects::observe(root.clone()).await.unwrap();
    let receipt = submit_current(&args, snapshot).unwrap();
    assert_eq!(receipt["certified"], false);
    let report = receipt["report_ref"].as_str().unwrap();
    let page = Publisher::new(&store)
        .read_report("t", report, None, 4_000)
        .unwrap();
    assert!(page
        .markdown
        .contains("The observed checkout kept changing."));
    store
        .write(|db| {
            let raw: String = db.query_row(
                "SELECT result_json FROM runtime_nodes WHERE assignment_ref='a'",
                [],
                |row| row.get(0),
            )?;
            let result: Value = serde_json::from_str(&raw)?;
            assert_eq!(result["verdict"], "INCOMPLETE");
            assert_eq!(result["not_covered"], args["not_covered"]);
            assert_eq!(result["report_ref"], report);
            assert_eq!(result["report_digest"], page.sha256);
            assert_eq!(result["review_binding"], "unstable_checkout_handoff");
            assert!(result["review_digest"].is_null() && result["project_digest"].is_null());
            assert!(unstable_event > retained_bindings.last().unwrap().0);
            lifecycle::review::advance_tx(db, "t")?;
            assert_eq!(
                lifecycle::domain::task_tx(db, "t")?.0,
                TaskState::Recovering
            );
            let events = |kind| {
                db.query_row(
                    "SELECT count(*) FROM runtime_events WHERE task_id='t' AND type=?",
                    [kind],
                    |row| row.get::<_, i64>(0),
                )
            };
            assert_eq!(events("REVIEW_UNSTABLE_HANDOFF")?, 1);
            assert_eq!(
                db.query_row(
                    "SELECT json_extract(payload_json,'$.instability_event') FROM runtime_events
                 WHERE task_id='t' AND type='REVIEW_UNSTABLE_HANDOFF'",
                    [],
                    |row| row.get::<_, i64>(0),
                )?,
                unstable_event
            );
            assert_eq!(events("RETURNED_TO_COORDINATOR")?, 1);
            assert_eq!(events("REVIEW_APPROVED")?, 0);
            assert_eq!(events("VERIFICATION_STARTED")?, 0);
            let previous: String = db.query_row(
                "SELECT result_json FROM runtime_nodes WHERE assignment_ref='prior'",
                [],
                |row| row.get(0),
            )?;
            assert_eq!(previous, predecessor.to_string());
            Ok(())
        })
        .unwrap();
    assert_eq!(bindings(), retained_bindings);
}

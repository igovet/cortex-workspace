use super::synthesis_reply;
use rusqlite::Connection;
use serde_json::{json, Value};

#[test]
fn only_missing_outcome_evidence_returns_to_the_coordinator() {
    let mut store = Connection::open_in_memory().unwrap();
    store
        .execute_batch(include_str!("../../../cortex-core/src/store/schema.sql"))
        .unwrap();
    let db = store.transaction().unwrap();
    db.execute("INSERT INTO tasks VALUES ('t','/fixture','now')", [])
        .unwrap();
    let plan = json!({"outcomes":[
        {"id":"work","statement":"Make the change"},
        {"id":"docs","statement":"Document it"},
        {"id":"demo","statement":"Demonstrate it"},
        {"id":"audit","statement":"Audit it"}
    ]});
    db.execute(
        "INSERT INTO runtime_tasks(task_id,state,revision,goal,plan_json,created_at,updated_at)
         VALUES ('t','RECONCILING',3,'Produce the result',?,'now','now')",
        [plan.to_string()],
    )
    .unwrap();
    let mut args = json!({"text":"Ready.","outcomes":[
        {"id":"work","status":"done","evidence":"retained work report"},
        {"id":"docs","status":"done"},
        {"id":"demo","status":"done","evidence":"  "},
        {"id":"obsolete","status":"done"}
    ]});
    let refusal = synthesis_reply(&db, "t", &args).unwrap();
    assert_eq!(refusal["isError"], true);
    let detail = &refusal["structuredContent"];
    assert_eq!(detail["code"], "final_outcome_evidence_required");
    assert_eq!(detail["missing_evidence_for"], json!(["demo", "docs"]));
    assert_eq!(detail["missing_outcome_ids"], json!(["audit"]));
    assert_eq!(detail["unknown_outcome_ids"], json!(["obsolete"]));
    assert_eq!(detail["recorded"], false);
    assert_eq!(detail["next"], crate::native_tool_errors::SILENT_RETRY);
    assert_eq!(
        serde_json::from_str::<Value>(refusal["content"][0]["text"].as_str().unwrap()).unwrap(),
        *detail
    );
    assert!(!detail.to_string().contains("retained work report"));

    db.execute(
        "INSERT INTO runtime_nodes VALUES ('t',3,'work','worker-general','Work','[]','[]','execution','completed','a',?)",
        [json!({"checks":[{"name":"Device test","outcome":"not_run"},{"name":"Browser test","outcome":"unverified"}]}).to_string()],
    ).unwrap();
    args["not_verified"] = json!([{"item":"Superseded check","blocker":"No device"}]);
    let combined = synthesis_reply(&db, "t", &args).unwrap();
    let gaps = &combined["structuredContent"];
    assert_eq!(gaps["code"], "synthesis_gaps_undisclosed");
    assert_eq!(
        gaps["required_not_verified"],
        json!(["Browser test", "Device test"])
    );
    assert_eq!(
        gaps["unrecognized_not_verified"],
        json!(["Superseded check"])
    );
    assert_eq!(gaps["missing_evidence_for"], detail["missing_evidence_for"]);
    assert_eq!(gaps["missing_outcome_ids"], detail["missing_outcome_ids"]);
    assert_eq!(gaps["unknown_outcome_ids"], detail["unknown_outcome_ids"]);
    for (kept, missing) in [
        ("Browser test", "Device test"),
        ("Device test", "Browser test"),
    ] {
        args["not_verified"] = json!([
            {"item":kept,"blocker":"Private blocker text"},
            {"item":"Superseded check","blocker":"No device"}
        ]);
        let reply = synthesis_reply(&db, "t", &args).unwrap();
        let retry = &reply["structuredContent"];
        assert_eq!(retry["required_not_verified"], json!([missing]));
        assert_eq!(
            retry["unrecognized_not_verified"],
            json!(["Superseded check"])
        );
        assert_eq!(
            retry["all_required_not_verified"],
            json!(["Browser test", "Device test"])
        );
        assert_eq!(retry["recorded"], false);
        assert!(!reply.to_string().contains("Private blocker text"));
        assert_eq!(
            serde_json::from_str::<Value>(reply["content"][0]["text"].as_str().unwrap()).unwrap(),
            *retry
        );
    }
    let large: Vec<_> = (0..60)
        .map(|i| format!("Check {i} {}", "x".repeat(75)))
        .collect();
    let checks = large
        .iter()
        .map(|name| json!({"name":name,"outcome":"not_run"}))
        .collect::<Vec<_>>();
    db.execute(
        "INSERT INTO runtime_nodes VALUES ('t',3,'extra','worker-general','Extra','[]','[]','execution','completed','b',?)",
        [json!({"checks":checks}).to_string()],
    ).unwrap();
    args["not_verified"] = json!(large
        .iter()
        .map(|name| json!({"item":name,"blocker":"Unavailable"}))
        .collect::<Vec<_>>());
    let oversized = synthesis_reply(&db, "t", &args).unwrap();
    let retry = &oversized["structuredContent"];
    assert!(retry.get("all_required_not_verified").is_none());
    assert_eq!(retry["all_required_not_verified_omitted_count"], 62);
    assert_eq!(
        retry["required_not_verified"],
        json!(["Browser test", "Device test"])
    );
    db.execute("DELETE FROM runtime_nodes WHERE node_id='extra'", [])
        .unwrap();
    args["not_verified"] = json!([
        {"item":"Browser test","blocker":"Browser unavailable"},
        {"item":"Device test","blocker":"No device"}
    ]);
    args["outcomes"][1]["evidence"] = json!("Guide");
    args["outcomes"][2]["evidence"] = json!("Walkthrough");
    args["outcomes"][3] = json!({"id":"audit","status":"not_done"});
    let unfinished = synthesis_reply(&db, "t", &args).unwrap();
    assert_eq!(
        unfinished["structuredContent"]["code"],
        "completion_goal_not_met"
    );
    assert_eq!(
        unfinished["structuredContent"]["not_done_outcome_ids"],
        json!(["audit"])
    );
    assert!(unfinished["structuredContent"].get("next").is_none());
    assert!(db
        .query_row(
            "SELECT synthesis IS NULL AND state='RECONCILING' AND revision=3 FROM runtime_tasks",
            [],
            |row| row.get::<_, bool>(0)
        )
        .unwrap());
    assert_eq!(
        db.query_row("SELECT count(*) FROM runtime_events", [], |row| row
            .get::<_, i64>(0))
            .unwrap(),
        0
    );

    args["outcomes"][3] = json!({"id":"audit","status":"done","evidence":"Audit report"});
    let recorded = synthesis_reply(&db, "t", &args).unwrap();
    assert_eq!(recorded["structuredContent"]["recorded"], true);
    assert_eq!(synthesis_reply(&db, "t", &args).unwrap(), recorded);
    let events = db
        .prepare("SELECT type FROM runtime_events WHERE type!='TASK_PROGRESS' ORDER BY id")
        .unwrap()
        .query_map([], |row| row.get::<_, String>(0))
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(events, ["SYNTHESIS_SUBMITTED"]);
}

#[test]
fn planned_answer_returns_check_and_evidence_gaps_in_one_reply() {
    use cortex_core::lifecycle::reconciliation::{answer_grounds, submit_answer_tx};
    let mut store = Connection::open_in_memory().unwrap();
    store
        .execute_batch(include_str!("../../../cortex-core/src/store/schema.sql"))
        .unwrap();
    let db = store.transaction().unwrap();
    db.execute("INSERT INTO tasks VALUES ('t','/fixture','now')", [])
        .unwrap();
    db.execute(
        "INSERT INTO runtime_tasks(task_id,state,revision,goal,plan_json,created_at,updated_at)
         VALUES ('t','PLANNING',1,'Explain the result',?,'now','now')",
        [json!({"outcomes":[{"id":"goal","statement":"Make the change"}]}).to_string()],
    )
    .unwrap();
    db.execute(
        "INSERT INTO runtime_nodes VALUES ('t',1,'work','worker-general','Work','[]','[]','execution','completed','a',?)",
        [json!({"checks":[{"name":"Device test","outcome":"not_run"}]}).to_string()],
    ).unwrap();
    db.execute_batch(
        r#"INSERT INTO runtime_events(task_id,type,actor,payload_json,created_at) VALUES
          ('t','USER_QUESTION_REQUESTED','runtime','{"revision":1,"question_id":"q","after_verification":true}','now'),
          ('t','USER_ANSWER_RECEIVED','runtime','{"question_id":"q"}','now');"#,
    ).unwrap();
    assert_eq!(
        answer_grounds(&db, "t").unwrap(),
        Some("answered_after_verification")
    );
    let send = |args: &Value| {
        super::gap_reply(
            &db,
            "t",
            args,
            submit_answer_tx(&db, "t", "coordinator", "answer", args, None),
        )
        .unwrap()
    };
    let mut args = json!({"request_key":"answer","text":"The change is ready.",
        "outcomes":[{"id":"goal","status":"done"}]});
    let refusal = send(&args);
    assert_eq!(refusal["isError"], true);
    let detail = &refusal["structuredContent"];
    assert_eq!(detail["code"], "synthesis_gaps_undisclosed");
    assert_eq!(detail["required_not_verified"], json!(["Device test"]));
    assert!(detail.get("all_required_not_verified").is_none());
    assert_eq!(detail["missing_evidence_for"], json!(["goal"]));
    assert_eq!(detail["recorded"], false);
    assert_eq!(
        db.query_row("SELECT count(*) FROM runtime_requests", [], |row| row
            .get::<_, i64>(0))
            .unwrap(),
        0
    );
    args["outcomes"][0]["evidence"] = json!("Worker report");
    args["not_verified"] = json!([{"item":"Device test","blocker":"No device available"}]);
    let receipt = send(&args);
    assert_eq!(receipt["structuredContent"]["state"], "ANSWER_READY");
    assert_eq!(receipt["structuredContent"]["recorded"], true);
    assert_eq!(send(&args), receipt);
    assert_eq!(
        db.query_row(
            "SELECT count(*) FROM runtime_events WHERE type='ANSWER_SUBMITTED'",
            [],
            |row| row.get::<_, i64>(0)
        )
        .unwrap(),
        1
    );
}

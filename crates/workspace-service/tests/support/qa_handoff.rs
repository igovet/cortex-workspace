//! Scripted ACP peers choose the diagnosis and the repair. All tool calls go through
//! the native gateway. The verifier and the worker's separate probe are real processes.
use super::*;
use std::fs;

pub(super) async fn run() {
    let p = Project::new_temp("cw-qa-handoff");
    assert!(std::process::Command::new("/usr/bin/git")
        .args(["init", "-q"])
        .current_dir(&p.0)
        .status()
        .unwrap()
        .success());
    // The reporter is outside the previous writer's scope. Neither its output nor
    // the first coordinator proposal identifies the malformed member of the pair.
    let bad = if std::process::id().is_multiple_of(2) {
        "a"
    } else {
        "b"
    };
    fs::create_dir(p.0.join("src")).unwrap();
    fs::write(
        p.0.join("src/report.rs"),
        "pub const BAD_INPUT: &str = \"bad input\";\n",
    )
    .unwrap();
    fs::create_dir(p.0.join("cases")).unwrap();
    for name in ["a", "b"] {
        fs::write(
            p.0.join("cases").join(name),
            if name == bad { "invalid\n" } else { "valid\n" },
        )
        .unwrap();
    }
    fs::create_dir(p.0.join("state")).unwrap();
    fs::write(p.0.join(".gitignore"), "state/\n").unwrap();
    // Alternate the sampled input on retry. Both modes check the same source
    // files, so the first failure and the successful retry are reproducible.
    let other = if bad == "a" { "b" } else { "a" };
    fs::write(p.0.join("order"), format!("cases/{bad}\ncases/{other}\n")).unwrap();
    fs::write(
        p.0.join("suite.sh"),
        r#"if [ -e state/sampled ]; then
    file=$(tail -n1 order)
else
    : > state/sampled
    file=$(head -n1 order)
fi
if ! grep -qx valid "$file"; then
    echo 'test tests::sample ... FAILED'
    echo "thread 'tests::sample' panicked at src/report.rs:17:1:"
    echo 'assertion failed: bad input'
    exit 41
fi
if [ "$1" != sample ]; then
    for file in cases/*; do grep -qx valid "$file" || exit 41; done
fi
"#,
    )
    .unwrap();
    let host = p.host().await;
    let owner = host
        .create(
            "t".into(),
            "Repair the intermittent bad input in the test suite".into(),
            "owner".into(),
        )
        .await
        .unwrap();
    let store = p.store();
    let suite = json!(["/bin/sh", "suite.sh"]);
    let sample = json!(["/bin/sh", "suite.sh", "sample"]);
    store.write(|db| {
        db.execute("UPDATE runtime_tasks SET state='PLAN_READY',revision=1,plan_json=? WHERE task_id='t'",
            [json!({"tasks":[{"id":"work"}],"verification":[suite]}).to_string()])?;
        db.execute("INSERT INTO runtime_nodes VALUES ('t',1,'work','worker-general','Work','[]','[\"lib\"]','execution','completed','a',?)",
            [json!({"report_ref":"r","report_digest":"f".repeat(64),"checks":[]}).to_string()])?;
        Ok(())
    }).unwrap();
    assert_eq!(
        host.advance("t".into(), owner.clone()).await.unwrap()["state"],
        "EXECUTING"
    );
    if let Err(e) = host.advance("t".into(), owner.clone()).await {
        assert_eq!(e.code(), "not_found");
    }
    let failure = store
        .write(|db| {
            assert_eq!(domain::task_tx(db, "t")?, (TaskState::Planning, 1));
            let capsule = cortex_core::recovery_context::snapshot(db, "t")?;
            let route = &capsule["verification_failure"]["targeted_repairs"][0];
            assert_eq!(route["reason"], "unowned_files", "{route}");
            let failure = &route["detail"];
            assert_eq!(failure["files"], json!(["src/report.rs"]));
            assert_eq!(failure["argv"], suite);
            assert_eq!(failure["exit_code"], 41);
            assert!(failure["excerpt"].as_str().unwrap().contains("bad input"));
            assert!(failure["receipt_ref"].is_string());
            assert_eq!(failure["hint"], "named_test");
            assert!(capsule["verification_failure"]["flaky_tests"].is_null());
            assert_eq!(
                db.query_row(
                    "SELECT count(*) FROM runtime_events WHERE task_id='t'
                AND type IN ('VERIFICATION_RERUN','VERIFIER_BASE_CHECKED','VERIFICATION_PASSED')",
                    [],
                    |r| r.get::<_, i64>(0)
                )?,
                0
            );
            Ok(failure.clone())
        })
        .unwrap();
    let route = || {
        let mut r = p.route();
        r.deadline = Duration::from_secs(10);
        r
    };
    let planner = host
        .dispatch("t".into(), owner.clone(), SessionRole::Coordinator, route())
        .await
        .unwrap();
    let diagnosis = json!({
        "tasks":[{"id":"trace","role":"general","competencies":["testing","debugging"],
            "objective":format!("Trace the bad input in {} and isolate the intermittent sample before repair.",failure["receipt_ref"]),
            "dependencies":[],"scope":["src/report.rs"],"model":"auto"}],
        "verification":[suite]
    });
    let submit = |key: &str, plan: &Value| {
        format!(
            "call:{}",
            json!({
                "name":"plan_submit","arguments":{"request_key":key,"plan":plan},"__fixture_capture_reply":true
            })
        )
    };
    let response = || fs::read_to_string(p.0.join(".cortex-dev/fixture-tool-reply.json")).unwrap();
    let turn = planner.prompt(&submit("trace", &diagnosis)).await.unwrap();
    assert_eq!(turn.stop_reason, "end_turn", "{}", response());
    planner.shutdown().await.unwrap();
    let step = host.advance("t".into(), owner.clone()).await.unwrap();
    let assignment = step["assignments"][0]["assignment_ref"]
        .as_str()
        .unwrap_or_else(|| panic!("{step} {}", response()));
    let mut modules = store
        .read(|db| cortex_core::lifecycle::plan::assignment_competencies(db, "t", assignment))
        .unwrap();
    modules.sort();
    assert_eq!(modules, ["debugging", "testing"]);
    let worker = host
        .dispatch(
            "t".into(),
            owner.clone(),
            SessionRole::Worker {
                assignment: assignment.into(),
            },
            route(),
        )
        .await
        .unwrap();
    // QA chooses a focused invocation. A pass here cannot settle final verification.
    worker
        .prompt(&format!(
            "call:{}",
            json!({
                "name":"command_run","arguments":{"argv":sample,"request_key":"sample"},
                "__fixture_expect":{"/result/isError":false,"/result/structuredContent/exit_code":0,
                    "/result/structuredContent/complete":true}
            })
        ))
        .await
        .unwrap();
    let sample_receipt: String = store
        .read(|db| {
            Ok(db.query_row(
                "SELECT json_extract(r.result_json,'$.tool_call_ref') FROM runtime_requests r
             JOIN trusted_channels c ON c.task_id=r.task_id AND c.channel_id=r.actor
             WHERE r.task_id='t' AND c.assignment_id=? AND r.operation='command_run'
               AND r.request_key='sample' AND json_extract(r.result_json,'$.exit_code')=0
               AND json_extract(r.result_json,'$.complete')=1",
                [assignment],
                |r| r.get(0),
            )?)
        })
        .unwrap();
    assert_ne!(failure["receipt_ref"], sample_receipt);
    // Compare the input variants to diagnose the difference.
    let probe = json!(["/usr/bin/grep", "-l", "^invalid$", "cases/a", "cases/b"]);
    worker
        .prompt(&format!(
            "call:{}",
            json!({
                "name":"command_run","arguments":{"argv":probe,"request_key":"isolate"},
                "__fixture_expect":{"/result/isError":false,"/result/structuredContent/exit_code":0,
                    "/result/structuredContent/complete":true}
            })
        ))
        .await
        .unwrap();
    let evidence = store.read(|db| {
        let raw: String = db.query_row(
            "SELECT r.result_json FROM runtime_requests r JOIN trusted_channels c
             ON c.task_id=r.task_id AND c.channel_id=r.actor
             WHERE r.task_id='t' AND c.assignment_id=? AND r.operation='command_run' AND r.request_key='isolate'",
            [assignment], |r| r.get(0))?;
        Ok(serde_json::from_str::<Value>(&raw)?)
    }).unwrap();
    assert_eq!(evidence["exit_code"], 0);
    assert_eq!(evidence["complete"], true);
    let path = evidence["output"].as_str().unwrap().trim();
    assert_eq!(path, format!("cases/{bad}"));
    let cause = format!("Invalid fixture data in {path} caused the failure. Failure {}, passing sample {sample_receipt} and comparison {}. Assign a fixture repair outside the reporter scope.",failure["receipt_ref"],evidence["tool_call_ref"]);
    worker
        .prompt(&call(
            "replan_request",
            json!({"reason":cause,"request_key":"fixture-repair"}),
        ))
        .await
        .unwrap();
    worker.shutdown().await.unwrap();
    let retained = store
        .write(|db| {
            let reason: String = db.query_row(
                "SELECT json_extract(payload_json,'$.proposal.reason') FROM runtime_events
            WHERE task_id='t' AND type='REPLAN_REQUEST_ACCEPTED'",
                [],
                |r| r.get(0),
            )?;
            assert_eq!(reason, cause);
            domain::settle_recovery_tx(db, "t", TaskState::Planning)?;
            Ok(reason)
        })
        .unwrap();
    let target = retained
        .split_whitespace()
        .find(|word| word.starts_with("cases/"))
        .unwrap();
    let planner = host
        .dispatch("t".into(), owner.clone(), SessionRole::Coordinator, route())
        .await
        .unwrap();
    let focused = json!(["/usr/bin/grep", "-qx", "valid", target]);
    // The coordinator selects a focused regression. The failed suite remains owed.
    let repair = json!({
        "tasks":[{"id":"fix","role":"general","competencies":["testing"],
            "objective":format!("Correct the malformed input. {retained}"),
            "dependencies":[],"scope":[target],"model":"auto"}],
        "verification":[focused]
    });
    let turn = planner.prompt(&submit("repair", &repair)).await.unwrap();
    assert_eq!(turn.stop_reason, "end_turn", "{}", response());
    planner.shutdown().await.unwrap();
    let step = host.advance("t".into(), owner.clone()).await.unwrap();
    assert_eq!(
        step["assignments"][0]["node"],
        "fix",
        "{step} {}",
        response()
    );
    store.read(|db| {
        let (scope,checks):(String,String) = db.query_row(
            "SELECT n.scope_json,json_extract(t.plan_json,'$.verification')
             FROM runtime_nodes n JOIN runtime_tasks t USING(task_id,revision)
             WHERE n.task_id='t' AND n.node_id='fix' AND n.status='running'",
            [],|r| Ok((r.get(0)?,r.get(1)?)))?;
        assert_eq!(serde_json::from_str::<Value>(&scope)?,json!([path]));
        assert_eq!(serde_json::from_str::<Value>(&checks)?,json!([focused,suite]));
        assert_eq!(db.query_row("SELECT count(*) FROM runtime_events WHERE task_id='t'
            AND type IN ('VERIFICATION_PASSED','VERIFICATION_REPAIR_ASSIGNED','OWNER_ACTION_REQUIRED')",[],|r|r.get::<_,i64>(0))?,0);
        Ok(())
    }).unwrap();
    close(host).await;
}

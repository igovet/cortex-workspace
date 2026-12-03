//! A complete native task in each routing mode, with real ACP prompt exchanges
//! and one real verification command in a disposable checkout.
use super::{command, namespace_host, orch_metrics, Fixture, Routes};
use serde_json::{json, Value};
use std::{collections::BTreeSet, fs, sync::Arc, time::Duration};
use workspace_service::Service;

struct Case {
    scenario: &'static str,
    metric: &'static str,
    description: &'static str,
    path: &'static str,
    before: &'static str,
    after: &'static str,
    mode: &'static str,
    risk: &'static str,
}

const CASES: [Case; 2] = [
    Case {
        scenario: "routing-authors",
        metric: "F1a",
        description: "Correct the spelling of an author's name in docs/authors.md",
        path: "docs/authors.md",
        before: "# Authors\n\n- Jnae Example\n",
        after: "# Authors\n\n- Jane Example\n",
        mode: "fast",
        risk: "low",
    },
    Case {
        scenario: "routing-permission",
        metric: "F1b",
        description:
            "Restrict privileged workspace configuration changes to owners in src/permissions.conf",
        path: "src/permissions.conf",
        before: "write_privileged_config=any_member\n",
        after: "write_privileged_config=owner\n",
        mode: "deep",
        risk: "high",
    },
];

async fn run_case(case: &Case) -> (String, String) {
    let fixture = Fixture::new();
    let root = fixture.0.join("project");
    let file = root.join(case.path);
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    fs::write(&file, case.before).unwrap();
    fs::write(root.join("scenario.txt"), case.scenario).unwrap();
    fs::write(root.join("expected.txt"), case.after).unwrap();
    let git = |args: &[&str]| {
        assert!(std::process::Command::new("/usr/bin/git")
            .args(args)
            .current_dir(&root)
            .status()
            .unwrap()
            .success());
    };
    git(&[
        "add",
        "--",
        "scenario.txt",
        "expected.txt",
        "work.txt",
        case.path,
    ]);
    git(&[
        "-c",
        "user.name=Routing fixture",
        "-c",
        "user.email=fixture@example.invalid",
        "-c",
        "commit.gpgsign=false",
        "commit",
        "-qm",
        "Initial fixture",
    ]);
    let service = Service::bind_native(fixture.config(), Arc::new(Routes))
        .await
        .unwrap();
    let registered = service.register(&root, "Routing fixture").await.unwrap();
    let project = registered["projectId"].as_str().unwrap();
    service.activate(project).await.unwrap();
    let runner = tokio::spawn(service.clone().serve());
    let created = service
        .workspace(command(
            project,
            "tasks.create",
            json!(project),
            "routing-create",
            json!({"description":case.description,"checkout":{"kind":"main"}}),
        ))
        .await
        .unwrap();
    let workspace_task = created["target"].as_str().unwrap();
    let started = service
        .workspace(command(
            project,
            "tasks.start",
            created["target"].clone(),
            "routing-start",
            json!({}),
        ))
        .await
        .unwrap();
    assert_eq!(started["outcome"], "recorded");
    let execution = started["target"].as_str().unwrap();
    let store = fixture.store();
    let task: String = store
        .read(|db| {
            Ok(db.query_row(
            "SELECT runtime_task_id FROM workspace_executions WHERE task_id=? AND execution_id=?",
            (workspace_task, execution), |row| row.get(0),
        )?)
        })
        .unwrap();
    // Let ACP peers terminate on their own before reading counters or stopping the service.
    loop {
        let (state, active): (String, i64) = store
            .read(|db| {
                Ok(db.query_row(
                    "SELECT state,(SELECT count(*) FROM delegation_provisioning d
                   WHERE d.task_id=r.task_id AND d.status<>'terminated')
                 FROM runtime_tasks r WHERE task_id=?",
                    [&task],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )?)
            })
            .unwrap();
        if matches!(
            state.as_str(),
            "COMPLETED" | "STOPPED" | "CANCELLED" | "FAILED"
        ) && active == 0
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    orch_metrics::capture(
        case.metric,
        &store,
        project,
        workspace_task,
        execution,
        &task,
        &[],
    );
    let (state, events, intents, outputs) = store.read(|db| {
        let state: String = db.query_row("SELECT state FROM runtime_tasks WHERE task_id=?", [&task],
            |r| r.get(0))?;
        let events = db.prepare(
            "SELECT id,type,actor,created_at,payload_json FROM runtime_events WHERE task_id=? ORDER BY id",
        )?.query_map([&task], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?,
                r.get::<_, String>(3)?, r.get::<_, String>(4)?))
        })?.collect::<Result<Vec<_>, _>>()?;
        let intents: i64 = db.query_row(
            "SELECT count(*) FROM runtime_requests WHERE task_id=? AND operation='native_verification_intent'",
            [&task], |r| r.get(0),
        )?;
        let outputs = db.prepare(
            "SELECT result_json FROM runtime_requests WHERE task_id=? AND
             actor='native-verifier-output' AND operation='native_command_output'",
        )?.query_map([&task], |r| r.get::<_, String>(0))?.collect::<Result<Vec<_>, _>>()?;
        Ok((state, events, intents, outputs))
    }).unwrap();
    let events: Vec<_> = events
        .into_iter()
        .map(|(id, kind, actor, time, raw)| {
            (
                id,
                kind,
                actor,
                time,
                serde_json::from_str::<Value>(&raw).unwrap(),
            )
        })
        .collect();
    let matching = |kind: &str| {
        events
            .iter()
            .filter(|event| event.1 == kind)
            .collect::<Vec<_>>()
    };
    let plans = matching("PLAN_ACCEPTED");
    let reviews = matching("REVIEW_STARTED");
    let packets = matching("REVIEW_PACKET");
    let verified = matching("VERIFICATION_PASSED");
    let approvals: Vec<_> = matching("WORKER_COMPLETED")
        .into_iter()
        .filter(|event| event.4["result"]["verdict"] == "APPROVE")
        .collect();
    let clarifications = matching("USER_QUESTION_REQUESTED").len()
        + matching("ASK_USER_REQUIRED").len()
        + matching("QUESTION_BATCH_CREATED").len();
    let replans = matching("REPLAN_REQUEST_ACCEPTED").len()
        + matching("PLAN_AMENDED").len()
        + matching("SPRINT_REPLAN_PROPOSED").len();
    let redundant_verifications = outputs.len().saturating_sub(1);
    let prompts: Vec<Value> = fs::read_to_string(root.join(".git/routing-prompts.jsonl"))
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    println!(
        "routing_evidence {}",
        json!({
            "scenario":case.metric,"project":project,"workspace_task":workspace_task,"execution":execution,
            "runtime_task":task,"state":state,"mode":plans.first().map(|e| &e.4["strategy"]["mode"]),
            "risk":packets.first().map(|e| &e.4["packet"]["review_strategy"]["risk"]),
            "review_started":reviews.len(),"approvals":approvals.len(),"clarifications":clarifications,
        "replans":replans,"verification_intents":intents,"verification_runs":outputs.len(),
        "redundant_verifications":redundant_verifications,
            "prompts":prompts,"events":events.iter().map(|e| json!({"id":e.0,"kind":e.1,"at":e.3})).collect::<Vec<_>>(),
        })
    );
    service.stop().await.unwrap();
    runner.await.unwrap().unwrap();

    assert_eq!(state, "COMPLETED");
    assert_eq!(fs::read_to_string(file).unwrap(), case.after);
    assert_eq!(plans.len(), 1);
    assert_eq!(packets.len(), 1);
    assert_eq!(packets[0].4["packet"]["changed_files"]["required"], 1);
    assert!(packets[0].4["packet"]["changed_files"]["files"]
        .as_array()
        .unwrap()
        .iter()
        .any(|out| out["path"] == case.path && out["required"] == true));
    assert_eq!(matching("REVIEW_NOT_REQUIRED").len(), 0);
    assert_eq!(reviews.len(), 1);
    assert_eq!(approvals.len(), 1);
    assert_eq!(approvals[0].2, "runtime");
    assert_eq!(
        approvals[0].4["assignment_ref"],
        reviews[0].4["assignment_ref"]
    );
    assert_eq!(verified.len(), 1);
    assert_eq!(verified[0].2, "runtime");
    assert_eq!(verified[0].4["review_event"], approvals[0].0);
    assert!(
        plans[0].0 < reviews[0].0
            && reviews[0].0 < approvals[0].0
            && approvals[0].0 < verified[0].0
    );
    let checks = verified[0].4["checks"].as_array().unwrap();
    assert_eq!(checks.len(), 1);
    assert_eq!(
        checks[0]["argv"],
        json!(["/usr/bin/cmp", "expected.txt", case.path])
    );
    assert_eq!(checks[0]["complete"], true);
    assert_eq!(checks[0]["exit_code"], 0);
    assert_eq!(outputs.len(), 1);
    let output: Value = serde_json::from_str(&outputs[0]).unwrap();
    assert_eq!(output["tool_call_ref"], checks[0]["receipt_ref"]);
    assert_eq!(output["observation"]["complete"], true);
    assert_eq!(output["observation"]["exit_code"], 0);
    assert_eq!(output["observation"]["output_truncated"], false);
    assert_eq!(intents, 1);
    assert_eq!(redundant_verifications, 0);
    assert_eq!(matching("VERIFICATION_FAILED").len(), 0);
    assert_eq!(matching("VERIFICATION_REVISED").len(), 0);
    assert_eq!(matching("VERIFICATION_RERUN").len(), 0);
    assert_eq!(clarifications, 0);
    assert_eq!(replans, 0);
    assert_eq!(matching("STRATEGY_ESCALATED").len(), 0);
    let identities: BTreeSet<_> = prompts
        .iter()
        .map(|prompt| {
            (
                prompt["peer_pid"].as_u64().unwrap(),
                prompt["session_id"].as_str().unwrap(),
                prompt["prompt_id"].to_string(),
            )
        })
        .collect();
    assert_eq!(identities.len(), prompts.len());
    let worker_prompts = |role: &str| {
        prompts
            .iter()
            .filter(|prompt| prompt["role"] == role)
            .collect::<Vec<_>>()
    };
    let worker = worker_prompts("desktop-worker");
    let reviewer = worker_prompts("desktop-reviewer");
    assert_eq!(worker.len(), 1);
    assert_eq!(reviewer.len(), 1);
    assert_ne!(worker[0]["peer_pid"], reviewer[0]["peer_pid"]);
    (
        plans[0].4["strategy"]["mode"].as_str().unwrap().to_owned(),
        packets[0].4["packet"]["review_strategy"]["risk"]
            .as_str()
            .unwrap()
            .to_owned(),
    )
}

pub(super) fn run(probe: &str) {
    let cases: &[Case] = match probe {
        "native-fastpath-authors-probe" => &CASES[..1],
        "native-fastpath-permission-probe" => &CASES[1..],
        "native-fastpath-probe" => &CASES,
        _ => unreachable!("unknown routing probe"),
    };
    if namespace_host::assert_unavailable_view() {
        std::process::exit(3);
    }
    tokio::runtime::Runtime::new().unwrap().block_on(async {
        let mut observed = Vec::new();
        for case in cases {
            let scenario = case.scenario;
            observed.push(
                tokio::time::timeout(Duration::from_secs(60), run_case(case))
                    .await
                    .unwrap_or_else(|_| panic!("routing probe {scenario} did not settle")),
            );
        }
        for (case, (mode, risk)) in cases.iter().zip(observed) {
            assert_eq!(mode, case.mode, "{} plan mode", case.scenario);
            assert_eq!(risk, case.risk, "{} review risk", case.scenario);
        }
    });
}

//! Focused service API regressions. The coordinator is a scripted ACP peer; the
//! ordinary desktop worker/reviewer fixtures handle owned work and review.
use super::*;
use cortex_engine::wire;
use tokio::io::BufReader;

const VERIFY: &str = "service-regression-verification";
const BATCH: &str = "service-regression-answer-files";
const SPRINT: &str = "service-regression-sprint-questions";
const NO_PROGRESS: &str = "service-regression-planning-no-progress";
const CORRECTION: &str = "service-regression-planning-correction";
const DIRECT_INPUT: &str = "service-regression-direct-input";
const FOLLOWUP: &str = "Also give the release date.";
const NEW_EVIDENCE: &str = "The disposable measurement is now available.";
const REPAIR_GUIDANCE: &str = "Return to ordinary planning and ask for the actual missing measurement, not permission to retry the same turn.";
const FAILED: [&str; 3] = ["/usr/bin/cmp", "expected.txt", "work.txt"];
const FIXED: [&str; 3] = ["/usr/bin/cmp", "correct-expected.txt", "work.txt"];
const QUESTIONS: [&str; 3] = ["Which output?", "Which language?", "Which format?"];
const ANSWERS: [&str; 3] = [
    "Detailed: include examples",
    "English: plain terms",
    "Text: one section",
];

fn question() -> Value {
    json!({"name":"user_question_request","arguments":{"request_key":"owner-decisions","questions":[
        {"question":QUESTIONS[0],"recommended":2,"options":["Detailed","Brief"],"owner_decision_kind":"product_choice","why_only_owner":"Fixture owner choice."},
        {"question":QUESTIONS[1],"recommended":1,"options":["English","French"],"owner_decision_kind":"product_choice","why_only_owner":"Fixture owner choice."},
        {"question":QUESTIONS[2],"recommended":2,"options":["Text","HTML"],"owner_decision_kind":"product_choice","why_only_owner":"Fixture owner choice."}
    ]}})
}

pub(super) fn run(mode: &str) -> bool {
    if !matches!(mode, VERIFY | BATCH | SPRINT | NO_PROGRESS | DIRECT_INPUT) {
        return false;
    }
    tokio::runtime::Runtime::new().unwrap().block_on(async {
        match mode {
            VERIFY => {
                assert!(
                    !namespace_host::assert_unavailable_view(),
                    "verification regression requires user namespaces"
                );
                verification().await;
            }
            BATCH => batch().await,
            DIRECT_INPUT => direct_input().await,
            SPRINT => sprint().await,
            NO_PROGRESS => {
                planning_no_progress().await;
                planning_correction().await;
            }
            _ => return false,
        }
        println!("{mode}: passed");
        true
    })
}

async fn until<T, F, Fut>(what: &str, mut probe: F) -> T
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Option<T>>,
{
    tokio::time::timeout(Duration::from_secs(25), async {
        loop {
            if let Some(value) = probe().await {
                return value;
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("{what} did not arrive"))
}

async fn setup(
    mode: &str,
) -> (
    Fixture,
    Arc<Service>,
    String,
    tokio::task::JoinHandle<std::io::Result<()>>,
) {
    let f = Fixture::new();
    std::fs::write(f.0.join("project/scenario.txt"), mode).unwrap();
    if mode == VERIFY {
        std::fs::write(f.0.join("project/expected.txt"), "stale expectation").unwrap();
        std::fs::write(f.0.join("project/correct-expected.txt"), "after").unwrap();
    }
    let service = Service::bind_native(f.config(), Arc::new(Routes))
        .await
        .unwrap();
    let project = service
        .register(&f.0.join("project"), "Service regression")
        .await
        .unwrap()["projectId"]
        .as_str()
        .unwrap()
        .to_owned();
    service.activate(&project).await.unwrap();
    let runner = tokio::spawn(service.clone().serve());
    (f, service, project, runner)
}

async fn start(service: &Service, project: &str) -> String {
    let draft = service
        .workspace(command(
            project,
            "tasks.create",
            json!(project),
            "create",
            json!({"description":"Service regression","checkout":{"kind":"main"}}),
        ))
        .await
        .unwrap();
    service
        .workspace(command(
            project,
            "tasks.start",
            draft["target"].clone(),
            "start",
            json!({}),
        ))
        .await
        .unwrap()["target"]
        .as_str()
        .unwrap()
        .to_owned()
}

async fn decisions(service: &Service, project: &str, execution: &str) -> Vec<Value> {
    service.workspace(json!({"protocol":{"major":1,"minor":8},"projectId":project,"requestId":"read-decisions",
        "operation":"decisions.list","target":execution,"cursor":null,"limit":20}))
        .await.unwrap()["items"].as_array().unwrap().clone()
}

async fn answer(
    service: &Service,
    project: &str,
    execution: &str,
    rows: &[Value],
    option_id: Option<&str>,
    texts: &[&str],
    files: &[Vec<Value>],
) {
    assert_eq!(rows.len(), texts.len());
    assert_eq!(rows.len(), files.len());
    let first = &rows[0];
    let batch = &first["batchId"];
    let answers: Vec<Value> = rows.iter().zip(texts).zip(files).map(|((row,text),files)| {
        assert_eq!(&row["batchId"], batch);
        assert_eq!(row["acpSessionId"], first["acpSessionId"]);
        json!({"decisionId":row["decisionId"],"questionId":row["questionId"],"expectedVersion":row["version"],
            "optionId":option_id,"text":text,"attachments":files})
    }).collect();
    let mut request = command(
        project,
        "decisions.answer",
        if batch.is_null() {
            first["decisionId"].clone()
        } else {
            batch.clone()
        },
        "answer",
        json!({"executionId":execution,"acpSessionId":first["acpSessionId"],"batchId":batch,"answers":answers}),
    );
    request["expectedVersion"] = first["version"].clone();
    request["ownerEpoch"] = first["ownerEpoch"].clone();
    let receipt = service.workspace(request.clone()).await.unwrap();
    assert_eq!(
        service.workspace(request).await.unwrap(),
        receipt,
        "an exact retry must not duplicate answers"
    );
}

async fn open_questions(
    service: &Service,
    project: &str,
    execution: &str,
    count: usize,
) -> Vec<Value> {
    until("all open questions", || async {
        let rows: Vec<_> = decisions(service, project, execution)
            .await
            .into_iter()
            .filter(|row| row["status"] == "pending")
            .collect();
        (rows.len() == count).then_some(rows)
    })
    .await
}

fn state(store: &Store, execution: &str) -> (String, Option<String>) {
    store
        .read(|db| {
            Ok(db.query_row(
                "SELECT t.state,t.blocker FROM runtime_tasks t
        JOIN workspace_executions x ON x.runtime_task_id=t.task_id WHERE x.execution_id=?",
                [execution],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?)
        })
        .unwrap()
}

fn events(store: &Store, execution: &str, kind: &str) -> Vec<Value> {
    store
        .read(|db| {
            let mut query = db.prepare(
                "SELECT e.payload_json FROM runtime_events e
            JOIN workspace_executions x ON x.runtime_task_id=e.task_id
            WHERE x.execution_id=? AND e.type=? ORDER BY e.id",
            )?;
            let raw = query
                .query_map([execution, kind], |row| row.get::<_, String>(0))?
                .collect::<Result<Vec<_>, _>>()?;
            Ok(raw
                .iter()
                .map(|entry| serde_json::from_str(entry).unwrap())
                .collect())
        })
        .unwrap()
}

/// The task finished its work: completed, or (for a direct answer) answered, which leaves it
/// open and waiting for the owner instead of closing it.
async fn completed(store: &Store, execution: &str) {
    until("task completion", || async {
        let (state, blocker) = state(store, execution);
        assert!(
            !matches!(state.as_str(), "FAILED" | "CANCELLED"),
            "{state}: {blocker:?}"
        );
        if state == "COMPLETED" {
            assert_eq!(blocker, None);
            Some(())
        } else if state == "WAITING_USER" && blocker.as_deref() == Some("answer_delivered") {
            Some(())
        } else {
            None
        }
    })
    .await
}

/// The task conversation read through a fresh client connection, as a desktop does.
async fn planning_history(service: &Service, project: &str, task: &str) -> Value {
    let mut stream = workspace_service::connect(service.socket_path())
        .await
        .unwrap();
    workspace_service::write_frame(
        &mut stream,
        &json!({
            "jsonrpc":"2.0","id":1,"method":"native.query","params":{
                "protocol":{"major":2,"mapping":2},"requestId":"planning-history",
                "projectId":project,"operation":"history.page",
                "payload":{"target":task,"cursor":null,"limit":100}
            }
        }),
    )
    .await
    .unwrap();
    let reply = workspace_service::read_frame(&mut stream).await.unwrap();
    assert!(reply.get("error").is_none(), "{reply}");
    let page = reply["result"]["data"]["value"].clone();
    assert_eq!(page["nextCursor"], Value::Null);
    page
}
pub(super) async fn planning_no_progress() {
    let (f, service, project, runner) = setup(NO_PROGRESS).await;
    let execution = start(&service, &project).await;
    let store = f.store();

    // Two empty planning turns lead to a scoped diagnosis. It resumes ordinary
    // planning; only the real missing work input can then become an owner question.
    // The question commits before the prompt records its exit. Observe both
    // before checking exact turn counts or restarting the service.
    until(
        "the ordinary work question and its settled turn",
        || async {
            (state(&store, &execution).0 == "WAITING_USER"
                && events(&store, &execution, "NATIVE_TURN_SETTLED").len() >= 4)
                .then_some(())
        },
    )
    .await;
    let prompts = engine_prompts(&f);
    assert_eq!(
        (state(&store, &execution).0.as_str(), prompts.len()),
        ("WAITING_USER", 4),
        "two planning prompts, one diagnosis and one ordinary work question"
    );
    let questions = open_questions(&service, &project, &execution, 1).await;
    assert_eq!(
        questions[0]["prompt"], "What is the measured value for the requested comparison?",
        "{questions:?}"
    );
    let requested = events(&store, &execution, "USER_QUESTION_REQUESTED");
    assert_eq!(requested.len(), 1);
    assert_eq!(requested[0]["asked_by"], "coordinator");
    assert_eq!(requested[0]["question_id"], questions[0]["questionId"]);
    assert_eq!(requested[0]["recommended"], json!(1));
    assert!(requested[0]["consultation_request"].is_null());
    assert!(events(&store, &execution, "TASK_PAUSED_BY_RUNTIME").is_empty());
    assert!(events(&store, &execution, "OWNER_TASK_PAUSED").is_empty());
    assert_eq!(
        events(
            &store,
            &execution,
            "AUTOMATIC_TECHNICAL_CONSULTATION_SETTLED"
        )[0]["decision"],
        "retry"
    );
    let continuations = events(&store, &execution, "AUTOMATIC_CONTINUATION");
    assert_eq!(
        continuations
            .iter()
            .map(|row| row["strategy"].as_str().unwrap())
            .collect::<Vec<_>>(),
        vec!["technical_consultation", "repair"]
    );
    assert!(continuations[1]["owner_question"].is_null());
    let loop_broken = events(&store, &execution, "LOOP_BROKEN");
    assert!(loop_broken.iter().all(|row| row["action"] != "ask_owner"));
    assert_eq!(
        decisions(&service, &project, &execution)
            .await
            .iter()
            .filter(|row| row["status"] == "pending")
            .count(),
        1
    );
    assert_eq!(events(&store, &execution, "PLAN_ACCEPTED").len(), 0);
    assert_eq!(events(&store, &execution, "NATIVE_TURN_SETTLED").len(), 4);
    assert!(events(&store, &execution, "NATIVE_DRIVER_STOPPED").is_empty());

    let (draft,): (String,) = store
        .read(|db| {
            Ok(db.query_row(
                "SELECT task_id FROM workspace_executions WHERE execution_id=?",
                [&execution],
                |row| Ok((row.get(0)?,)),
            )?)
        })
        .unwrap();
    let before = planning_history(&service, &project, &draft).await;
    let text = before["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|row| row["text"].as_str())
        .collect::<Vec<_>>();
    for message in [
        "No fixture measurement is available.",
        "The fixture evidence is still missing.",
    ] {
        assert_eq!(
            text.iter().filter(|row| row.contains(message)).count(),
            1,
            "{text:?}"
        );
    }
    tokio::time::sleep(Duration::from_millis(650)).await;
    assert_eq!(planning_history(&service, &project, &draft).await, before);
    assert_eq!(engine_prompts(&f).len(), 4);
    assert_eq!(
        events(&store, &execution, "USER_QUESTION_REQUESTED").len(),
        1
    );

    // A real service restart must not turn the durable owner question into a
    // redispatch, a duplicate question or a lost answer. The owner answers only
    // afterwards.
    service.stop().await.unwrap();
    runner.await.unwrap().unwrap();
    drop(service);
    // The test reader also owns a storage lease. Release it before startup's
    // exclusive activation, just as a real exited client would.
    drop(store);
    let service = Service::bind_native(f.config(), Arc::new(Routes))
        .await
        .unwrap();
    service.activate(&project).await.unwrap();
    let runner = tokio::spawn(service.clone().serve());
    let store = f.store();
    assert_eq!(state(&store, &execution).0, "WAITING_USER");
    assert_eq!(engine_prompts(&f).len(), 4);
    assert_eq!(
        events(&store, &execution, "USER_QUESTION_REQUESTED").len(),
        1
    );
    let restored = open_questions(&service, &project, &execution, 1).await;
    assert_eq!(restored[0]["questionId"], questions[0]["questionId"]);
    assert_eq!(planning_history(&service, &project, &draft).await, before);

    // The owner answers the coordinator's question with new evidence: the task
    // resumes, records the answer, and the coordinator produces the single result.
    let choice = restored[0]["options"][0]["optionId"].as_str().unwrap();
    let reply = format!(
        "{}\n\n{NEW_EVIDENCE}",
        restored[0]["options"][0]["label"].as_str().unwrap()
    );
    answer(
        &service,
        &project,
        &execution,
        &restored,
        Some(choice),
        &[reply.as_str()],
        &[vec![]],
    )
    .await;
    completed(&store, &execution).await;
    assert_eq!(engine_prompts(&f).len(), 5);
    assert_eq!(events(&store, &execution, "USER_ANSWER_RECEIVED").len(), 1);
    assert_eq!(events(&store, &execution, "ANSWER_SUBMITTED").len(), 1);
    assert!(events(&store, &execution, "TASK_PAUSED_BY_RUNTIME").is_empty());
    assert_eq!(
        events(&store, &execution, "USER_QUESTION_REQUESTED").len(),
        1
    );
    let prompts = engine_prompts(&f);
    assert!(
        serde_json::to_string(&prompts[4])
            .unwrap()
            .contains(NEW_EVIDENCE),
        "the resumed coordinator turn carries the owner's new evidence"
    );
    service.stop().await.unwrap();
    runner.await.unwrap().unwrap();
    println!("planning stall: scoped diagnosis resumes ordinary work, one real input question survives restart and its exact answer yields one result");
}

pub(super) async fn planning_correction() {
    let (f, service, project, runner) = setup(CORRECTION).await;
    let execution = start(&service, &project).await;
    let store = f.store();
    completed(&store, &execution).await;
    assert_eq!(engine_prompts(&f).len(), 2);
    assert_eq!(events(&store, &execution, "ANSWER_SUBMITTED").len(), 1);
    assert!(events(&store, &execution, "USER_QUESTION_REQUESTED").is_empty());
    service.stop().await.unwrap();
    runner.await.unwrap().unwrap();
    println!(
        "planning correction: second prompt published one valid answer, without an owner question"
    );
}

pub(super) async fn direct_input() {
    for queued in [false, true] {
        let (f, service, project, runner) = setup(DIRECT_INPUT).await;
        let execution = start(&service, &project).await;
        let store = f.store();
        let root = f.0.join("project");
        until("first Direct prompt", || async {
            root.join("direct-ready").exists().then_some(())
        })
        .await;
        if queued {
            let draft: String = store
                .read(|db| {
                    Ok(db.query_row(
                        "SELECT task_id FROM workspace_executions WHERE execution_id=?",
                        [&execution],
                        |row| row.get(0),
                    )?)
                })
                .unwrap();
            machine(
                &service,
                "product.message",
                &project,
                json!({"action":"add","message":{
                "id":"followup","taskId":draft,"workerId":null,"text":FOLLOWUP,
                "mode":"queue","delivery":"queued","at":1,"deliveredAt":null,"failure":null}}),
            )
            .await;
            assert!(events(&store, &execution, "USER_STEERING").is_empty());
        } else {
            service
                .prompt_execution(&project, &execution, FOLLOWUP, Some("followup"), json!([]))
                .await
                .unwrap();
            assert_eq!(events(&store, &execution, "USER_STEERING").len(), 1);
        }
        std::fs::write(root.join("direct-release"), "").unwrap();
        until("Direct follow-up delivery", || async {
            (!events(&store, &execution, "STEERING_DELIVERED").is_empty()).then_some(())
        })
        .await;
        completed(&store, &execution).await;
        let prompts = engine_prompts(&f);
        assert_eq!(prompts.len(), 2);
        assert!(!prompts[0].to_string().contains(FOLLOWUP));
        assert!(prompts[1].to_string().contains(FOLLOWUP));
        for kind in [
            "USER_STEERING",
            "STEERING_APPLIED",
            "STEERING_HANDED",
            "STEERING_DELIVERED",
        ] {
            let rows = events(&store, &execution, kind);
            assert_eq!(rows.len(), 1, "{kind}");
            assert_eq!(rows[0]["request"], "followup");
        }
        assert!(events(&store, &execution, "TURN_INTERRUPTED").is_empty());
        let answers = events(&store, &execution, "ANSWER_SUBMITTED");
        assert_eq!(answers.len(), if queued { 2 } else { 1 });
        assert_eq!(
            answers.last().unwrap()["text"],
            "The release date is Monday."
        );
        assert_eq!(
            events(&store, &execution, "TASK_ANSWERED").len(),
            answers.len()
        );
        assert_eq!(
            state(&store, &execution).1.as_deref(),
            Some("answer_delivered")
        );
        service.stop().await.unwrap();
        runner.await.unwrap().unwrap();
    }
}

pub(super) async fn verification() {
    let (f, service, project, runner) = setup(VERIFY).await;
    let execution = start(&service, &project).await;
    let store = f.store();
    let rows = open_questions(&service, &project, &execution, 1).await;

    assert_eq!(
        rows[0]["prompt"],
        "Use the corrected check?",
        "fixture tool replies: {:?}",
        std::fs::read_to_string(f.0.join("fixture-tool-log"))
    );
    let failed = events(&store, &execution, "VERIFICATION_FAILED");
    let revised = events(&store, &execution, "VERIFICATION_REVISED");
    let passed = events(&store, &execution, "VERIFICATION_PASSED");
    assert_eq!(failed.len(), 1);
    assert_eq!(revised.len(), 1);
    assert_eq!(passed.len(), 1);
    assert_eq!(revised[0]["verification"], json!([FIXED]));
    let first = &failed[0]["checks"][0];
    let second = &passed[0]["checks"][0];
    assert_eq!(failed[0]["revision"], passed[0]["revision"]);
    for (check, argv, exit) in [(first, json!(FAILED), 1), (second, json!(FIXED), 0)] {
        assert_eq!(check["argv"], argv);
        assert_eq!(check["complete"], true);
        assert_eq!(check["exit_code"], exit);
        assert!(check["receipt_ref"].as_str().is_some_and(|r| !r.is_empty()));
    }
    assert_ne!(first["receipt_ref"], second["receipt_ref"]);
    assert_eq!(state(&store, &execution).0, "WAITING_USER");
    // Removing rather than passing the old command requires a task-global owner
    // acknowledgement asked after the removal. The passing command is not a waiver.
    answer(
        &service,
        &project,
        &execution,
        &rows,
        None,
        &["Accept corrected check"],
        &[vec![]],
    )
    .await;
    completed(&store, &execution).await;
    assert_eq!(events(&store, &execution, "VERIFICATION_FAILED"), failed);
    service.stop().await.unwrap();
    runner.await.unwrap().unwrap();
}

fn assert_question_batch(rows: &[Value]) {
    assert_eq!(rows.len(), QUESTIONS.len());
    assert!(rows[0]["batchId"].is_string());
    for (row, prompt) in rows.iter().zip(QUESTIONS) {
        assert_eq!(row["prompt"], prompt, "{row}");
    }
}

pub(super) async fn batch() {
    let (f, service, project, runner) = setup(BATCH).await;
    let execution = start(&service, &project).await;
    let store = f.store();
    let open = open_questions(&service, &project, &execution, 3).await;
    assert_question_batch(&open);
    let files = [
        vec![
            sent_file(&service, "first.png", "image/png", PNG_BYTES).await,
            sent_file(
                &service,
                "second.png",
                "image/png",
                b"\x89PNG\r\n\x1a\nsecond image",
            )
            .await,
        ],
        vec![],
        vec![
            sent_file(
                &service,
                "third.png",
                "image/png",
                b"\x89PNG\r\n\x1a\nthird image",
            )
            .await,
        ],
    ];
    answer(
        &service, &project, &execution, &open, None, &ANSWERS, &files,
    )
    .await;
    completed(&store, &execution).await;
    let settled = decisions(&service, &project, &execution).await;
    assert_question_batch(&settled);
    for (index, row) in settled.iter().enumerate() {
        assert_eq!(row["questionId"], open[index]["questionId"]);
        assert_eq!(row["status"], "answered");
        assert_eq!(row["answerText"], ANSWERS[index]);
        if files[index].is_empty() {
            assert!(row["answerAttachments"].is_null() || row["answerAttachments"] == json!([]));
        } else {
            assert_eq!(row["answerAttachments"], json!(files[index]));
        }
    }
    let captures = events(&store, &execution, "USER_ANSWER_ATTACHMENTS");
    assert_eq!(
        captures.len(),
        1,
        "one batch capture, including after replay"
    );
    assert_eq!(
        captures[0]["question_ids"],
        json!([
            open[0]["questionId"],
            open[0]["questionId"],
            open[2]["questionId"]
        ])
    );

    let prompts = engine_prompts(&f);
    let resumed: Vec<_> = prompts
        .iter()
        .filter(|prompt| prompt.to_string().contains(ANSWERS[0]))
        .collect();
    assert_eq!(resumed.len(), 1, "{prompts:?}");
    let encoded = resumed[0].to_string();
    let positions: Vec<_> = ANSWERS
        .iter()
        .map(|text| {
            encoded
                .find(text)
                .expect("answer missing from delivered prompt")
        })
        .collect();
    assert!(positions.windows(2).all(|pair| pair[0] < pair[1]));
    let images: Vec<_> = resumed[0]
        .as_array()
        .unwrap()
        .iter()
        .filter(|block| block["type"] == "image")
        .collect();
    use base64::Engine as _;
    let expected: [&[u8]; 3] = [
        PNG_BYTES,
        b"\x89PNG\r\n\x1a\nsecond image",
        b"\x89PNG\r\n\x1a\nthird image",
    ];
    assert_eq!(images.len(), expected.len());
    for ((block, bytes), file) in images.iter().zip(expected).zip(files.iter().flatten()) {
        assert_eq!(block["mimeType"], "image/png");
        assert_eq!(
            base64::engine::general_purpose::STANDARD
                .decode(block["data"].as_str().unwrap())
                .unwrap(),
            bytes
        );
        assert_eq!(
            std::fs::read(
                f.0.join("state/attachments")
                    .join(file["sha256"].as_str().unwrap())
            )
            .unwrap(),
            bytes
        );
    }
    service.stop().await.unwrap();
    runner.await.unwrap().unwrap();
}

pub(super) async fn sprint() {
    let (f, service, project, runner) = setup(SPRINT).await;
    let sprint = machine(&service,"product.sprint",&project,
        json!({"action":"create","description":"Choose the sprint scope","runMode":"hybrid","checkout":{"kind":"main"}}))
        .await["sprintId"].clone();
    // If the service's initial reconciliation observes the new sprint first,
    // it marks the unstarted plan interrupted. Resume it through the owner API.
    use std::cell::Cell;
    let resumed = Cell::new(false);
    // Keep only phase and status metadata for the timeout. The last completed
    // board read may precede a stalled read, resume or execution lookup.
    struct PlanningProbe<'a> {
        runner: &'a tokio::task::JoinHandle<std::io::Result<()>>,
        resumed: &'a Cell<bool>,
        phase: Cell<&'static str>,
        boards: Cell<usize>,
        linked: Cell<bool>,
        pass_failed: Cell<bool>,
        planning: Cell<&'static str>,
        failure: Cell<&'static str>,
    }
    impl Drop for PlanningProbe<'_> {
        fn drop(&mut self) {
            if std::thread::panicking() {
                eprintln!(
                    "sprint planning probe phase={} boards={} planning={} linked={} resumed={} last_failure={} pass_failed_warning={} service_finished={}",
                    self.phase.get(), self.boards.get(), self.planning.get(), self.linked.get(),
                    self.resumed.get(), self.failure.get(), self.pass_failed.get(), self.runner.is_finished()
                );
            }
        }
    }
    let probe = PlanningProbe {
        runner: &runner,
        resumed: &resumed,
        phase: Cell::new("initial"),
        boards: Cell::new(0),
        linked: Cell::new(false),
        pass_failed: Cell::new(false),
        planning: Cell::new("unobserved"),
        failure: Cell::new("none"),
    };
    let execution = until("sprint planning execution", || async {
        probe.phase.set("board_read");
        let board = machine(&service,"product.board",&project,json!({})).await;
        probe.boards.set(probe.boards.get() + 1);
        probe.phase.set("sprint_lookup");
        let current = board["sprints"].as_array().unwrap().iter().find(|row| row["id"] == sprint).unwrap();
        probe.linked.set(current["planningTaskId"].is_string());
        probe.pass_failed.set(current["planningWarning"]["code"] == "planning_pass_failed");
        probe.planning.set(match current["planning"].as_str() {
            Some("planning") => "planning",
            Some("cancelled") => "cancelled",
            Some("question") => "question",
            Some("ready") => "ready",
            _ => "other",
        });
        if let Some(code) = current["planningFailure"]["code"].as_str() {
            probe.failure.set(match code {
                "planning_interrupted" => "planning_interrupted",
                "planning_request_invalid" => "planning_request_invalid",
                "planning_task_create_failed" => "planning_task_create_failed",
                "planning_start_refused" => "planning_start_refused",
                "planning_start_failed" => "planning_start_failed",
                _ => "other",
            });
        }
        if current["planning"] == "cancelled" {
            probe.phase.set("resume");
            assert!(!resumed.replace(true), "sprint planning cancelled twice");
            machine(&service,"product.sprint",&project,
                json!({"action":"patch","sprintId":sprint,"patch":{"planning":"planning"}})).await;
            probe.phase.set("resumed");
            return None;
        }
        probe.phase.set("waiting_for_link");
        let draft = current["planningTaskId"].as_str()?;
        probe.phase.set("execution_lookup");
        let execution = f.store().read(|db| {
            use rusqlite::OptionalExtension;
            Ok(db.query_row("SELECT e.execution_id FROM workspace_tasks w JOIN workspace_executions e ON e.execution_id=w.execution_id WHERE w.task_id=?", [draft], |row| row.get::<_,String>(0)).optional()?)
        }).unwrap();
        probe.phase.set("waiting_for_execution");
        execution
    }).await;
    drop(probe);
    let store = f.store();
    let questions = open_questions(&service, &project, &execution, 3).await;
    assert_question_batch(&questions);
    assert_eq!(events(&store, &execution, "SPRINT_PLANNING_BOUND").len(), 1);
    assert_eq!(state(&store, &execution).0, "WAITING_USER");
    answer(
        &service,
        &project,
        &execution,
        &questions,
        None,
        &ANSWERS,
        &[vec![], vec![], vec![]],
    )
    .await;
    until("planning resumed with owner answers", || async {
        let prompts = engine_prompts(&f);
        prompts
            .iter()
            .any(|prompt| {
                let body = prompt.to_string();
                ANSWERS.iter().all(|answer| body.contains(answer))
            })
            .then_some(())
    })
    .await;
    until("the resumed planner's submission", || async {
        (events(&store, &execution, "SPRINT_PLAN_SUBMITTED").len() == 1).then_some(())
    })
    .await;
    let transitions = events(&store, &execution, "TASK_STATE_CHANGED");
    assert!(
        transitions
            .iter()
            .any(|event| event["previous"] == "WAITING_USER" && event["state"] == "PLANNING"),
        "{transitions:?}"
    );
    let settled = decisions(&service, &project, &execution).await;
    assert_question_batch(&settled);
    for ((row, question), text) in settled.iter().zip(questions).zip(ANSWERS) {
        assert_eq!(row["questionId"], question["questionId"]);
        assert_eq!(row["status"], "answered");
        assert_eq!(row["answerText"], text);
    }
    service.stop().await.unwrap();
    runner.await.unwrap().unwrap();
}

pub(super) async fn peer() {
    let scenario = std::fs::read_to_string("scenario.txt").unwrap();
    let mut input = BufReader::new(tokio::io::stdin());
    let mut output = tokio::io::stdout();
    let mut relay = Value::Null;
    let config = |mode: &str| {
        json!([
            {"id":"model","type":"select","currentValue":"fixture-model","options":[{"value":"fixture-model","name":"Fixture"}]},
            {"id":"mode","type":"select","currentValue":mode,"options":(["agent","workspace-write","read-only","plan"].map(|v|json!({"value":v,"name":v})))}
        ])
    };
    while let Some(frame) = wire::read_frame(&mut input).await.unwrap() {
        let params = &frame["params"];
        let result = match frame["method"].as_str().unwrap() {
            "initialize" => {
                json!({"protocolVersion":1,"agentCapabilities":{"promptCapabilities":{"image":true,"embeddedContext":true}}})
            }
            "session/new" => {
                relay = params["mcpServers"][0].clone();
                json!({"sessionId":"scripted-coordinator","configOptions":config("agent")})
            }
            "session/set_config_option" => {
                json!({"configOptions":config(params["value"].as_str().unwrap())})
            }
            "session/prompt" => {
                let prompt = &params["prompt"];
                let body = prompt.to_string();
                if scenario != VERIFY {
                    use std::io::Write as _;
                    let mut log = std::fs::OpenOptions::new()
                        .create(true)
                        .append(true)
                        .open("prompt-log.jsonl")
                        .unwrap();
                    writeln!(log, "{}", json!({"prompt":prompt})).unwrap();
                }
                let recovered = body.contains(NEW_EVIDENCE)
                    || body.contains(REPAIR_GUIDANCE)
                    || (scenario == CORRECTION && body.contains("Do not repeat its prose."));
                if matches!(scenario.as_str(), NO_PROGRESS | CORRECTION)
                    && !recovered
                    && !body.contains("Resolve this exact technical stop in the current task")
                {
                    let count = std::fs::read_to_string("prompt-log.jsonl")
                        .unwrap()
                        .lines()
                        .count();
                    let text = match count {
                        1 => "No fixture measurement is available.",
                        2 => "The fixture evidence is still missing.",
                        _ => "The data needed for this fixture has not arrived.",
                    };
                    wire::write_frame(&mut output, &json!({
                        "jsonrpc":"2.0","method":"session/update","params":{
                            "sessionId":"scripted-coordinator","update":{
                                "sessionUpdate":"agent_message_chunk","content":{"type":"text","text":text}
                            }
                        }
                    })).await.unwrap();
                    wire::write_frame(
                        &mut output,
                        &json!({
                            "jsonrpc":"2.0","id":frame["id"],"result":{"stopReason":"end_turn"}
                        }),
                    )
                    .await
                    .unwrap();
                    continue;
                }
                let call = if matches!(scenario.as_str(), NO_PROGRESS | CORRECTION)
                    && body.contains("Resolve this exact technical stop in the current task")
                {
                    // A technical diagnosis cannot ask permission to retry. It
                    // returns the actual work decision to ordinary planning.
                    let packet = prompt
                        .as_array()
                        .unwrap()
                        .iter()
                        .filter_map(|block| block["text"].as_str())
                        .flat_map(str::lines)
                        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
                        .find(|value| value["owner_question_actions"].is_array())
                        .expect("the consultation packet");
                    assert_eq!(packet["coordinator_recovery"], true);
                    assert_eq!(packet["owner_question_actions"], json!([]));
                    json!({"name":"runtime_recovery_decide","arguments":{
                        "decision":"retry","reason":REPAIR_GUIDANCE}})
                } else if scenario == DIRECT_INPUT {
                    let text = if body.contains(FOLLOWUP) {
                        "The release date is Monday."
                    } else {
                        std::fs::write("direct-ready", "").unwrap();
                        until("owner input", || async {
                            std::path::Path::new("direct-release")
                                .exists()
                                .then_some(())
                        })
                        .await;
                        "The release is scheduled."
                    };
                    json!({"name":"answer_submit","arguments":{"request_key":"direct","text":text,
                        "informational":true,"informational_reason":"The question asks for a date."}})
                } else if scenario == NO_PROGRESS && !body.contains(NEW_EVIDENCE) {
                    json!({"name":"user_question_request","arguments":{"request_key":"missing-measurement",
                        "question":"What is the measured value for the requested comparison?",
                        "recommended":1,"options":["Provide measurement","Use the baseline"],
                        "owner_decision_kind":"product_choice","why_only_owner":"The requested value is an owner-provided input."}})
                } else if matches!(scenario.as_str(), NO_PROGRESS | CORRECTION) {
                    json!({"name":"answer_submit","arguments":{"request_key":"new-evidence-answer",
                        "text":"The disposable measurement was received.","informational":true,"informational_reason":"fixture"}})
                } else if scenario == VERIFY {
                    let context = prompt
                        .as_array()
                        .unwrap()
                        .iter()
                        .filter_map(|block| block["text"].as_str())
                        .flat_map(str::lines)
                        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
                        .find(|value| {
                            value["original_goal"].is_string() && value["recipient"].is_object()
                        })
                        .unwrap_or(Value::Null);
                    let failed = context["retained_decisions"]
                        .as_array()
                        .is_some_and(|events| {
                            events
                                .iter()
                                .any(|event| event["type"] == "VERIFICATION_FAILED")
                        });
                    if body.contains("Accept corrected check") && context["state"] != "RECONCILING"
                    {
                        json!({"name":"answer_submit","arguments":{"request_key":"finish","text":"Corrected check passed.","informational":true,"informational_reason":"fixture"}})
                    } else if context["state"] == "RECONCILING" {
                        json!({"name":"user_question_request","arguments":{"request_key":"acknowledge","question":"Use the corrected check?","recommended":1,"options":["Accept corrected check","Keep original"],"owner_decision_kind":"product_choice","why_only_owner":"Fixture owner choice."}})
                    } else if failed {
                        json!({"name":"verification_submit","arguments":{"request_key":"revise-check","verification":[FIXED]}})
                    } else {
                        json!({"name":"plan_submit","arguments":{"request_key":"initial-plan","plan":{
                            "tasks":[{"id":"work","role":"general","objective":"Write the output","dependencies":[],"scope":["work.txt"],"model":"auto"}],
                            "verification":[FAILED]}}})
                    }
                } else if body.contains(ANSWERS[0]) {
                    if scenario == SPRINT {
                        json!({"name":"sprint_plan_submit","arguments":{"request_key":"sprint-plan","tasks":[
                            {"key":"examples","title":"Document examples","description":"Write examples in plain English.","dependsOn":[]}
                        ]}})
                    } else {
                        json!({"name":"answer_submit","arguments":{"request_key":"finish","text":"Owner answers received.","informational":true,"informational_reason":"fixture"}})
                    }
                } else {
                    question()
                };
                call_tool(&relay, call).await;
                json!({"stopReason":"end_turn"})
            }
            _ if frame.get("id").is_none() => continue,
            method => panic!("unexpected ACP method {method}"),
        };
        wire::write_frame(
            &mut output,
            &json!({"jsonrpc":"2.0","id":frame["id"],"result":result}),
        )
        .await
        .unwrap();
    }
}

async fn call_tool(relay: &Value, call: Value) {
    use std::process::Stdio;
    let call = super::fixture_defaults(call);
    let mut child = tokio::process::Command::new(relay["command"].as_str().unwrap())
        .args(
            relay["args"]
                .as_array()
                .unwrap()
                .iter()
                .map(|arg| arg.as_str().unwrap()),
        )
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut input = BufReader::new(child.stdout.take().unwrap());
    let mut output = child.stdin.take().unwrap();
    wire::write_frame(
        &mut output,
        &json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":call}),
    )
    .await
    .unwrap();
    let reply = wire::read_frame(&mut input).await.unwrap().unwrap();
    if std::fs::read_to_string("scenario.txt").is_ok_and(|mode| mode == VERIFY) {
        use std::io::Write as _;
        let mut log = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open("../fixture-tool-log")
            .unwrap();
        writeln!(
            log,
            "{}: refused={}; code={}",
            call["name"], reply["result"]["isError"], reply["result"]["structuredContent"]["code"]
        )
        .unwrap();
    }
    assert!(
        reply.get("error").is_none() && reply["result"]["isError"] != true,
        "{} refused: {reply}",
        call["name"]
    );
    child.kill().await.unwrap();
}

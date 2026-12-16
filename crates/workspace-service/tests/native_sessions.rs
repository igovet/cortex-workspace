//! Custom harness: this executable is also the disposable ACP peer and relay.
#[path = "support/bundled_mcp_restart.rs"]
mod bundled_mcp_restart;
#[path = "support/command_acceptance.rs"]
mod command_acceptance;
#[path = "support/hermetic.rs"]
mod hermetic;
#[path = "support/orch_metrics.rs"]
mod orch_metrics;
#[cfg(feature = "test-observations")]
#[path = "support/outside_restart.rs"]
mod outside_restart;
#[path = "../../cortex-engine/src/bin/fake-engine.rs"]
mod peer;
#[path = "support/qa_handoff.rs"]
mod qa_handoff;
#[allow(dead_code)]
#[path = "support/scratch.rs"]
mod scratch;
/// The Release journeys' gate. Test hook: `CORTEX_TEST_RELEASE_JOURNEYS_UNAVAILABLE=1`
/// makes only these journeys see the verification sandbox as unavailable, to observe
/// how the explicit and the default (aggregate) invocation report it. Every other
/// case keeps the real observation.
fn release_journey_verification_available(root: &std::path::Path) -> bool {
    std::env::var_os("CORTEX_TEST_RELEASE_JOURNEYS_UNAVAILABLE").is_none()
        && verification_available(root)
}
fn verification_available(root: &std::path::Path) -> bool {
    match workspace_service::native_command_supervisor::observe_command_view(root, "read_only") {
        Ok(()) => true,
        Err(e) => {
            assert!(
                e.to_string()
                    .starts_with("native_command_sandbox_unavailable:")
                    || e.raw_os_error() == Some(libc::ENOTSUP),
                "{e}"
            );
            false
        }
    }
}
#[path = "../../../tests/fixtures/plan-choice-defaults.rs"]
mod fixture_choices;

use cortex_core::{
    lifecycle::{domain, runtime::RuntimeAction},
    store::journal,
    CoreResult, OpenMode, ProjectKey, Store, StoreChannel, TaskState,
};
use cortex_engine::environment::{CodexLauncher, EngineKind, LaunchSpec};
use serde_json::{json, Value};
use std::{collections::BTreeMap, os::unix::fs::DirBuilderExt, path::PathBuf, time::Duration};
use workspace_service::native_sessions::{NativeHost, SessionRole, SessionRoute};

// History queries select session_id, seq and the stored body in that order.
fn history_body(
    db: &rusqlite::Connection,
    row: &rusqlite::Row<'_>,
    kind: &str,
) -> CoreResult<String> {
    let session: String = row.get(0)?;
    journal::resolve(db, &session, row.get(1)?, kind, row.get(2)?)
}

struct Project(PathBuf);
impl Project {
    fn new() -> Self {
        Self::new_temp("native-session-long-project-path-regression")
    }
    fn new_temp(prefix: &str) -> Self {
        Self::new_at(&std::env::temp_dir(), prefix)
    }
    fn new_at(parent: &std::path::Path, prefix: &str) -> Self {
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let path = parent.join(format!(
            "{prefix}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&path)
            .unwrap_or_else(|err| {
                use std::os::unix::fs::MetadataExt;
                let parent_metadata =
                    std::fs::metadata(parent).map(|meta| (meta.mode(), meta.uid(), meta.gid()));
                panic!(
                    "cannot create fixture {} under {} (parent mode/uid/gid: {:?}): {err}",
                    path.display(),
                    parent.display(),
                    parent_metadata.map(|(mode, uid, gid)| (format!("{mode:#o}"), uid, gid)),
                );
            });
        Self(path)
    }
    fn key(&self) -> ProjectKey {
        ProjectKey::new(&self.0, StoreChannel::Dev).unwrap()
    }
    fn store(&self) -> Store {
        Store::open(self.key(), OpenMode::RuntimeValidate).unwrap()
    }
    async fn host(&self) -> NativeHost {
        let key = self.key();
        tokio::task::spawn_blocking(move || NativeHost::open(key))
            .await
            .unwrap()
            .unwrap()
    }
    // Native-write attribution fixtures need an engine that still permits native writes.
    fn native_writer_route(&self) -> SessionRoute {
        let mut route = self.route();
        route.launch.engine = EngineKind::OpenCode;
        let credentials = self.0.join(".cortex-dev/opencode");
        std::fs::create_dir_all(&credentials).unwrap();
        route.launch.credential_directory = credentials;
        route
    }
    fn legacy_route(&self) -> SessionRoute {
        let mut route = self.route();
        route.launch.engine = EngineKind::Claude;
        route
    }
    fn route(&self) -> SessionRoute {
        let executable = std::env::current_exe().unwrap();
        SessionRoute {
            launch: LaunchSpec {
                engine: EngineKind::Codex,
                executable: executable.clone(),
                args: vec!["native-host".into()],
                cwd: self.0.clone(),
                native_home: self.0.clone(),
                credential_directory: self.0.clone(),
                base_environment: BTreeMap::new(),
                codex_launcher: None,
                confinement: None,
            },
            relay: executable,
            broker_parent: self.0.join(".cortex-dev"),
            connection: "fake-only".into(),
            connection_limit: 4,
            model: "fixture-model".into(),
            parameters: BTreeMap::new(),
            instructions: "Fixture instructions; no model or credentials.".into(),
            deadline: Duration::from_secs(2),
        }
    }
}
impl Drop for Project {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.0).unwrap();
    }
}
fn call(name: &str, mut args: Value) -> String {
    if name == "plan_submit" && args.get("plan").is_some() {
        fixture_choices::fill_plan_choices(&mut args["plan"]);
    }
    if matches!(name, "ask_question" | "user_question_request") {
        declare_owner_decision(&mut args);
    }
    format!("call:{}", json!({"name":name,"arguments":args}))
}
/// Fixture owner questions are product choices: declare it the way the advertised
/// contract requires, unless the fixture declared something itself.
fn declare_owner_decision(args: &mut Value) {
    fn fill(form: &mut Value) {
        if form.get("question").is_some()
            && form.get("decision_kind").is_none()
            && form.get("owner_decision_kind").is_none()
        {
            form["owner_decision_kind"] = json!("product_choice");
            form["why_only_owner"] = json!("Fixture owner choice.");
        }
    }
    if [
        "skill_proposal",
        "scope_reduction",
        "worker_question_ref",
        "owner_action",
    ]
    .iter()
    .any(|key| args.get(*key).is_some())
    {
        return;
    }
    match args.get_mut("questions").and_then(Value::as_array_mut) {
        Some(items) => items.iter_mut().for_each(fill),
        None => fill(args),
    }
}
/// Standalone host fixtures drive the scoped coordinator explicitly. A service
/// Runtime normally dispatches this same consultation while the worker turn runs.
async fn consult_worker_question<T>(
    project: &Project,
    host: &NativeHost,
    owner: &cortex_core::ownership::OwnerEpoch,
    task: &str,
    work: impl std::future::Future<Output = T>,
) -> T {
    consult_worker_question_as(project, host, owner, task, work, None).await
}

async fn consult_worker_question_as<T>(
    project: &Project,
    host: &NativeHost,
    owner: &cortex_core::ownership::OwnerEpoch,
    task: &str,
    work: impl std::future::Future<Output = T>,
    answer: Option<&str>,
) -> T {
    let consult = async {
        let proposal = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let store = project.store();
                if let Some(trigger) = store
                    .read(|db| {
                        cortex_core::lifecycle::waits::question_consultation::pending(
                            db, task, None,
                        )
                    })
                    .unwrap()
                {
                    break trigger.obstacle;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("worker proposal was not retained");
        let driver = host
            .dispatch(
                task.into(),
                owner.clone(),
                SessionRole::OwnerDecision {
                    obstacle: proposal.clone(),
                },
                project.route(),
            )
            .await
            .unwrap();
        let args = json!({"worker_question_ref":proposal,"request_key":"forward-fixture-question"});
        let prompt = if let Some(answer) = answer {
            let mut args = args;
            args["answer"] = json!(answer);
            call("worker_question_resolve", args)
        } else {
            call("user_question_request", args)
        };
        let result = driver.prompt(&prompt).await.unwrap();
        assert_eq!(result.stop_reason, "end_turn");
        driver.shutdown().await.unwrap();
    };
    tokio::join!(work, consult).0
}
/// An inline fixture report completed with every required report section of every
/// template and of a review, so the presence check passes whatever the role.
fn with_sections(mut args: Value) -> Value {
    let Some(report) = args["report"]
        .as_str()
        .filter(|r| !r.starts_with("r_") || r.len() != 14)
    else {
        return args;
    };
    let mut report = report.to_owned();
    let mut seen = std::collections::BTreeSet::new();
    for (template, stage) in [
        ("general", "execution"),
        ("implementation", "execution"),
        ("investigation", "execution"),
        ("verification", "execution"),
        ("planning", "execution"),
        ("documentation", "execution"),
        ("general", "review"),
    ] {
        for s in cortex_core::assignment_brief::sections(template, stage)
            .iter()
            .filter(|s| s.required)
        {
            if seen.insert(s.heading) && !report.contains(&format!("## {}", s.heading)) {
                report.push_str(&format!("\n\n## {}\n\nFixture section.", s.heading));
            }
        }
    }
    args["report"] = json!(report);
    args
}
/// A reviewer finishes its own coverage: the journey's changed file and every
/// completed report of the current revision (implementation and earlier review) are read before the verdict, or
/// result_submit refuses it with exactly what is still unread.
async fn review_reads(
    p: &Project,
    review: &workspace_service::native_sessions::SessionDriver,
    task: &str,
    assignment: &str,
) {
    let (paths, reports): (Vec<String>, Vec<String>) = p
        .store()
        .read(|db| {
            let packet: String = db.query_row(
                "SELECT coalesce((SELECT payload_json FROM runtime_events WHERE task_id=? AND type='REVIEW_PACKET'
                 AND json_extract(payload_json,'$.assignment_ref')=? ORDER BY id DESC LIMIT 1),'{}')",
                (task, assignment),
                |r| r.get(0),
            )?;
            let packet: Value = serde_json::from_str(&packet)?;
            let paths = packet["packet"]["changed_files"]["files"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|f| f["current_sha256"].is_string())
                // Only the task's own changes are required reading.
                .filter(|f| f["required"] != false)
                .filter(|f| f["reviewed_before"] != true)
                .filter_map(|f| f["path"].as_str().map(str::to_owned))
                .collect();
            let reports = db
                .prepare(
                    "SELECT json_extract(n.result_json,'$.report_ref') FROM runtime_nodes n JOIN runtime_tasks t USING(task_id)
                     WHERE n.task_id=? AND n.revision=t.revision
                     AND json_type(n.result_json,'$.report_ref')='text' ORDER BY n.rowid",
                )?
                .query_map([task], |r| r.get(0))?
                .collect::<Result<Vec<_>, _>>()?;
            Ok((paths, reports))
        })
        .unwrap();
    for path in paths {
        review
            .prompt(&call("project_read", json!({"path":path})))
            .await
            .unwrap();
    }
    for report in reports {
        review
            .prompt(&call("read_report", json!({"report_id":report})))
            .await
            .unwrap();
    }
}
/// Terminal result revocation may close ACP before end_turn. Only an exact
/// durable host receipt confirms the result; transport loss alone never passes.
async fn submit_result(
    h: &NativeHost,
    d: &workspace_service::native_sessions::SessionDriver,
    task: &str,
    owner: &cortex_core::ownership::OwnerEpoch,
    assignment: &str,
    args: Value,
) {
    let key = args["request_key"].as_str().unwrap().to_owned();
    let args = with_sections(args);
    match d.prompt(&call("result_submit", args)).await {
        Ok(turn) => assert_eq!(turn.stop_reason, "end_turn"),
        Err(e) => assert_eq!(e.code(), "native_turn_outcome_unknown"),
    }
    let receipt = h
        .result_receipt(task.into(), owner.clone(), assignment.into(), key)
        .await
        .unwrap()
        .unwrap_or_else(|| panic!("exact result receipt missing for {assignment}"));
    assert_eq!(receipt["assignment_ref"], assignment);
    assert_eq!(receipt["outcome"], "recorded");
    assert_eq!(receipt["certified"], false);
}
async fn close(host: NativeHost) {
    tokio::task::spawn_blocking(move || drop(host))
        .await
        .unwrap();
}
async fn approved_workspace_drafts_through_engine_and_relay() {
    use cortex_core::workspace::control;
    use std::{io::Write, os::unix::fs::OpenOptionsExt};
    use workspace_service::{Config, LaunchSpec, Service};

    let home = Project::new();
    let current = Project::new_at(&home.0, "workspace");
    let state = home.0.join("state");
    let service = Service::bind_native(
        Config {
            runtime_dir: home.0.join("socket"),
            state_dir: state.clone(),
            allowed_root: home.0.clone(),
            launch: LaunchSpec::bare(),
            request_timeout: Duration::from_secs(2),
            shutdown_timeout: Duration::from_millis(150),
            event_capacity: 32,
        },
        std::sync::Arc::new(workspace_service::native_runtime::UnqualifiedRoutes),
    )
    .await
    .unwrap();
    let registered = service
        .register(&current.0, "Proposal fixture")
        .await
        .unwrap();
    let project = registered["projectId"].as_str().unwrap();
    let other = Project::new_at(&home.0, "other");
    let foreign = service.register(&other.0, "Other fixture").await.unwrap();
    let channel = if workspace_protocol::channel::current().is_dev() {
        StoreChannel::Dev
    } else {
        StoreChannel::Release
    };
    let key = ProjectKey::new(&current.0, channel).unwrap();
    let mut route = current.route();
    route.broker_parent = key.anchor_directory();
    let host = |key: ProjectKey, state: PathBuf| async move {
        tokio::task::spawn_blocking(move || {
            NativeHost::open_workspace(key, Default::default(), state)
        })
        .await
        .unwrap()
        .unwrap()
    };
    let h = host(key.clone(), state.clone()).await;
    let s = Store::open(key.clone(), OpenMode::RuntimeValidate).unwrap();
    let actor = format!("uid:{}", unsafe { libc::geteuid() });
    let owner = h
        .create("t".into(), "Propose drafts".into(), "owner".into())
        .await
        .unwrap();
    s.write(|db| {
        let root = current.0.to_str().unwrap();
        db.execute("INSERT INTO workspace_projects VALUES (?, ?, ?, 'now',1)", (project, root, &actor))?;
        db.execute("INSERT INTO workspace_tasks(task_id,project_id,description,execution_id,created_at) VALUES ('wt_source',?,'Source','we','now')", [project])?;
        db.execute("INSERT INTO acp_host_sessions VALUES ('host',?,'t','{\"name\":\"cortex-native\"}','{}','[]','now',NULL)", [root])?;
        db.execute("INSERT INTO workspace_executions VALUES ('we','wt_source','t','host',?,1,'now')", [owner.epoch])?;
        cortex_core::access::switch_tx(db, "t", "auto", "fixture", "acp_set_mode")
    }).unwrap();
    let drafts = || {
        s.read(|db| {
        let mut q = db.prepare("SELECT task_id,description,version FROM workspace_tasks WHERE project_id=? AND execution_id IS NULL ORDER BY sequence")?;
        let rows = q.query_map([project], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)?)))?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }).unwrap()
    };
    let pending = || async {
        tokio::time::timeout(Duration::from_secs(6), async {
            loop {
                let page = control::decisions(
                    &s,
                    project,
                    &actor,
                    &json!({"operation":"decisions.list","target":"we","limit":100}),
                )
                .unwrap();
                workspace_protocol::validate("DecisionPage", &page).unwrap();
                if let Some(row) = page["items"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|d| d["kind"] == "permission" && d["status"] == "pending")
                {
                    return row.clone();
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("owner card did not open")
    };
    let answer = |d: &Value, label: &str, serial: &str| {
        let option = d["options"]
            .as_array()
            .unwrap()
            .iter()
            .find(|o| o["label"] == label)
            .unwrap();
        control::answer(&s, project, &actor, &json!({"protocol":{"major":1,"minor":12},
            "projectId":project,"actorId":actor,"requestId":serial,"operation":"decisions.answer",
            "target":d["decisionId"],"expectedVersion":d["version"],"ownerEpoch":d["ownerEpoch"],
            "payload":{"executionId":"we","acpSessionId":"host","batchId":null,"answers":[{
                "decisionId":d["decisionId"],"questionId":d["questionId"],"expectedVersion":d["version"],
                "optionId":option["optionId"],"text":null}]}})).unwrap()
    };
    // The runtime's own decision for a proposal that starts no work: its event, keyed by
    // the request token, and its line in the source task's conversation.
    let applied = |key: &str| -> Option<Value> {
        use rusqlite::OptionalExtension;
        use sha2::Digest;
        let token = format!(
            "task-proposal-{:x}",
            sha2::Sha256::digest(json!(["t", key]).to_string().as_bytes())
        );
        s.read(|db| {
            Ok(db.query_row("SELECT payload_json FROM runtime_events WHERE task_id='t'
                AND type='TASK_PROPOSAL_APPLIED_BY_RUNTIME' AND json_extract(payload_json,'$.request_id')=?",
                [token], |r| r.get::<_, String>(0)).optional()?)
        }).unwrap().map(|raw| serde_json::from_str(&raw).unwrap())
    };
    let questions = || -> i64 {
        s.read(|db| {
            Ok(db.query_row(
                "SELECT count(*) FROM pending_questions WHERE dedup_key LIKE 'native_permission:%'",
                [],
                |r| r.get(0),
            )?)
        })
        .unwrap()
    };
    let notices = || -> Vec<String> {
        s.read(|db| {
            let mut q = db.prepare("SELECT session_id,seq,update_json FROM host_updates WHERE session_id='host'
                AND json_extract(update_json,'$.sessionUpdate')='workspace_runtime_notice' ORDER BY seq")?;
            let rows = q.query_and_then([], |row| {
                let raw = history_body(db, row, "update")?;
                let notice: Value = serde_json::from_str(&raw)?;
                Ok(notice["text"].as_str().expect("runtime notice text").to_owned())
            })?;
            rows.collect()
        }).unwrap()
    };
    async fn check(
        d: &workspace_service::native_sessions::SessionDriver,
        name: &str,
        args: Value,
        expected: Value,
    ) {
        let prompt = format!(
            "call:{}",
            json!({"name":name,"arguments":args,"__fixture_expect":expected})
        );
        assert_eq!(
            d.prompt(&prompt).await.unwrap().stop_reason,
            "end_turn",
            "{name}"
        );
    }
    let create = "workspace_task_create_propose";
    let edit = "workspace_task_edit_propose";
    let denied = json!({"/result/isError":true,"/result/structuredContent/code":"task_proposal_not_approved"});
    let recorded = json!({"/result/isError":false,"/result/structuredContent/outcome":"recorded"});
    let used = || json!({"/result/isError":true,"/result/structuredContent/code":"task_proposal_request_used"});
    let no_target = || json!({"/result/isError":true,"/result/structuredContent/code":"task_proposal_target_unavailable"});
    let stale =
        || json!({"/result/isError":true,"/result/structuredContent/code":"task_proposal_stale"});
    let d = h
        .dispatch(
            "t".into(),
            owner.clone(),
            SessionRole::Coordinator,
            route.clone(),
        )
        .await
        .unwrap();
    check(
        &d,
        "tools_discover",
        json!({"name":create}),
        json!({"/result/structuredContent/tool/name":create}),
    )
    .await;
    check(&d, create, json!({"project_id":foreign["projectId"],"request_key":"foreign","title":"Foreign","description":"No effect"}), no_target()).await;

    eprintln!("proposal fixture: coordinator discovery and foreign target checked");
    // A draft outside a sprint starts no work: the runtime saves it without an owner card.
    let initial = json!({"request_key":"standalone","title":"Local draft","description":"Full request\nSecond line"});
    check(&d, create, initial.clone(), recorded.clone()).await;
    assert_eq!(drafts().len(), 1);
    let local = &drafts()[0].0.clone();
    assert_eq!(questions(), 0);
    let event = applied("standalone").expect("runtime decision event");
    assert_eq!(
        (
            event["decided_by"].as_str(),
            event["task_id"].as_str(),
            event["operation"].as_str(),
            event["rule"].as_str()
        ),
        (
            Some("runtime"),
            Some(local.as_str()),
            Some(create),
            Some("no_work_started")
        )
    );
    assert_eq!(
        event["message"],
        "Saved draft «Local draft» in Proposal fixture."
    );
    assert_eq!(
        notices(),
        ["Saved draft «Local draft» in Proposal fixture."]
    );
    check(&d, create, initial.clone(), used()).await;
    assert_eq!(drafts().len(), 1);
    assert_eq!(notices().len(), 1);

    eprintln!("proposal fixture: runtime-decided standalone creation and replay checked");
    let standalone_edit = json!({"request_key":"rename","task_id":local,"expected_version":"1","title":"Renamed draft"});
    check(&d, edit, standalone_edit, recorded.clone()).await;
    assert_eq!(
        drafts()[0],
        (
            local.clone(),
            initial["description"].as_str().unwrap().into(),
            2
        )
    );
    assert_eq!(
        applied("rename").unwrap()["message"],
        "Updated saved draft «Renamed draft» in Proposal fixture."
    );

    // A stale version is still refused and changes nothing.
    let conflict = json!({"request_key":"race","task_id":local,"expected_version":"1","description":"Proposed against an old version"});
    check(&d, edit, conflict, stale()).await;
    assert!(applied("race").is_none());
    assert_eq!(drafts()[0].2, 2);
    assert_eq!(drafts()[0].1, initial["description"]);
    assert_eq!(questions(), 0);
    d.shutdown().await.unwrap();
    eprintln!("proposal fixture: runtime-decided edit and stale edit checked");
    // Enable a worker and seed a single already-created, idle sprint.
    let saved = state.join("product").join(format!("{project}.json"));
    std::fs::create_dir_all(saved.parent().unwrap()).unwrap();
    std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .mode(0o600)
        .open(&saved)
        .unwrap()
        .write_all(
            json!({"sprints":[{"id":"sp_fixture","projectId":project,"title":"Sprint",
            "taskIds":[],"planning":"created","targetBranch":"main","queueState":"complete",
            "checkout":{"kind":"main"},"runMode":"manual"}],"tasks":{}})
            .to_string()
            .as_bytes(),
        )
        .unwrap();
    s.write(|db| {
        db.execute("UPDATE runtime_tasks SET state='EXECUTING',revision=1 WHERE task_id='t'", [])?;
        db.execute("INSERT INTO runtime_nodes VALUES ('t',1,'n','worker-general','Work','[]','[]','execution','running','a',NULL)", [])?;
        Ok(())
    }).unwrap();
    let w = h
        .dispatch(
            "t".into(),
            owner.clone(),
            SessionRole::Worker {
                assignment: "a".into(),
            },
            route.clone(),
        )
        .await
        .unwrap();
    let product = || serde_json::from_slice::<Value>(&std::fs::read(&saved).unwrap()).unwrap();
    // A sprint's queue may start a new member, so adding one still asks the owner.
    let declined = json!({"request_key":"sprint-deny","sprint_id":"sp_fixture","title":"Declined","description":"Not added"});
    tokio::join!(check(&w, create, declined, denied.clone()), async {
        let card = pending().await;
        assert_eq!(card["permission"]["operation"], create);
        let why = card["permission"]["why"].as_str().unwrap();
        assert!(
            why.starts_with("Create saved draft in Proposal fixture. Sprint: Sprint.")
                && why.contains("may start it"),
            "{why}"
        );
        assert!(!why.contains('{'), "{why}");
        assert_eq!(
            answer(&card, "Deny", "answer-sprint-deny")["outcome"],
            "recorded"
        );
    });
    assert_eq!(drafts().len(), 1);
    assert_eq!(product()["sprints"][0]["taskIds"], json!([]));
    assert!(applied("sprint-deny").is_none());
    let sprint_create = json!({"request_key":"sprint","sprint_id":"sp_fixture","title":"Sprint draft","description":"Sprint draft v1"});
    tokio::join!(check(&w, create, sprint_create, recorded.clone()), async {
        let card = pending().await;
        let why = card["permission"]["why"].as_str().unwrap();
        assert!(
            why.contains("Sprint: Sprint.") && why.contains("Works in: the project folder"),
            "{why}"
        );
        assert_eq!(drafts().len(), 1);
        assert_eq!(
            answer(&card, "Allow once", "answer-sprint")["outcome"],
            "recorded"
        );
    });
    assert!(applied("sprint").is_none());
    let sprint_task = drafts()[1].0.clone();
    assert_eq!(product()["sprints"][0]["taskIds"], json!([sprint_task]));
    assert_eq!(product()["sprints"][0]["queueState"], "paused");
    assert_eq!(product()["tasks"][&sprint_task]["dependencies"], json!([]));

    // Editing a never-started draft in the sprint starts no work: the runtime's.
    let asked = questions();
    let update = json!({"request_key":"sprint-edit","task_id":sprint_task,"expected_version":"1","description":"Sprint draft v2"});
    check(&w, edit, update, recorded.clone()).await;
    assert_eq!(questions(), asked);
    assert_eq!(applied("sprint-edit").unwrap()["decided_by"], "runtime");
    assert_eq!(
        drafts()[1],
        (sprint_task.clone(), "Sprint draft v2".into(), 2)
    );
    assert_eq!(product()["sprints"][0]["taskIds"], json!([sprint_task]));
    check(&w, edit, json!({"request_key":"started-settings","task_id":"wt_source","expected_version":"1","settings":{"model":"fixture","effort":"","mode":"auto","language":"auto"}}), no_target()).await;
    w.shutdown().await.unwrap();
    close(h).await;

    eprintln!("proposal fixture: worker in-sprint changes and started-task refusal checked");
    // Reopen the real host on the same store. An orphaned owner card is withdrawn;
    // the earlier durable proposal keys still cannot create another task.
    let orphan = s
        .write(|db| {
            cortex_core::permission_decisions::open_tx(
                db,
                "t",
                None,
                "closed-channel",
                "orphan",
                "A pending task proposal",
                &json!({"operation":create}),
            )
        })
        .unwrap();
    let h = host(key, state.clone()).await;
    assert_eq!(
        s.read(|db| cortex_core::permission_decisions::state_tx(db, &orphan))
            .unwrap()
            .unwrap()
            .0,
        "withdrawn"
    );
    s.write(|db| {
        db.execute(
            "UPDATE runtime_tasks SET state='PLANNING' WHERE task_id='t'",
            [],
        )?;
        Ok(())
    })
    .unwrap();
    let d = h
        .dispatch("t".into(), owner, SessionRole::Coordinator, route)
        .await
        .unwrap();
    check(&d, create, initial, used()).await;
    assert_eq!(drafts().len(), 2);
    d.shutdown().await.unwrap();
    drop(s);
    close(h).await;
    service.stop().await.unwrap();
}

/// Focused coverage for task draft attachments, decided by the runtime because a
/// standalone draft starts no work. It deliberately uses a standalone draft so sprint
/// scheduling cannot mask attachment state.
async fn approved_task_proposal_attachments() {
    use cortex_core::workspace::control;
    use rusqlite::OptionalExtension;
    use sha2::Digest;
    use workspace_service::{Config, LaunchSpec, Service};
    let home = Project::new();
    let current = Project::new_at(&home.0, "attachment-workspace");
    let state = home.0.join("state");
    let service = Service::bind_native(
        Config {
            runtime_dir: home.0.join("socket"),
            state_dir: state.clone(),
            allowed_root: home.0.clone(),
            launch: LaunchSpec::bare(),
            request_timeout: Duration::from_secs(2),
            shutdown_timeout: Duration::from_millis(150),
            event_capacity: 32,
        },
        std::sync::Arc::new(workspace_service::native_runtime::UnqualifiedRoutes),
    )
    .await
    .unwrap();
    let registered = service
        .register(&current.0, "Attachment fixture")
        .await
        .unwrap();
    let project = registered["projectId"].as_str().unwrap().to_owned();
    let channel = if workspace_protocol::channel::current().is_dev() {
        StoreChannel::Dev
    } else {
        StoreChannel::Release
    };
    let key = ProjectKey::new(&current.0, channel).unwrap();
    let mut route = current.route();
    route.broker_parent = key.anchor_directory();
    let host = tokio::task::spawn_blocking({
        let key = key.clone();
        let state = state.clone();
        move || NativeHost::open_workspace(key, Default::default(), state)
    })
    .await
    .unwrap()
    .unwrap();
    let store = Store::open(key, OpenMode::RuntimeValidate).unwrap();
    let actor = format!("uid:{}", unsafe { libc::geteuid() });
    let owner = host
        .create("t".into(), "Attachment proposal".into(), "owner".into())
        .await
        .unwrap();
    store.write(|db| {
        let root = current.0.to_str().unwrap();
        db.execute("INSERT INTO workspace_projects VALUES (?, ?, ?, 'now',1)", (&project, root, &actor))?;
        db.execute("INSERT INTO workspace_tasks(task_id,project_id,description,execution_id,created_at) VALUES ('wt_source',?,'Source','we','now')", [&project])?;
        db.execute("INSERT INTO acp_host_sessions VALUES ('host',?,'t','{\"name\":\"cortex-native\"}','{}','[]','now',NULL)", [root])?;
        db.execute("INSERT INTO workspace_executions VALUES ('we','wt_source','t','host',?,1,'now')", [owner.epoch])?;
        cortex_core::access::switch_tx(db, "t", "auto", "fixture", "acp_set_mode")
    }).unwrap();
    let draft = |task: &str| {
        store.read(|db| {
        let row: Option<(String, i64)> = db.query_row("SELECT o.options_json,w.version FROM workspace_task_options o JOIN workspace_tasks w USING(task_id) WHERE w.task_id=?", [task], |r| Ok((r.get(0)?, r.get(1)?))).optional()?;
        Ok(row.map(|(raw, version)| (serde_json::from_str::<Value>(&raw).unwrap(), version)))
    }).unwrap()
    };
    let saved_attachments = |task: &str| {
        cortex_core::workspace::draft_attachments(&store, &project, &actor, task).unwrap()
    };
    let pending_none = || {
        let page = control::decisions(
            &store,
            &project,
            &actor,
            &json!({"operation":"decisions.list","target":"we","limit":100}),
        )
        .unwrap();
        !page["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|d| d["kind"] == "permission")
    };
    let product_path = state.join("product").join(format!("{project}.json"));
    std::fs::create_dir_all(product_path.parent().unwrap()).unwrap();
    {
        use std::{io::Write, os::unix::fs::OpenOptionsExt};
        let mut f = std::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&product_path)
            .unwrap();
        write!(
            f,
            "{}",
            json!({"tasks":{"wt_source":{"title":"Source"}},"sprints":[]})
        )
        .unwrap();
    }
    let driver = host
        .dispatch("t".into(), owner, SessionRole::Coordinator, route)
        .await
        .unwrap();
    let epoch = store
        .read(|db| {
            Ok(db.query_row(
                "SELECT owner_epoch FROM workspace_executions WHERE execution_id='we'",
                [],
                |row| row.get::<_, i64>(0),
            )?)
        })
        .unwrap();
    let version = cortex_core::workspace::edits::started_rename_version("we", epoch, 0);
    let lookup = format!(
        "call:{}",
        json!({"name":"read_workspace_item","arguments":{"project_id":project,"task_id":"wt_source"},"__fixture_expect":{"/result/isError":false,"/result/structuredContent/rename_version":version}})
    );
    assert_eq!(
        driver.prompt(&lookup).await.unwrap().stop_reason,
        "end_turn"
    );
    let rename = format!(
        "call:{}",
        json!({"name":"workspace_task_edit_propose","arguments":{"request_key":"rename-live","task_id":"wt_source","expected_version":version.to_string(),"title":"Owner-approved title"},"__fixture_expect":{"/result/isError":false,"/result/structuredContent/outcome":"recorded"}})
    );
    // A title rename of a kept started task starts no work: the runtime applies it.
    assert_eq!(
        driver.prompt(&rename).await.unwrap().stop_reason,
        "end_turn"
    );
    let renamed: String = store
        .read(|db| {
            Ok(db.query_row(
                "SELECT json_extract(payload_json,'$.message') FROM runtime_events
                 WHERE task_id='t' AND type='TASK_PROPOSAL_APPLIED_BY_RUNTIME'",
                [],
                |r| r.get(0),
            )?)
        })
        .unwrap();
    assert_eq!(
        renamed,
        "Renamed task «Source» to «Owner-approved title» in Attachment fixture."
    );
    let readback: Value = serde_json::from_slice(&std::fs::read(&product_path).unwrap()).unwrap();
    assert_eq!(
        readback["tasks"]["wt_source"]["title"],
        "Owner-approved title"
    );
    assert_eq!(
        draft("wt_source").unwrap().0["draftTitle"],
        "Owner-approved title"
    );
    let file = json!({"name":"brief.txt","mimeType":"text/plain","data":"aGk="});
    let create = format!(
        "call:{}",
        json!({"name":"workspace_task_create_propose","arguments":{"request_key":"with-file","title":"With file","description":"Request","attachments":[file.clone()]},"__fixture_expect":{"/result/isError":false,"/result/structuredContent/outcome":"recorded"}})
    );
    let task = format!(
        "wt_{}",
        &format!(
            "{:x}",
            sha2::Sha256::digest(json!(["t", "with-file"]).to_string().as_bytes())
        )[..32]
    );
    assert!(draft(&task).is_none());
    assert_eq!(
        driver.prompt(&create).await.unwrap().stop_reason,
        "end_turn"
    );
    let (_, version) = draft(&task).expect("runtime-saved draft missing");
    assert_eq!(version, 1);
    assert_eq!(saved_attachments(&task), json!([file.clone()]));

    let edit = |key: &str, expected: &str, extra: Value| {
        call(
            "workspace_task_edit_propose",
            json!({"request_key":key,"task_id":task,"expected_version":expected,"attachments":extra}),
        )
    };
    let omitted = call(
        "workspace_task_edit_propose",
        json!({"request_key":"omit","task_id":task,"expected_version":"1","description":"Updated"}),
    );
    assert_eq!(
        driver.prompt(&omitted).await.unwrap().stop_reason,
        "end_turn"
    );
    assert_eq!(saved_attachments(&task), json!([file.clone()]));
    let clear = edit("clear", "2", json!([]));
    assert_eq!(driver.prompt(&clear).await.unwrap().stop_reason, "end_turn");
    assert_eq!(saved_attachments(&task), json!([]));
    // An edit against an older version is refused and keeps the saved list.
    let stale = format!(
        "call:{}",
        json!({"name":"workspace_task_edit_propose","arguments":{"request_key":"stale-file","task_id":task,"expected_version":"2","attachments":[file]},
            "__fixture_expect":{"/result/isError":true,"/result/structuredContent/code":"task_proposal_stale"}})
    );
    assert_eq!(driver.prompt(&stale).await.unwrap().stop_reason, "end_turn");
    assert_eq!(saved_attachments(&task), json!([]));
    assert!(
        pending_none(),
        "no owner card for a proposal that starts no work"
    );
    driver.shutdown().await.unwrap();
    close(host).await;
    service.stop().await.unwrap();
    println!("task proposal attachments: runtime-decided rename, create, omitted edit, clear, and stale edit passed");
}

async fn related_reports_through_engine_and_relay() {
    use cortex_core::store::documents::{Publication, Publisher};
    use workspace_service::{Config, LaunchSpec, Service};

    let home = Project::new();
    let current = Project::new_at(&home.0, "current");
    let other = Project::new_at(&home.0, "other");
    let state = home.0.join("state");
    let service = Service::bind_native(
        Config {
            runtime_dir: home.0.join("socket"),
            state_dir: state.clone(),
            allowed_root: home.0.clone(),
            launch: LaunchSpec::bare(),
            request_timeout: Duration::from_secs(2),
            shutdown_timeout: Duration::from_millis(150),
            event_capacity: 32,
        },
        std::sync::Arc::new(workspace_service::native_runtime::UnqualifiedRoutes),
    )
    .await
    .unwrap();
    let source = service.register(&current.0, "Current").await.unwrap();
    let registered = service.register(&other.0, "Related").await.unwrap();
    let project = registered["projectId"].as_str().unwrap();
    let channel = if workspace_protocol::channel::current().is_dev() {
        StoreChannel::Dev
    } else {
        StoreChannel::Release
    };
    let kind = |p: &Project| ProjectKey::new(&p.0, channel).unwrap();
    let key = kind(&current);
    let broker_parent = key.anchor_directory();
    let h = tokio::task::spawn_blocking(move || {
        NativeHost::open_workspace(key, Default::default(), state)
    })
    .await
    .unwrap()
    .unwrap();
    let s = Store::open(kind(&current), OpenMode::RuntimeValidate).unwrap();
    let target = Store::open(kind(&other), OpenMode::Initialize).unwrap();
    let uid = format!("uid:{}", unsafe { libc::geteuid() });
    let bind_project = |store: &Store, id: &str, p: &Project| {
        store
            .write(|db| {
                db.execute(
                    "INSERT INTO workspace_projects VALUES (?, ?, ?, 'now',1)",
                    (id, p.0.to_str().unwrap(), &uid),
                )?;
                Ok(())
            })
            .unwrap()
    };
    bind_project(&s, source["projectId"].as_str().unwrap(), &current);
    bind_project(&target, project, &other);

    let task = "t_related";
    cortex_core::lifecycle::TaskMachine::new(&target)
        .create(task, "Related task", "fixture")
        .unwrap();
    let api = Publisher::new(&target);
    let draft = api
        .create_draft(task, "fixture", "general", "draft")
        .unwrap();
    let body = format!(
        "{}\n\n# Background\n\n{}",
        draft.markdown.lines().next().unwrap(),
        "line\n".repeat(100)
    );
    api.write_draft(task, "fixture", &draft.draft_id, &body)
        .unwrap();
    let report = api
        .publish(
            task,
            "fixture",
            &draft.draft_id,
            "publish",
            Publication {
                title: "Background",
                summary: "context",
                author: "fixture",
                source_revision: 0,
                artifacts: json!([]),
            },
        )
        .unwrap();
    let report_id = report.report_id.as_str();
    let owner = h
        .create("t".into(), "Related lookup fixture".into(), "owner".into())
        .await
        .unwrap();
    let mut route = current.route();
    route.broker_parent = broker_parent;

    async fn check(
        d: &workspace_service::native_sessions::SessionDriver,
        name: &str,
        args: Value,
        expected: Value,
    ) {
        let prompt = format!(
            "call:{}",
            json!({"name":name,"arguments":args,"__fixture_expect":expected})
        );
        assert_eq!(
            d.prompt(&prompt).await.unwrap().stop_reason,
            "end_turn",
            "{name}"
        );
    }
    let d = h
        .dispatch(
            "t".into(),
            owner.clone(),
            SessionRole::Coordinator,
            route.clone(),
        )
        .await
        .unwrap();
    check(
        &d,
        "tools_discover",
        json!({"name":"read_workspace_item"}),
        json!({"/result/structuredContent/tool/name":"read_workspace_item"}),
    )
    .await;
    check(
        &d,
        "read_workspace_item",
        json!({"project_id":project}),
        json!({"/result/isError":false,"/result/structuredContent/project_id":project,
        "/result/structuredContent/kind":"project"}),
    )
    .await;
    check(
        &d,
        "read_report",
        json!({"report_id":report_id,"limit":17}),
        json!({"/result/isError":false,"/result/structuredContent/report_id":report_id,
        "/result/structuredContent/markdown":body[..17]}),
    )
    .await;
    d.shutdown().await.unwrap();
    s.write(|db| {
        db.execute("UPDATE runtime_tasks SET state='EXECUTING',revision=1,plan_json=? WHERE task_id='t'",
            [json!({"tasks":[{"id":"n","competencies":["backend"]}]}).to_string()])?;
        db.execute("INSERT INTO runtime_nodes VALUES ('t',1,'n','worker-general','Work','[]','[\"src\"]','execution','running','a',NULL)",[])?;
        Ok(())
    }).unwrap();
    let w = h
        .dispatch(
            "t".into(),
            owner,
            SessionRole::Worker {
                assignment: "a".into(),
            },
            route,
        )
        .await
        .unwrap();
    s.write(|db| {
        cortex_core::lifecycle::event_tx(
            db,
            "t",
            "USER_STEERING",
            json!({"text":format!("Read project `{project}` and task `{task}` for background.")}),
        )?;
        Ok(())
    })
    .unwrap();
    check(
        &w,
        "read_workspace_item",
        json!({"project_id":project}),
        json!({"/result/isError":false,"/result/structuredContent/project_id":project,
        "/result/structuredContent/kind":"project"}),
    )
    .await;
    check(
        &w,
        "read_report",
        json!({"project_id":project,"report_id":report_id,"limit":19}),
        json!({"/result/isError":false,"/result/structuredContent/report_id":report_id,
        "/result/structuredContent/markdown":body[..19]}),
    )
    .await;
    w.shutdown().await.unwrap();
    let receipts: u32 = s
        .read(|db| {
            Ok(db.query_row(
                "SELECT count(*) FROM runtime_events WHERE type='REPORT_PAGE_READ' AND task_id='t'",
                [],
                |r| r.get(0),
            )?)
        })
        .unwrap();
    assert_eq!(receipts, 0);
    drop(target);
    drop(s);
    close(h).await;
    service.stop().await.unwrap();
}

async fn release_verification_through_engine_and_relay() {
    use cortex_core::lifecycle::release_qualification::{self, Channel, Policy, Profile};

    let project = Project::new();
    let host = project.host().await;
    let store = project.store();
    let owner = host
        .create(
            "level".into(),
            "Change the desktop package".into(),
            "owner".into(),
        )
        .await
        .unwrap();
    let route = project.route();
    let policy = |task: &str| {
        store
            .read(|db| release_qualification::policy_for(db, task))
            .unwrap()
    };

    let call = |name: &str, args: Value, expected: Value| {
        format!(
            "call:{}",
            json!({"name":name,"arguments":args,"__fixture_expect":expected})
        )
    };
    let set =
        |channel: &str| json!({"channel":channel,"reason":"Changes the Dev package payload."});
    let d = host
        .dispatch(
            "level".into(),
            owner.clone(),
            SessionRole::Coordinator,
            route.clone(),
        )
        .await
        .unwrap();
    d.prompt(&call(
        "tools_discover",
        json!({"name":"release_verification_set"}),
        json!({"/result/structuredContent/tool/name":"release_verification_set"}),
    ))
    .await
    .unwrap();
    d.prompt(&call(
        "release_verification_set",
        json!({"channel":"dev","reason":" "}),
        json!({"/result/isError":true,"/result/structuredContent/code":"invalid_arguments"}),
    ))
    .await
    .unwrap();
    assert_eq!(policy("level"), None);
    d.prompt(&call(
        "release_verification_set",
        set("dev"),
        json!({"/result/isError":false,"/result/structuredContent/channel":"dev"}),
    ))
    .await
    .unwrap();
    d.prompt(&call("release_verification_set", set("release"),
        json!({"/result/isError":true,"/result/structuredContent/code":"release_qualification_already_bound"}))).await.unwrap();
    assert_eq!(
        policy("level"),
        Some(Policy {
            channel: Channel::Dev,
            profile: Profile::CortexDesktopDebV1
        })
    );
    d.shutdown().await.unwrap();

    let owner = host
        .create(
            "running".into(),
            "Ordinary running task".into(),
            "owner".into(),
        )
        .await
        .unwrap();
    store.write(|db| {
        db.execute("UPDATE runtime_tasks SET state='EXECUTING',revision=1,plan_json=? WHERE task_id='running'",
            [json!({"tasks":[{"id":"n","competencies":["testing"]}]}).to_string()])?;
        db.execute("INSERT INTO runtime_nodes VALUES ('running',1,'n','worker-general','Work','[]','[\"src\"]','execution','running','a',NULL)",[])?;
        Ok(())
    }).unwrap();
    let w = host
        .dispatch(
            "running".into(),
            owner,
            SessionRole::Worker {
                assignment: "a".into(),
            },
            route,
        )
        .await
        .unwrap();
    w.prompt(&call(
        "release_verification_set",
        set("release"),
        json!({"/error/data/code":"tool_not_offered"}),
    ))
    .await
    .unwrap();
    w.shutdown().await.unwrap();
    assert_eq!(policy("running"), None);
    drop(store);
    close(host).await;
}

async fn document_tools_through_engine_and_relay() {
    let p = Project::new();
    let h = p.host().await;
    let o = h
        .create("t".into(), "Document evidence".into(), "owner".into())
        .await
        .unwrap();
    let s = p.store();
    let d = h
        .dispatch("t".into(), o.clone(), SessionRole::Coordinator, p.route())
        .await
        .unwrap();
    async fn checked(
        d: &workspace_service::native_sessions::SessionDriver,
        name: &str,
        args: Value,
        expected: Value,
        stop: &str,
    ) {
        let prompt = format!(
            "call:{}",
            json!({"name":name,"arguments":args,"__fixture_expect":expected})
        );
        assert_eq!(d.prompt(&prompt).await.unwrap().stop_reason, stop);
    }
    let create = json!({"template":"implementation","request_key":"draft"});
    checked(
        &d,
        "create_draft",
        create.clone(),
        json!({"/result/isError":false}),
        "end_turn",
    )
    .await;
    checked(
        &d,
        "create_draft",
        create,
        json!({"/result/isError":false}),
        "end_turn",
    )
    .await;
    let draft = s
        .read(|db| Ok(db.query_row("SELECT id FROM drafts", [], |r| r.get::<_, String>(0))?))
        .unwrap();
    assert_eq!(
        s.read(|db| Ok(db.query_row("SELECT count(*) FROM drafts", [], |r| r.get::<_, i64>(0))?))
            .unwrap(),
        1
    );
    checked(
        &d,
        "create_draft",
        json!({"template":"general","request_key":"draft"}),
        json!({"/result/isError":true,"/result/structuredContent/code":"payload_conflict","/result/structuredContent/field":"request_key"}),
        "end_turn",
    )
    .await;
    checked(
        &d,
        "create_draft",
        // The pipeline template is not offered: the schema refuses it before the store.
        json!({"template":"pipeline","request_key":"pipeline"}),
        json!({"/error/code":-32602,"/error/data/code":"invalid_arguments"}),
        "refusal",
    )
    .await;
    checked(
        &d,
        "list_reports",
        json!({}),
        json!({"/result/structuredContent/own_drafts/0/draft_id":draft,
        "/result/structuredContent/reports":[],"/result/structuredContent/next_cursor":null}),
        "end_turn",
    )
    .await;
    let body = format!(
        "Cortex draft ID: `{draft}`\n\n# Report\n\n{}",
        "évidence ".repeat(700)
    );
    let malformed =
        |key: &str| json!({"draft_id":draft,"content":"Missing original marker","request_key":key});
    let ambiguous = json!({"draft_id":draft,"content":body,"request_key":"legacy-ambiguous"});
    s.write(|db| {
        let channel:String=db.query_row("SELECT actor FROM runtime_requests WHERE request_key='draft' AND operation='create_draft'",[],|r|r.get(0))?;
        for arguments in [malformed("legacy-refusal"),ambiguous.clone()] {
            cortex_core::lifecycle::request_tx(db,"t",&channel,arguments["request_key"].as_str().unwrap(),"draft_write",&arguments,||Ok(json!({"status":"pending"})))?;
        }
        Ok(())
    }).unwrap();
    // Crash window: the replacement reached disk, its acknowledgement did not.
    let principal: String = s
        .read(|db| {
            Ok(db.query_row(
                "SELECT owner_thread_id FROM drafts WHERE id=?",
                [&draft],
                |r| r.get(0),
            )?)
        })
        .unwrap();
    let publisher = cortex_core::store::documents::Publisher::new(&s);
    publisher
        .write_draft("t", &principal, &draft, &body)
        .unwrap();
    let later = format!("Cortex draft ID: `{draft}`\n\nA later independent edit.");
    publisher
        .write_draft("t", &principal, &draft, &later)
        .unwrap();
    for key in ["new-refusal", "legacy-refusal", "legacy-refusal"] {
        checked(
            &d,
            "draft_write",
            malformed(key),
            json!({"/result/isError":true,"/result/structuredContent/code":"draft_marker_missing"}),
            "end_turn",
        )
        .await;
    }
    for _ in 0..2 {
        checked(&d,"draft_write",json!({"draft_id":"d_ffffffffffff","request_key":"missing-refusal","content":"Cortex draft ID: `d_ffffffffffff`\n\nBody"}),
            json!({"/result/isError":true,"/result/structuredContent/code":"draft_not_found"}),"end_turn").await;
    }
    checked(&d,"draft_write",ambiguous,json!({"/result/isError":true,"/result/structuredContent/code":"native_draft_write_outcome_unknown"}),"end_turn").await;
    assert_eq!(
        publisher
            .read_draft("t", &principal, &draft, None, 4000)
            .unwrap()
            .markdown,
        later
    );
    s.read(|db| {
        let n:i64=db.query_row("SELECT count(*) FROM runtime_requests WHERE operation='draft_write' AND json_extract(result_json,'$.outcome')='not_started' AND json_extract(result_json,'$.settled')=1",[],|r|r.get(0))?;
        assert_eq!(n,3);
        let events:i64=db.query_row("SELECT count(*) FROM runtime_events WHERE type='DRAFT_WRITE_REFUSED'",[],|r|r.get(0))?;
        assert_eq!(events,3);
        let pending=cortex_core::lifecycle::automatic::unknown_effects(db,"t")?;
        let channel:String=db.query_row("SELECT actor FROM runtime_requests WHERE request_key='draft' AND operation='create_draft'",[],|r|r.get(0))?;
        assert_eq!(pending,vec![json!({"actor":channel,"request":"legacy-ambiguous","operation":"draft_write"})]);
        Ok(())
    }).unwrap();
    let write = json!({"draft_id":draft,"content":body,"request_key":"write"});
    checked(
        &d,
        "draft_write",
        write.clone(),
        json!({"/result/structuredContent/outcome":"written"}),
        "end_turn",
    )
    .await;
    checked(
        &d,
        "draft_write",
        write,
        json!({"/result/structuredContent/outcome":"written"}),
        "end_turn",
    )
    .await;
    let newer = format!("{body}\nLater edit.");
    checked(
        &d,
        "draft_write",
        json!({"draft_id":draft,"content":newer,"request_key":"newer"}),
        json!({"/result/isError":false}),
        "end_turn",
    )
    .await;
    // An old acknowledged replacement must not overwrite a later edit.
    checked(
        &d,
        "draft_write",
        json!({"draft_id":draft,"content":body,"request_key":"write"}),
        json!({"/result/isError":false}),
        "end_turn",
    )
    .await;
    checked(
        &d,
        "draft_write",
        json!({"draft_id":draft,"content":"changed","request_key":"write"}),
        json!({"/result/isError":true,"/result/structuredContent/code":"payload_conflict"}),
        "end_turn",
    )
    .await;
    let body = newer;
    checked(
        &d,
        "read_draft",
        json!({"draft_id":draft,"limit":1}),
        json!({"/result/structuredContent/total_characters":body.chars().count()}),
        "end_turn",
    )
    .await;
    checked(
        &d,
        "read_draft",
        json!({"draft_id":draft,"limit":80}),
        json!({"/result/structuredContent/markdown":body.chars().take(80).collect::<String>()}),
        "end_turn",
    )
    .await;
    let publish = json!({"draft_id":draft,"title":"Fixture report","summary":"Fixture evidence",
        "author":"coordinator","request_key":"publish"});
    checked(
        &d,
        "write_report",
        publish.clone(),
        json!({"/result/isError":false}),
        "end_turn",
    )
    .await;
    checked(
        &d,
        "write_report",
        publish,
        json!({"/result/isError":false}),
        "end_turn",
    )
    .await;
    let report = s
        .read(|db| Ok(db.query_row("SELECT id FROM reports", [], |r| r.get::<_, String>(0))?))
        .unwrap();
    checked(&d,"read_report",json!({"report_id":report,"limit":80}),
        json!({"/result/structuredContent/markdown":body.chars().take(80).collect::<String>(),
            "/result/structuredContent/source_revision":0,"/result/structuredContent/title":"Fixture report"}),"end_turn").await;
    let cursor = cortex_core::store::documents::Publisher::new(&s)
        .read_report("t", &report, None, 80)
        .unwrap()
        .next_cursor
        .unwrap();
    checked(&d,"read_report",json!({"cursor":cursor,"limit":80}),
        json!({"/result/structuredContent/report_id":report,
            "/result/structuredContent/markdown":body.chars().skip(80).take(80).collect::<String>()}),"end_turn").await;
    checked(&d,"list_reports",json!({"limit":1}),json!({
        "/result/structuredContent/reports/0/report_id":report,"/result/structuredContent/own_drafts":[],
        "/result/structuredContent/changes/0/reference":report}),"end_turn").await;
    checked(
        &d,
        "tools_discover",
        json!({"name":"read_report"}),
        json!({"/result/structuredContent/tool/name":"read_report",
            "/result/structuredContent/tool/inputSchema/properties/limit/maximum":cortex_core::store::documents::REPORT_PAGE_CHARS}),
        "end_turn",
    )
    .await;
    checked(
        &d,
        "tools_discover",
        json!({"name":"command_run"}),
        json!({"/result/isError":true,"/result/structuredContent/code":"tool_not_available"}),
        "end_turn",
    )
    .await;
    checked(
        &d,
        "tools_discover",
        json!({"limit":1}),
        json!({"/result/structuredContent/tools/0/read_batch_supported":false}),
        "end_turn",
    )
    .await;
    // End this principal without changing task lifecycle. A worker receives only
    // its own drafts and cannot submit the coordinator's published report.
    d.shutdown().await.unwrap();
    s.write(|db| {
        db.execute("UPDATE runtime_tasks SET state='EXECUTING',revision=1 WHERE task_id='t'",[])?;
        db.execute("INSERT INTO runtime_nodes VALUES ('t',1,'n','worker-backend-dev','Work','[]','[\"src\"]','execution','running','a',NULL)",[])?;
        Ok(())
    }).unwrap();
    let w = h
        .dispatch(
            "t".into(),
            o.clone(),
            SessionRole::Worker {
                assignment: "a".into(),
            },
            p.route(),
        )
        .await
        .unwrap();
    checked(
        &w,
        "read_draft",
        json!({"draft_id":draft}),
        json!({"/result/isError":true,"/result/structuredContent/field":"draft_id"}),
        "end_turn",
    )
    .await;
    // A foreign report is a correctable refusal: the worker reads why, nothing is recorded,
    // and the refusal is retained by its code for the owner.
    checked(
        &w,
        "result_submit",
        json!({"report":report,"summary":"Not mine","checks":[],"request_key":"foreign-result"}),
        json!({"/result/isError":true,"/result/structuredContent/code":"result_report_not_owned",
            "/result/structuredContent/recorded":false}),
        "end_turn",
    )
    .await;
    assert_eq!(
        s.read(|db| Ok(db.query_row(
            "SELECT json_extract(payload_json,'$.code') FROM runtime_events WHERE type='WORKER_RESULT_REFUSED'",
            [],
            |r| r.get::<_, String>(0),
        )?))
        .unwrap(),
        "result_report_not_owned"
    );
    checked(
        &w,
        "read_report",
        json!({"report_id":report,"limit":80}),
        json!({"/result/isError":false}),
        "end_turn",
    )
    .await;
    checked(
        &w,
        "create_draft",
        json!({"template":"implementation","request_key":"worker-draft"}),
        json!({"/result/isError":false}),
        "end_turn",
    )
    .await;
    let own = s
        .read(|db| {
            Ok(db.query_row(
                "SELECT id FROM drafts WHERE published_report_id IS NULL",
                [],
                |r| r.get::<_, String>(0),
            )?)
        })
        .unwrap();
    // A published report the result names is checked for its required sections too.
    checked(&w,"draft_write",json!({"draft_id":own,"content":format!("Cortex draft ID: `{own}`\n\n# Worker\n\nObserved.\n\n## Changes\n\nNone.\n\n## Verification\n\nNone run.\n\n## Risks and remaining work\n\nNone."),
        "request_key":"worker-write"}),json!({"/result/isError":false}),"end_turn").await;
    checked(
        &w,
        "write_report",
        json!({"draft_id":own,"title":"Worker report","summary":"Worker evidence",
        "author":"backend-dev","request_key":"worker-publish"}),
        json!({"/result/isError":false}),
        "end_turn",
    )
    .await;
    let own_report = s
        .read(|db| {
            Ok(db.query_row(
                "SELECT published_report_id FROM drafts WHERE id=?",
                [&own],
                |r| r.get::<_, String>(0),
            )?)
        })
        .unwrap();
    submit_result(
        &h,
        &w,
        "t",
        &o,
        "a",
        json!({"report":own_report,
        "summary":"Own published evidence","checks":[],"request_key":"own-result"}),
    )
    .await;
    w.shutdown().await.unwrap();
    drop(s);
    close(h).await;
}
async fn project_git_diff_before_first_commit() {
    let p = Project::new_temp("cw-unborn-git");
    let git = |args: &[&str]| {
        assert!(std::process::Command::new("/usr/bin/git")
            .args(args)
            .current_dir(&p.0)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .status()
            .unwrap()
            .success());
    };
    git(&["init", "-q"]);
    std::fs::write(p.0.join("staged.txt"), "staged contents\n").unwrap();
    std::fs::write(p.0.join("edited.txt"), "index contents\n").unwrap();
    git(&["add", "staged.txt", "edited.txt"]);
    std::fs::write(p.0.join("edited.txt"), "worktree contents\n").unwrap();
    let h = p.host().await;
    let owner = h
        .create("t".into(), "First commit fixture".into(), "owner".into())
        .await
        .unwrap();
    let coordinator = h
        .dispatch("t".into(), owner, SessionRole::Coordinator, p.route())
        .await
        .unwrap();
    coordinator
        .prompt(&call(
            "project_git",
            json!({"kind":"diff","request_key":"unborn"}),
        ))
        .await
        .unwrap();
    let store = p.store();
    let receipt: Value = store
        .read(|db| {
            let body: String = db.query_row(
                "SELECT result_json FROM runtime_requests WHERE request_key='unborn'",
                [],
                |r| r.get(0),
            )?;
            Ok(serde_json::from_str(&body)?)
        })
        .unwrap();
    assert_eq!(receipt["exit_code"], 0, "{receipt}");
    let output = receipt["output"].as_str().unwrap();
    assert!(
        output.contains("+staged contents") && output.contains("+worktree contents"),
        "{output}"
    );
    assert!(!output.contains("index contents"), "{output}");
    coordinator.shutdown().await.unwrap();
    drop(store);
    close(h).await;
}

async fn initialized_cortex_transport_loss_ends_the_turn() {
    let p = Project::new_temp("cw-mcp-transport-loss");
    let h = p.host().await;
    let owner = h
        .create(
            "t".into(),
            "Cortex transport fixture".into(),
            "owner".into(),
        )
        .await
        .unwrap();
    let mut route = p.route();
    route.deadline = Duration::from_secs(10);
    let coordinator = h
        .dispatch("t".into(), owner, SessionRole::Coordinator, route)
        .await
        .unwrap();
    let error = coordinator
        .prompt(&call("__fixture_drop_cortex_relay", json!({})))
        .await
        .unwrap_err();
    assert!(
        matches!(
            error,
            cortex_core::CoreError::PromptOutcomeUnknown(
                cortex_core::error::PromptFailure::McpTransportClosed("peer_eof")
            )
        ),
        "{error:?}"
    );
    coordinator.shutdown().await.unwrap();
    close(h).await;
}

async fn project_read_accepts_both_returned_continuation_columns() {
    let p = Project::new_temp("cw-read-continuations");
    std::fs::write(p.0.join("ordinary.txt"), "first\nsecond\n").unwrap();
    std::fs::write(p.0.join("split.txt"), format!("{}tail\n", "a".repeat(2000))).unwrap();
    let h = p.host().await;
    let owner = h
        .create(
            "t".into(),
            "Project pagination fixture".into(),
            "owner".into(),
        )
        .await
        .unwrap();
    let coordinator = h
        .dispatch("t".into(), owner, SessionRole::Coordinator, p.route())
        .await
        .unwrap();
    for (arguments, expected) in [
        (
            json!({"path":"ordinary.txt","limit":1}),
            json!({
            "/result/structuredContent/next_offset":2,"/result/structuredContent/next_column":null}),
        ),
        (
            json!({"path":"ordinary.txt","offset":2,"column":null,"line_numbers":false}),
            json!({
            "/result/structuredContent/content":"second\n"}),
        ),
        (
            json!({"path":"split.txt","line_numbers":false}),
            json!({
            "/result/structuredContent/next_offset":1,"/result/structuredContent/next_column":2001}),
        ),
        (
            json!({"path":"split.txt","offset":1,"column":2001,"line_numbers":false}),
            json!({
            "/result/structuredContent/content":"tail\n"}),
        ),
    ] {
        let prompt = format!(
            "call:{}",
            json!({"name":"project_read","arguments":arguments,
            "__fixture_expect":expected})
        );
        coordinator.prompt(&prompt).await.unwrap();
    }
    coordinator.shutdown().await.unwrap();
    close(h).await;
}

async fn compile_error_local_correction() {
    use sha2::{Digest, Sha256};

    let mut rustup = std::process::Command::new("rustup");
    rustup.args(["which", "rustc"]);
    // The test HOME is private. Resolve the installed compiler before entering
    // the command sandbox, so the worker does not need the rustup shim there.
    if std::env::var_os("RUSTUP_HOME").is_none() {
        if let Some(home) = std::env::var_os("CORTEX_TEST_REAL_HOME") {
            rustup.env("RUSTUP_HOME", PathBuf::from(home).join(".rustup"));
        }
    }
    let compiler = rustup.output().expect("resolve the pinned rustc");
    assert!(
        compiler.status.success(),
        "{}",
        String::from_utf8_lossy(&compiler.stderr)
    );
    let compiler = std::str::from_utf8(&compiler.stdout).unwrap().trim();

    let p = Project::new_temp("cw-compile-repair");
    let file = "compile_repair.rs";
    let broken = "compile_error!(\"fixture compilation failure\");\n";
    let corrected = "pub fn corrected() {}\n";
    std::fs::write(p.0.join(file), broken).unwrap();
    let host = p.host().await;
    let owner = host
        .create(
            "t".into(),
            "Correct the compilation error".into(),
            "owner".into(),
        )
        .await
        .unwrap();
    let store = p.store();
    store
        .write(|db| {
            db.execute(
                "UPDATE runtime_tasks SET state='EXECUTING', revision=1 WHERE task_id='t'",
                [],
            )?;
            db.execute(
                "INSERT INTO runtime_nodes VALUES
                 ('t',1,'n','worker-backend-dev','Correct the source','[]',?,'execution','running','a',NULL)",
                [json!([file]).to_string()],
            )?;
            cortex_core::access::switch_tx(db, "t", "development", "fixture-compile", "acp_set_mode")
        })
        .unwrap();
    let mut route = p.route();
    route.deadline = Duration::from_secs(20);
    let worker = host
        .dispatch(
            "t".into(),
            owner,
            SessionRole::Worker {
                assignment: "a".into(),
            },
            route,
        )
        .await
        .unwrap();

    // Keep the output in command scratch and keep the first compiler diagnostic
    // line, preserving the real compiler exit code.
    let compile = [
        "/bin/sh",
        "-c",
        r#"diagnostic=$("$1" --crate-type=lib --emit=metadata --error-format=short "$2" -o "$TMPDIR/compile-repair.rmeta" 2>&1)
status=$?
printf '%s\n' "$diagnostic" | /usr/bin/sed -n '1p'
exit "$status""#,
        "sh",
        compiler,
        file,
    ];
    let prompt = call(
        "__fixture_pipelined_calls",
        json!({"sequential":true,"calls":[
            {"id":"broken","tool":"command_run","arguments":{"argv":compile,"request_key":"compile-broken"},
                "expect":{"/result/isError":false,"/result/structuredContent/settled":true,
                    "/result/structuredContent/complete":true,"/result/structuredContent/exit_code":1,
                    "/result/structuredContent/output":"compile_repair.rs:1:1: error: fixture compilation failure\n"}},
            {"id":"read","tool":"project_read","arguments":{"path":file,"line_numbers":false},
                "expect":{"/result/structuredContent/content":broken}},
            {"id":"repair","tool":"project_write","arguments":{"path":file,"content":corrected,
                "expected_sha256":format!("{:x}", Sha256::digest(broken))},
                "expect":{"/result/structuredContent/outcome":"written"}},
            {"id":"fixed","tool":"command_run","arguments":{"argv":compile,"request_key":"compile-fixed"},
                "expect":{"/result/isError":false,"/result/structuredContent/settled":true,
                    "/result/structuredContent/complete":true,"/result/structuredContent/exit_code":0}}
        ]}),
    );
    assert_eq!(worker.prompt(&prompt).await.unwrap().stop_reason, "end_turn");
    assert_eq!(std::fs::read_to_string(p.0.join(file)).unwrap(), corrected);
    store
        .read(|db| {
            assert_eq!(domain::task_tx(db, "t")?, (TaskState::Executing, 1));
            let assignment: (String, String, i64) = db.query_row(
                "SELECT assignment_ref,status,revision FROM runtime_nodes WHERE task_id='t'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )?;
            assert_eq!(assignment, ("a".to_owned(), "running".to_owned(), 1));
            Ok(())
        })
        .unwrap();
    worker.shutdown().await.unwrap();
    close(host).await;
}

async fn channel_source_project_and_commands() {
    use sha2::{Digest, Sha256};
    use std::os::unix::fs::PermissionsExt;
    let scratch = Project::new_temp("cw-src");
    let p = Project::new_at(&scratch.0, "source-command-project");
    // The verifier may grant writes only under its private TMPDIR.
    let outside = Project::new_at(&scratch.0, "cw-src-outside");
    outside
        .0
        .canonicalize()
        .unwrap_or_else(|err| panic!("cannot resolve fixture {}: {err}", outside.0.display()));
    std::fs::create_dir(p.0.join("src")).unwrap();
    std::fs::write(p.0.join("src/value"), "one\ntwo\n").unwrap();
    std::fs::write(p.0.join("src/large"), "x".repeat(70000)).unwrap();
    for args in [
        vec!["init", "-q"],
        vec!["add", "src/value"],
        vec![
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.invalid",
            "-c",
            "core.hooksPath=/dev/null",
            "commit",
            "-qm",
            "fixture",
        ],
    ] {
        assert!(std::process::Command::new("git")
            .args(args)
            .current_dir(&p.0)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .status()
            .unwrap()
            .success());
    }
    let h = p.host().await;
    let o = h
        .create("t".into(), "Tool parity fixture".into(), "owner".into())
        .await
        .unwrap();
    let s = p.store();
    let source = "r_111111111111";
    let source_dir = p.0.join(".cortex-dev/t");
    std::fs::create_dir_all(source_dir.join(".source_blocks")).unwrap();
    std::fs::set_permissions(&source_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    let huge = "line\n".repeat(2_100_000);
    assert!(huge.len() > 10 * 1024 * 1024);
    let huge_path = source_dir.join("r_222222222222.md");
    std::fs::write(&huge_path, &huge).unwrap();
    std::fs::set_permissions(&huge_path, std::fs::Permissions::from_mode(0o600)).unwrap();
    std::fs::write(p.0.join("src/huge"), &huge).unwrap();
    let body = "Owner text αβ";
    let hash = format!("{:x}", Sha256::digest(body.as_bytes()));
    let file = source_dir.join(format!("{source}.md"));
    std::fs::write(&file, body).unwrap();
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
    let image = b"\x89PNG\r\n\x1a\n";
    let image_file = source_dir.join(".source_blocks/image.bin");
    std::fs::write(&image_file, image).unwrap();
    std::fs::set_permissions(&image_file, std::fs::Permissions::from_mode(0o600)).unwrap();
    let steering_id = s.write(|db|{
        db.execute("INSERT INTO reports VALUES (?,'t','source',?,'fixture')",(source,format!("{source}.md")))?;
        db.execute("INSERT INTO editions(report_id,title,summary,author,updated_at,digest,size_bytes) VALUES (?,'Input','Input','user','fixture',?,?)",rusqlite::params![source,hash,body.len() as i64])?;
        db.execute("INSERT INTO source_revisions VALUES ('t',1,'client','message',?,'[]')",[source])?;
        db.execute("INSERT INTO source_blocks VALUES ('t',?,0,'image','image/png','fixture',NULL,?,8,'stored',NULL,'user_direct','image.bin',NULL,'fixture')",(source,format!("{:x}",Sha256::digest(image))))?;
        db.execute("INSERT INTO pending_questions VALUES ('pq_fixture','t',NULL,'fixture','Choose','[]','answered','Exact answer','text','fixture','fixture')",[])?;
        db.execute("INSERT INTO pending_questions VALUES ('pq_unknown','t',NULL,'runtime:missing:fixture','Choose','[]','answered','Legacy answer','elicitation','fixture','fixture')",[])?;
        db.execute("INSERT INTO task_events(task_id,event_type,payload_json,dedup_key,created_at,origin) VALUES ('t','progress',?,'question_answered:pq_unknown','fixture','runtime')",
            [json!({"session_id":"legacy-answer-session"}).to_string()])?;
        db.execute("INSERT INTO task_events(id,task_id,event_type,payload_json,dedup_key,created_at,origin) VALUES (777001,'t','user_message',?,'constraint:fixture','fixture','owner')",
            [json!({"text":"Owner constraint ξ"}).to_string()])?;
        db.execute("INSERT INTO task_events(id,task_id,event_type,payload_json,dedup_key,created_at,origin) VALUES (777002,'t','progress',?,'progress:fixture','fixture','runtime')",
            [json!({"text":"not a constraint"}).to_string()])?;
        db.execute("INSERT INTO reports VALUES ('r_222222222222','t','source','r_222222222222.md','fixture')",[])?;
        db.execute("INSERT INTO editions(report_id,title,summary,author,updated_at,digest,size_bytes) VALUES ('r_222222222222','Large','Large','user','fixture',?,?)",rusqlite::params![format!("{:x}",Sha256::digest(huge.as_bytes())),huge.len() as i64])?;
        db.execute("INSERT INTO source_revisions VALUES ('t',2,'client','large','r_222222222222','[]')",[])?;
        db.execute("INSERT INTO source_blocks VALUES ('t',?,1,'resource_link',NULL,'gone',?,NULL,NULL,'reference_only',NULL,'user_direct',NULL,NULL,'fixture')",
            (source,format!("file://{}",p.0.join("gone").display())))?;
        cortex_core::lifecycle::event_tx(db, "t", "USER_STEERING",
            json!({"text":"Steered owner constraint","request":"fixture-steering"}))
    }).unwrap();
    async fn check(
        d: &workspace_service::native_sessions::SessionDriver,
        n: &str,
        a: Value,
        e: Value,
    ) {
        let target = a["request_key"]
            .as_str()
            .or_else(|| a["path"].as_str())
            .unwrap_or("-");
        let prompt = format!(
            "call:{}",
            json!({"name":n,"arguments":a,"__fixture_expect":e})
        );
        tokio::time::timeout(Duration::from_secs(20), d.prompt(&prompt))
            .await
            .unwrap_or_else(|_| panic!("{n} fixture action {target}: no reply"))
            .unwrap_or_else(|e| panic!("{n} fixture action {target}: {e:?}"));
    }
    let d = h
        .dispatch("t".into(), o.clone(), SessionRole::Coordinator, p.route())
        .await
        .unwrap();
    check(
        &d,
        "list_sources",
        json!({"limit":1}),
        json!({"/result/structuredContent/entries/0/source_ref":format!("{source}:-1"),
        "/result/structuredContent/answered_questions/0/source_ref":"pq_fixture:answer"}),
    )
    .await;
    check(
        &d,
        "read_source",
        json!({"source_ref":format!("{source}:-1"),"offset":11,"limit":2}),
        json!({"/result/structuredContent/chunk":"α"}),
    )
    .await;
    check(
        &d,
        "read_source",
        json!({"source_ref":format!("{source}:0"),"offset":999,"limit":1}),
        json!({"/result/content/1/type":"image","/result/content/1/mimeType":"image/png"}),
    )
    .await;
    check(
        &d,
        "read_source",
        json!({"source_ref":"pq_fixture:answer"}),
        json!({"/result/structuredContent/chunk":"Exact answer"}),
    )
    .await;
    check(
        &d,
        "read_source",
        json!({"source_ref":"r_000000000000"}),
        json!({"/result/isError":true}),
    )
    .await;
    check(&d,"read_source",json!({"source_ref":"r_222222222222:-1","offset":huge.len()-5,"limit":5}),
        json!({"/result/structuredContent/chunk":"line\n","/result/structuredContent/total_size":huge.len(),"/result/structuredContent/next_offset":null})).await;
    check(&d,"read_source",json!({"source_ref":"pq_unknown:answer"}),
        json!({"/result/structuredContent/asked_by":"unknown","/result/structuredContent/session_id":"legacy-answer-session","/result/structuredContent/session_binding":"recorded"})).await;
    let answer = "Ответ 🧪";
    let (page_start, entry_200) = s.write(|db| {
        db.execute(
            "WITH RECURSIVE n(i) AS (SELECT 3 UNION ALL SELECT i+1 FROM n WHERE i<201)
             INSERT INTO pending_questions
             SELECT 'legacy:'||i,'t',NULL,'answer-fixture:'||i,'Question','[]','answered',?,'text','fixture','fixture'
             FROM n", [answer])?;
        let rowid = |id| db.query_row("SELECT rowid FROM pending_questions WHERE id=?", [id], |r| r.get::<_, i64>(0));
        db.execute(
            "WITH RECURSIVE n(i) AS (SELECT 777003 UNION ALL SELECT i+1 FROM n WHERE i<778503)
             INSERT INTO task_events(id,task_id,event_type,payload_json,dedup_key,created_at,origin)
             SELECT i,'t','user_message','{\"text\":\"newer constraint\"}','newer:'||i,'z','owner' FROM n",
            [])?;
        Ok((rowid("legacy:199")?, rowid("legacy:200")?))
    }).unwrap();
    check(
        &d,
        "list_sources",
        json!({"answered_after":page_start,"limit":1}),
        json!({"/result/structuredContent/answered_questions/0/question_id":"legacy:200",
            "/result/structuredContent/next_answered_after":entry_200}),
    )
    .await;
    check(
        &d,
        "list_sources",
        json!({"answered_after":entry_200,"limit":1}),
        json!({"/result/structuredContent/answered_questions/0/source_ref":"legacy:201:answer",
            "/result/structuredContent/next_answered_after":null}),
    )
    .await;
    d.prompt(&format!(
        "call:{}",
        json!({"name":"read_source","arguments":{
        "source_ref":"legacy:201:answer","limit":1},"__fixture_capture_reply":true})
    ))
    .await
    .unwrap();
    let captured: Value = serde_json::from_slice(
        &std::fs::read(p.0.join(".cortex-dev/fixture-tool-reply.json")).unwrap(),
    )
    .unwrap();
    let page = &captured["result"]["structuredContent"];
    assert!(page.get("answer_text").is_none());
    assert_eq!(page["encoding"], "base64");
    assert_eq!(page["chunk"], "0A==");
    assert_eq!(page["next_offset"], 1);
    assert_eq!(
        page["sha256"],
        format!("{:x}", Sha256::digest(answer.as_bytes()))
    );
    // The constraint index is ordered by event id and capped at eight entries.
    // Capture its actual first full page before reading an exact later event.
    d.prompt(&format!(
        "call:{}",
        json!({"name":"list_sources","arguments":{
        "constraint_after":"0","limit":8},"__fixture_capture_reply":true})
    ))
    .await
    .unwrap();
    let first_constraints: Value = serde_json::from_slice(
        &std::fs::read(p.0.join(".cortex-dev/fixture-tool-reply.json")).unwrap(),
    )
    .unwrap();
    let first_page = &first_constraints["result"]["structuredContent"];
    let entries = first_page["constraints"].as_array().unwrap();
    assert_eq!(entries.len(), 8);
    assert!(entries.iter().all(|entry| {
        let reference = entry["source_ref"].as_str().unwrap();
        let id = reference
            .strip_suffix(":constraint")
            .unwrap()
            .strip_prefix("steering:")
            .unwrap_or_else(|| reference.strip_suffix(":constraint").unwrap());
        id.parse::<i64>().unwrap() < 777020
    }));
    assert!(first_page["next_constraint_after"].is_string());
    check(
        &d,
        "list_sources",
        json!({"constraint_after":"777019:constraint","limit":1}),
        json!({"/result/structuredContent/constraints/0/source_ref":"777020:constraint"}),
    )
    .await;
    check(
        &d,
        "read_source",
        json!({"source_ref":"777020:constraint"}),
        json!({"/result/isError":false,"/result/structuredContent/chunk":"newer constraint",
            "/result/structuredContent/event_id":777020}),
    )
    .await;
    check(
        &d,
        "list_sources",
        json!({"constraint_after":"777000:constraint","limit":1}),
        json!({"/result/structuredContent/constraints/0/source_ref":"777001:constraint",
            "/result/structuredContent/next_constraint_after":"777001:constraint"}),
    )
    .await;
    check(
        &d,
        "list_sources",
        json!({"constraint_after":"777001:constraint","limit":1}),
        json!({"/result/structuredContent/constraints/0/source_ref":"777003:constraint"}),
    )
    .await;
    let steering_ref = format!("steering:{steering_id}:constraint");
    check(
        &d,
        "read_source",
        json!({"source_ref":steering_ref}),
        json!({"/result/isError":false,"/result/structuredContent/chunk":"Steered owner constraint",
            "/result/structuredContent/event_type":"owner_steering",
            "/result/structuredContent/trust_label":"user_direct"}),
    )
    .await;
    check(
        &d,
        "read_source",
        json!({"source_ref":"steering:777001:constraint"}),
        json!({"/result/isError":true,"/result/structuredContent/code":"unknown_source_ref"}),
    )
    .await;
    check(&d, "read_batch", json!({"calls":[
        {"id":"source-image","tool":"read_source","arguments":{"source_ref":format!("{source}:0")}},
        {"id":"constraint","tool":"read_source","arguments":{"source_ref":"777001:constraint"}}
    ]}), json!({"/result/isError":false,"/result/structuredContent/results/0/status":"deferred",
        "/result/structuredContent/results/0/result/mime":"image/png",
        "/result/structuredContent/results/1/result/chunk":"Owner constraint ξ"})).await;
    // A constraint dropped from a recovery capsule is read back in full by event id.
    check(&d,"read_source",json!({"source_ref":"777001:constraint"}),
        json!({"/result/structuredContent/chunk":"Owner constraint ξ","/result/structuredContent/trust_label":"user_direct"})).await;
    check(
        &d,
        "read_source",
        json!({"source_ref":"777001:constraint","offset":17,"limit":2}),
        json!({"/result/structuredContent/chunk":"ξ","/result/structuredContent/next_offset":null}),
    )
    .await;
    check(
        &d,
        "read_source",
        json!({"source_ref":"777002:constraint"}),
        json!({"/result/isError":true}),
    )
    .await;
    check(
        &d,
        "read_source",
        json!({"source_ref":"999:constraint"}),
        json!({"/result/isError":true}),
    )
    .await;
    check(&d,"read_source",json!({"source_ref":format!("{source}:1")}),
        json!({"/result/structuredContent/availability":"reference_only","/result/structuredContent/chunk":""})).await;
    s.read(|db| {
        assert_eq!(
            db.query_row(
                "SELECT count(*) FROM source_block_reads WHERE availability='inaccessible'",
                [],
                |r| r.get::<_, i64>(0)
            )?,
            1
        );
        assert_eq!(
            db.query_row(
                "SELECT availability FROM source_blocks WHERE block_index=1",
                [],
                |r| r.get::<_, String>(0)
            )?,
            "reference_only"
        );
        Ok(())
    })
    .unwrap();
    check(&d,"project_read",json!({"path":"src/huge","offset":2_100_000,"limit":1,"line_numbers":false}),
        json!({"/result/structuredContent/content":"line\n","/result/structuredContent/total_lines":2_100_000})).await;
    check(
        &d,
        "project_read",
        json!({"path":"src/value","limit":1}),
        json!({"/result/structuredContent/read_coverage_complete":false}),
    )
    .await;
    check(
        &d,
        "project_read",
        json!({"path":".cortex-dev/cortex.sqlite3"}),
        json!({"/result/isError":true}),
    )
    .await;
    // Oversized catalogues are retained whole, not clipped or silently omitted.
    s.write(|db| { for index in 0..80 {
        db.execute("INSERT INTO source_blocks VALUES ('t','r_222222222222',?,'resource_link',NULL,?,NULL,NULL,NULL,'reference_only',NULL,'user_direct',NULL,NULL,'fixture')",
            (index,"descriptor".repeat(100)))?;
    } Ok(()) }).unwrap();
    check(&d,"list_sources",json!({"after":1,"limit":1}),json!({"/result/structuredContent/deferred":true,"/result/structuredContent/complete":false})).await;
    let deferred:String=s.read(|db|Ok(db.query_row("SELECT id FROM large_outputs WHERE source_kind='tool_result' ORDER BY rowid DESC LIMIT 1",[],|r|r.get(0))?)).unwrap();
    check(&d,"read_large_output",json!({"large_output_id":deferred,"limit":100}),json!({"/result/structuredContent/encoding":"utf-8","/result/structuredContent/integrity_verified":true})).await;
    // A real retained legacy-format row uses its own directory/status/byte contract.
    std::fs::create_dir(source_dir.join("large_outputs")).unwrap();
    std::fs::set_permissions(
        source_dir.join("large_outputs"),
        std::fs::Permissions::from_mode(0o700),
    )
    .unwrap();
    let legacy = source_dir.join("large_outputs/lo_fixture.bin");
    std::fs::write(&legacy, [255u8, 0]).unwrap();
    std::fs::set_permissions(&legacy, std::fs::Permissions::from_mode(0o600)).unwrap();
    s.write(|db| {db.execute("INSERT INTO large_outputs VALUES ('lo_fixture','t','coordinator','terminal','legacy-ref','lo_fixture.bin',2,0,7,NULL,NULL,'fixture')",[])?;Ok(())}).unwrap();
    d.shutdown().await.unwrap();
    let replacement = h
        .dispatch("t".into(), o.clone(), SessionRole::Coordinator, p.route())
        .await
        .unwrap();
    check(
        &replacement,
        "read_large_output",
        json!({"large_output_id":deferred,"limit":10}),
        json!({"/result/structuredContent/integrity_verified":true}),
    )
    .await;
    check(&replacement,"read_large_output",json!({"large_output_id":"lo_fixture"}),json!({"/result/structuredContent/encoding":"base64","/result/structuredContent/chunk":"/wA=","/result/structuredContent/exit_status/exit_code":7,"/result/structuredContent/integrity_verified":false})).await;
    replacement.shutdown().await.unwrap();
    s.write(|db|{
        db.execute("UPDATE runtime_tasks SET state='EXECUTING',revision=1 WHERE task_id='t'",[])?;
        db.execute("INSERT INTO runtime_nodes VALUES ('t',1,'n','worker-backend-dev','Work','[]','[\"src\",\".gitignore\"]','execution','running','a',NULL)",[])?;
        cortex_core::access::switch_tx(db,"t","development","fixture-development","acp_set_mode")
    }).unwrap();
    let mut route = p.legacy_route();
    // Unlike the old fake route, credentials must not alias the entire task tree.
    let account = p.0.join("fixture-account");
    std::fs::create_dir(&account).unwrap();
    route.launch.credential_directory = account;
    route.deadline = Duration::from_secs(5);
    let w = h
        .dispatch(
            "t".into(),
            o.clone(),
            SessionRole::Worker {
                assignment: "a".into(),
            },
            route,
        )
        .await
        .unwrap();
    let hash = format!("{:x}", Sha256::digest(b"one\ntwo\n"));
    // Knowing the exact digest is not authority to replace unread bytes.
    check(
        &w,
        "project_write",
        json!({"path":"src/value","content":"bad","expected_sha256":hash}),
        json!({"/result/structuredContent/error":"gateway_complete_read_required",
            "/result/structuredContent/write_state":"rejected"}),
    )
    .await;
    // Creation needs the absent precondition, not a text-read ledger entry.
    check(
        &w,
        "project_write",
        json!({"path":"fresh/parents/file","content":"created","expected_sha256":hash}),
        json!({"/result/structuredContent/error":"gateway_write_conflict"}),
    )
    .await;
    assert!(!p.0.join("fresh").exists());
    check(
        &w,
        "project_write",
        json!({"path":"fresh/parents/file","content":"created","expected_sha256":"absent"}),
        json!({"/result/structuredContent/outcome":"written"}),
    )
    .await;
    // An owner `deny-write:` recorded while this worker runs refuses its next write
    // to that path at once, in the normalized form the message parser stores.
    s.write(|db| {
        let denied = cortex_core::lifecycle::steering::parse_denials("Stop there. deny-write: ./fresh//denied")?;
        cortex_core::lifecycle::event_tx(db, "t", "USER_STEERING",
            json!({"text":"Stop there. deny-write: ./fresh//denied","request":"deny","deny_write":denied,"delivery":"restart"}))?;
        Ok(())
    })
    .unwrap();
    check(
        &w,
        "project_write",
        json!({"path":"fresh/denied/file","content":"denied","expected_sha256":"absent"}),
        json!({"/result/isError":true}),
    )
    .await;
    assert!(
        !p.0.join("fresh/denied").exists(),
        "a write to a denied path happened"
    );
    check(
        &w,
        "project_write",
        json!({"path":"fresh/parents/file","content":"bad","expected_sha256":"absent"}),
        json!({"/result/structuredContent/error":"gateway_write_conflict"}),
    )
    .await;
    std::fs::write(p.0.join("fresh/parents/file"), "external").unwrap();
    check(&w,"project_write",
        json!({"path":"fresh/parents/file","content":"bad","expected_sha256":format!("{:x}",Sha256::digest(b"external"))}),
        json!({"/result/structuredContent/error":"gateway_stale_read","/result/structuredContent/write_state":"rejected"})).await;
    assert_eq!(
        std::fs::read_to_string(p.0.join("fresh/parents/file")).unwrap(),
        "external"
    );
    check(
        &w,
        "project_read",
        json!({"path":"src/value","limit":1}),
        json!({"/result/structuredContent/read_coverage_complete":false}),
    )
    .await;
    check(
        &w,
        "project_write",
        json!({"path":"src/value","content":"bad","expected_sha256":hash,"request_key":"partial-write"}),
        json!({"/result/structuredContent/error":"gateway_complete_read_required","/result/structuredContent/write_state":"rejected"}),
    )
    .await;
    check(
        &w,
        "project_edit",
        json!({"path":"src/value","edits":[{"old_string":"absent text","new_string":"ONE"}]}),
        json!({"/result/structuredContent/code":"gateway_edit_not_found","/result/structuredContent/current_read/sha256":hash,"/result/structuredContent/field":"edits[0].old_string"}),
    )
    .await;
    check(&w,"project_edit",json!({"path":"src/value","edits":[{"old_string":"one","new_string":"ONE"}],"request_key":"edit"}),json!({"/result/structuredContent/outcome":"written"})).await;
    std::fs::write(p.0.join("src/value"), "later").unwrap();
    check(&w,"project_edit",json!({"path":"src/value","edits":[{"old_string":"one","new_string":"ONE"}],"request_key":"edit"}),json!({"/result/structuredContent/outcome":"written"})).await;
    assert_eq!(
        std::fs::read_to_string(p.0.join("src/value")).unwrap(),
        "later"
    );
    // A changed file may still be edited without a fresh read, but a removed
    // anchor must be refused and accompanied by verbatim current text.
    check(
        &w,
        "project_edit",
        json!({"path":"src/value","edits":[{"old_string":"ONE","new_string":"stale"}]}),
        json!({"/result/isError":true,"/result/structuredContent/code":"gateway_edit_not_found",
            "/result/structuredContent/field":"edits[0].old_string",
            "/result/structuredContent/current_read/content":"later"}),
    )
    .await;
    assert_eq!(
        std::fs::read_to_string(p.0.join("src/value")).unwrap(),
        "later"
    );
    check(
        &w,
        "project_edit",
        json!({"path":"src/value","edits":[{"old_string":"later","new_string":"stale"}]}),
        json!({"/result/structuredContent/outcome":"written"}),
    )
    .await;
    assert_eq!(
        std::fs::read_to_string(p.0.join("src/value")).unwrap(),
        "stale"
    );
    std::fs::write(p.0.join("src/value"), "later").unwrap();
    check(
        &w,
        "project_read",
        json!({"path":"nested/new"}),
        json!({"/result/structuredContent/sha256":"absent"}),
    )
    .await;
    let create = json!({"path":"nested/new","content":"created","expected_sha256":"absent"});
    check(
        &w,
        "project_write",
        create.clone(),
        json!({"/result/structuredContent/outcome":"written"}),
    )
    .await;
    check(
        &w,
        "project_write",
        create,
        json!({"/result/structuredContent/outcome":"written"}),
    )
    .await;
    check(
        &w,
        "project_read",
        json!({"path":"src/value"}),
        json!({"/result/structuredContent/read_coverage_complete":true}),
    )
    .await;
    // The failed explicit key retains its structured rejection even after a read.
    // A fresh keyless proposal can use the current complete read.
    check(&w,"project_write",json!({"path":"src/value","content":"bad","expected_sha256":hash,"request_key":"partial-write"}),
        json!({"/result/structuredContent/error":"gateway_complete_read_required","/result/structuredContent/write_state":"rejected"})).await;
    check(&w,"project_write",json!({"path":"src/value","content":"written","expected_sha256":format!("{:x}",Sha256::digest(b"later"))}),json!({"/result/structuredContent/outcome":"written"})).await;
    check(
        &w,
        "project_git",
        json!({"kind":"status","request_key":"git-status"}),
        json!({"/result/structuredContent/exit_code":0}),
    )
    .await;
    check(
        &w,
        "project_git",
        json!({"kind":"diff","request_key":"git-diff"}),
        json!({"/result/structuredContent/exit_code":0}),
    )
    .await;
    let diff=s.read(|db|Ok(db.query_row("SELECT json_extract(result_json,'$.output') FROM runtime_requests WHERE request_key='git-diff'",[],|r|r.get::<_,String>(0))?)).unwrap();
    assert!(diff.contains("-one") && diff.contains("+written"));
    // History reads need no host command: every kind runs for any worker on any engine.
    for (kind, extra, expected) in [
        ("log", json!({"max_count":5}), "fixture"),
        ("show", json!({"rev":"HEAD","path":"src/value"}), "+one"),
        ("cat_file", json!({"rev":"HEAD","path":"src/value"}), "one"),
        ("ls_files", json!({"path":"src"}), "src/value"),
        ("blame", json!({"path":"src/value","rev":"HEAD"}), "one"),
    ] {
        let key = format!("git-history-{kind}");
        let mut a = json!({"kind":kind,"request_key":key});
        a.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        check(
            &w,
            "project_git",
            a,
            json!({"/result/structuredContent/exit_code":0}),
        )
        .await;
        let output=s.read(|db|Ok(db.query_row("SELECT json_extract(result_json,'$.output') FROM runtime_requests WHERE request_key=?",[&key],|r|r.get::<_,String>(0))?)).unwrap();
        assert!(output.contains(expected), "{kind}: {output}");
    }
    for bad in [
        json!({"kind":"log","rev":"--output=/tmp/x","request_key":"git-bad-rev"}),
        json!({"kind":"show","path":"../x","request_key":"git-bad-path"}),
        json!({"kind":"cat_file","request_key":"git-cat-missing"}),
    ] {
        check(&w, "project_git", bad, json!({"/result/isError":true})).await;
    }

    use rusqlite::OptionalExtension as _;
    // A branch held by a linked worktree: Cortex's own copy is released by the runtime,
    // a checkout it did not create is reported and left alone.
    {
        let git = |dir: &std::path::Path, args: &[&str]| {
            let out = std::process::Command::new("/usr/bin/git")
                .args(["-c", "user.name=T", "-c", "user.email=t@example.invalid"])
                .args(args)
                .current_dir(dir)
                .output()
                .unwrap();
            assert!(out.status.success(), "{args:?}");
            String::from_utf8_lossy(&out.stdout).trim().to_owned()
        };
        let holder = p.0.with_file_name(format!(
            "{}-release-holder",
            p.0.file_name().unwrap().to_string_lossy()
        ));
        let before = git(&p.0, &["rev-parse", "--abbrev-ref", "HEAD"]);
        git(&p.0, &["branch", "relstage"]);
        git(
            &p.0,
            &[
                "worktree",
                "add",
                "-q",
                holder.to_str().unwrap(),
                "relstage",
            ],
        );
        std::fs::write(holder.join("work.txt"), "unsaved").unwrap();
        check(
            &w,
            "project_git",
            json!({"kind":"release_branch","rev":"relstage","request_key":"rel-foreign"}),
            json!({"/result/structuredContent/status":"foreign_worktree"}),
        )
        .await;
        assert_eq!(
            git(&holder, &["rev-parse", "--abbrev-ref", "HEAD"]),
            "relstage"
        );
        let saved: Option<String> = s
            .read(|db| {
                Ok(db
                    .query_row(
                        "SELECT workspace_root FROM task_workspaces WHERE task_id='t'",
                        [],
                        |r| r.get(0),
                    )
                    .optional()?)
            })
            .unwrap();
        let holder_text = holder.to_string_lossy().into_owned();
        s.write(|db| {
            db.execute(
                "INSERT OR REPLACE INTO task_workspaces VALUES ('t',?,'2026-01-01T00:00:00Z')",
                [&holder_text],
            )?;
            Ok(())
        })
        .unwrap();
        check(
            &w,
            "project_git",
            json!({"kind":"release_branch","rev":"relstage","request_key":"rel-own"}),
            json!({"/result/structuredContent/status":"released"}),
        )
        .await;
        assert_eq!(git(&holder, &["rev-parse", "--abbrev-ref", "HEAD"]), "HEAD");
        assert_eq!(
            std::fs::read_to_string(holder.join("work.txt")).unwrap(),
            "unsaved"
        );
        let events: i64 = s.read(|db| Ok(db.query_row("SELECT count(*) FROM runtime_events WHERE task_id='t' AND type='NATIVE_BRANCH_RELEASED' AND json_extract(payload_json,'$.branch')='relstage' AND json_extract(payload_json,'$.worktree')=?",[&holder_text],|r|r.get(0))?)).unwrap();
        assert_eq!(events, 1);
        // The project folder now switches, keeping an untracked file.
        std::fs::write(p.0.join("mount-data.zip"), "zip").unwrap();
        git(&p.0, &["switch", "-q", "relstage"]);
        assert_eq!(
            std::fs::read_to_string(p.0.join("mount-data.zip")).unwrap(),
            "zip"
        );
        git(&p.0, &["switch", "-q", &before]);
        std::fs::remove_file(p.0.join("mount-data.zip")).unwrap();
        // Replaying the request returns the recorded answer, not a second release.
        check(
            &w,
            "project_git",
            json!({"kind":"release_branch","rev":"relstage","request_key":"rel-own"}),
            json!({"/result/structuredContent/status":"released"}),
        )
        .await;
        s.write(move |db| {
            match saved {
                Some(root) => db.execute(
                    "UPDATE task_workspaces SET workspace_root=? WHERE task_id='t'",
                    [&root],
                )?,
                None => db.execute("DELETE FROM task_workspaces WHERE task_id='t'", [])?,
            };
            Ok(())
        })
        .unwrap();
        std::fs::remove_dir_all(&holder).unwrap();
        git(&p.0, &["worktree", "prune"]);
        git(&p.0, &["branch", "-D", "relstage"]);
    }

    // This filter exists only through an include. The required but inert
    // false command would fail a worktree comparison if Git activated it.
    std::fs::write(p.0.join(".gitattributes"), "src/value filter=synthetic\n").unwrap();
    std::fs::write(
        p.0.join(".git/filter-fixture.conf"),
        "[filter \"synthetic\"]\n\tclean = /usr/bin/false\n\trequired = true\n",
    )
    .unwrap();
    use std::io::Write as _;
    writeln!(
        std::fs::OpenOptions::new()
            .append(true)
            .open(p.0.join(".git/config"))
            .unwrap(),
        "[include]\n\tpath = filter-fixture.conf"
    )
    .unwrap();
    // Verify the include is effective in the fixture without running the
    // filter itself. The gateway disables the resolved filter drivers.
    let included = std::process::Command::new("/usr/bin/git")
        .args([
            "config",
            "--local",
            "--includes",
            "--get",
            "filter.synthetic.required",
        ])
        .current_dir(&p.0)
        .env_clear()
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .output()
        .unwrap();
    assert!(included.status.success(), "fixture include was not loaded");
    assert_eq!(included.stdout, b"true\n");
    for (kind, expected) in [("status", " M src/value"), ("diff", "+written")] {
        let key = format!("git-{kind}-included-filter");
        check(
            &w,
            "project_git",
            json!({"kind":kind,"request_key":key}),
            json!({"/result/structuredContent/exit_code":0}),
        )
        .await;
        let output = s
            .read(|db| {
                Ok(db.query_row(
            "SELECT json_extract(result_json,'$.output') FROM runtime_requests WHERE request_key=?",
            [&key],
            |r| r.get::<_,String>(0),
        )?)
            })
            .unwrap();
        assert!(output.contains(expected), "{kind}: {output}");
    }
    std::fs::write(p.0.join("src/paged"), "a\nb\n").unwrap();
    check(
        &w,
        "project_read",
        json!({"path":"src/paged","limit":1}),
        json!({"/result/structuredContent/read_coverage_complete":false,
            "/result/structuredContent/next_offset":2,"/result/structuredContent/next_column":null}),
    )
    .await;
    check(
        &w,
        "project_read",
        json!({"path":"src/paged","offset":2,"column":null,"limit":1}),
        json!({"/result/structuredContent/read_coverage_complete":true}),
    )
    .await;
    check(&w,"project_write",json!({"path":"src/paged","content":"combined","expected_sha256":format!("{:x}",Sha256::digest(b"a\nb\n"))}),json!({"/result/structuredContent/outcome":"written"})).await;
    check(
        &w,
        "project_read",
        json!({"path":"src/overlap"}),
        json!({"/result/structuredContent/exists":false}),
    )
    .await;
    check(
        &w,
        "project_write",
        json!({"path":"src/overlap","content":"aaa","expected_sha256":"absent"}),
        json!({"/result/structuredContent/byte_count":3}),
    )
    .await;
    check(
        &w,
        "project_edit",
        json!({"path":"src/overlap","edits":[{"old_string":"aa","new_string":"b"}]}),
        json!({"/result/isError":true,"/result/structuredContent/code":"gateway_edit_not_unique","/result/structuredContent/field":"edits[0].old_string"}),
    )
    .await;
    // Ordered replacements are atomic, including when a later anchor is absent.
    check(
        &w,
        "project_edit",
        json!({"path":"src/overlap","edits":[
        {"old_string":"aaa","new_string":"first"},{"old_string":"missing","new_string":"second"}]}),
        json!({"/result/isError":true,"/result/structuredContent/code":"gateway_edit_not_found","/result/structuredContent/field":"edits[1].old_string"}),
    )
    .await;
    assert_eq!(
        std::fs::read_to_string(p.0.join("src/overlap")).unwrap(),
        "aaa"
    );
    check(&w,"project_edit",json!({"path":"src/overlap","edits":[{"old_string":"aaa","new_string":"b"}]}),
        json!({"/result/structuredContent/edits_applied":1,"/result/structuredContent/byte_count":1})).await;
    check(
        &w,
        "project_edit",
        json!({"path":"src/overlap","edits":[{"old_string":"b","new_string":"b"}]}),
        json!({"/result/isError":false,"/result/structuredContent/outcome":"unchanged"}),
    )
    .await;
    check(
        &w,
        "project_edit",
        json!({"path":"src/overlap","edits":[{"old_string":"b","new_string":"ééé"}]}),
        json!({"/result/structuredContent/outcome":"written"}),
    )
    .await;
    check(
        &w,
        "project_edit",
        json!({"path":"src/overlap","edits":[{"old_string":"éé","new_string":"x"}]}),
        json!({"/result/isError":true,"/result/structuredContent/code":"gateway_edit_not_unique","/result/structuredContent/field":"edits[0].old_string"}),
    )
    .await;
    check(&w,"project_edit",json!({"path":"src/overlap","edits":[{"old_string":"éé","new_string":"x","replace_all":true}]}),
        json!({"/result/structuredContent/outcome":"written"})).await;
    assert_eq!(
        std::fs::read_to_string(p.0.join("src/overlap")).unwrap(),
        "xé"
    );
    let ignore_hash = std::fs::read(p.0.join(".gitignore"))
        .map(|b| format!("{:x}", Sha256::digest(b)))
        .unwrap_or("absent".into());
    check(
        &w,
        "project_read",
        json!({"path":".gitignore"}),
        json!({"/result/isError":false}),
    )
    .await;
    check(&w,"project_write",json!({"path":".gitignore","content":"fixture\n","expected_sha256":ignore_hash}),
        json!({"/result/structuredContent/read_coverage_complete":false,"/result/structuredContent/full_content_sha256":null})).await;
    assert!(std::fs::read_to_string(p.0.join(".gitignore"))
        .unwrap()
        .contains("/.cortex-dev/"));
    // Lose only the receipt commit after an actual replacement. An exact retry
    // reconciles the committed intent's hashes, not the edit expression again.
    s.write(|db|{db.execute_batch("CREATE TRIGGER lose_file_ack BEFORE UPDATE ON runtime_requests
        WHEN OLD.operation='project_edit' AND OLD.request_key='lost-ack' AND json_extract(NEW.result_json,'$.complete')=1
        BEGIN SELECT RAISE(ABORT,'fixture lost file acknowledgement'); END;")?;Ok(())}).unwrap();
    let interrupted = json!({"path":"src/paged","edits":[{"old_string":"combined","new_string":"combined-once"}],"request_key":"lost-ack"});
    check(
        &w,
        "project_edit",
        interrupted.clone(),
        json!({"/result/isError":true}),
    )
    .await;
    assert_eq!(
        std::fs::read_to_string(p.0.join("src/paged")).unwrap(),
        "combined-once"
    );
    s.write(|db| {
        db.execute_batch("DROP TRIGGER lose_file_ack")?;
        Ok(())
    })
    .unwrap();
    check(
        &w,
        "project_edit",
        interrupted.clone(),
        json!({"/result/structuredContent/outcome":"written"}),
    )
    .await;
    check(
        &w,
        "project_edit",
        interrupted,
        json!({"/result/structuredContent/outcome":"written"}),
    )
    .await;
    assert_eq!(
        std::fs::read_to_string(p.0.join("src/paged")).unwrap(),
        "combined-once"
    );
    s.read(|db|{
        assert_eq!(db.query_row("SELECT count(*) FROM runtime_events WHERE type='NATIVE_PROJECT_RECONCILED' AND json_extract(payload_json,'$.request_key')='lost-ack'",[],|r|r.get::<_,i64>(0))?,1);
        Ok(())
    }).unwrap();
    check(&w,"project_read",json!({"path":"src/large"}),json!({"/result/structuredContent/truncated_lines/0":1,"/result/structuredContent/read_coverage_complete":false})).await;
    let large = std::fs::read(p.0.join("src/large")).unwrap();
    check(&w,"project_write",
        json!({"path":"src/large","content":"shrunk","expected_sha256":format!("{:x}",Sha256::digest(&large))}),
        json!({"/result/structuredContent/error":"gateway_complete_read_required",
            "/result/structuredContent/field":"path","/result/structuredContent/write_state":"rejected"})).await;
    assert_eq!(std::fs::read(p.0.join("src/large")).unwrap(), large);
    std::os::unix::fs::symlink(p.0.join("src/value"), p.0.join("alias")).unwrap();
    check(
        &w,
        "project_read",
        json!({"path":"alias"}),
        json!({"/result/isError":true}),
    )
    .await;
    // The alias-refusal scenario is complete; revision observation deliberately
    // rejects unresolved aliases, so remove only this disposable fixture link.
    std::fs::remove_file(p.0.join("alias")).unwrap();
    check(
        &w,
        "access_request",
        json!({"paths":["extra"],"reason":"Fixture reservation","request_key":"extra"}),
        json!({"/result/isError":false}),
    )
    .await;
    if workspace_service::native_command_supervisor::observe_command_view(&p.0, "development")
        .is_ok()
    {
        // Hold a real process until the same channel has read a file, replayed
        // its key and polled the command. A blocking MCP handler cannot pass.
        check(&w, "command_run",
            json!({"argv":["/bin/sh","-c","kill -TERM $$"],"request_key":"contained-signal"}),
            json!({"/result/isError":false,"/result/structuredContent/settled":true,
                "/result/structuredContent/complete":false,"/result/structuredContent/failure":"process_signalled",
                "/result/structuredContent/signal":15})).await;
        let args = json!({"argv":["/bin/sh","-c","while [ ! -f release-command ]; do sleep 0.1; done"],"timeout_seconds":20,"request_key":"background"});
        let pending = json!({"/result/structuredContent/state":"running","/result/structuredContent/settled":false});
        check(&w, "command_run", args.clone(), pending.clone()).await;
        let reference: String = s.read(|db| Ok(db.query_row("SELECT json_extract(result_json,'$.tool_call_ref') FROM runtime_requests WHERE request_key='background'",[],|r|r.get(0))?)).unwrap();
        check(&w, "command_run", args, pending.clone()).await;
        check(
            &w,
            "command_status",
            json!({"tool_call_ref":reference}),
            pending,
        )
        .await;
        check(
            &w,
            "project_read",
            json!({"path":"src/value"}),
            json!({"/result/isError":false}),
        )
        .await;
        std::fs::write(p.0.join("release-command"), "ready").unwrap();
        tokio::time::timeout(Duration::from_secs(8),async {
            loop {
                if s.read(|db| Ok(db.query_row("SELECT json_extract(result_json,'$.settled') IS 1 FROM runtime_requests WHERE request_key='background'",[],|r|r.get::<_,bool>(0))?)).unwrap() { break; }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }).await.unwrap();
        check(&w,"command_status",json!({"tool_call_ref":reference}),json!({"/result/structuredContent/exit_code":0,"/result/structuredContent/settled":true})).await;
        check(
            &w,
            "command_run",
            json!({"argv":["/bin/true"],"cwd":p.0.join("absent-cwd"),"request_key":"missing-cwd"}),
            json!({"/result/structuredContent/code":"invalid_cwd"}),
        )
        .await;
        // A writing role's declared reservation does not restrict project writes.
        check(&w,"command_run",json!({"argv":["/usr/bin/touch","new-unreserved"],"request_key":"unreserved"}),
            json!({"/result/structuredContent/exit_code":0,"/result/structuredContent/profile":"development"})).await;
        assert!(p.0.join("new-unreserved").exists());
        // The command's finish record attributes the file it created to the task,
        // so its review requires it like a gateway write.
        let record: Value = serde_json::from_str(&s.read(|db| Ok(db.query_row(
            "SELECT json_extract(e.payload_json,'$.receipt.observation') FROM runtime_events e JOIN runtime_requests r
             ON json_extract(r.result_json,'$.tool_call_ref')=json_extract(e.payload_json,'$.receipt.tool_call_ref')
             WHERE e.type='NATIVE_COMMAND_FINISHED' AND r.request_key='unreserved'",[],|r|r.get::<_,String>(0))?)).unwrap()).unwrap();
        assert_eq!(record["changed_paths_complete"], true, "{record}");
        assert!(
            record["changed_paths"]
                .as_array()
                .unwrap()
                .contains(&json!("new-unreserved")),
            "{record}"
        );
        // Development can always write its own command scratch, even when
        // the parent process's TMPDIR is not under a shared temp root.
        check(
            &w,
            "command_run",
            json!({"argv":["/bin/sh","-c","touch \"$TMPDIR/command-effect\" && test -f \"$TMPDIR/command-effect\""],"request_key":"command-scratch-effect"}),
            json!({"/result/structuredContent/exit_code":0,"/result/structuredContent/profile":"development"}),
        )
        .await;
        // Outside both the checkout and the command scratch the sandboxed
        // Development profile grants no write: the system temp directories are
        // never granted (orchestration keeps its scratch inside the project), so
        // the sibling fixture is refused wherever the harness placed it.
        let host_effect = outside.0.join("host-effect");
        check(
            &w,
            "command_run",
            json!({"argv":["/usr/bin/touch",host_effect],"request_key":"host-effect"}),
            json!({"/result/structuredContent/exit_code":1,"/result/structuredContent/profile":"development"}),
        )
        .await;
        assert!(
            !host_effect.exists(),
            "unexpected Development write at {}",
            host_effect.display()
        );
        std::fs::write(p.0.join("src/denied"), "owner-protected").unwrap();
        s.write(|db| {
            cortex_core::access::switch_tx(db, "t", "guarded", "fixture-guarded", "acp_set_mode")
        })
        .unwrap();
        check(&w,"command_run",json!({"argv":["/usr/bin/touch","guarded-unreserved"],"request_key":"guarded-write"}),json!({"/result/structuredContent/exit_code":0,"/result/structuredContent/profile":"guarded"})).await;
        check(&w,"command_run",json!({"argv":["/usr/bin/touch",outside.0.join("guarded-effect")],"request_key":"guarded-host"}),json!({"/result/structuredContent/exit_code":1})).await;
        assert!(!outside.0.join("guarded-effect").exists());
        check(
            &w,
            "command_run",
            json!({"argv":["/bin/pwd"],"cwd":outside.0,"request_key":"guarded-cwd"}),
            json!({"/error/code":-32001}),
        )
        .await;
        s.write(|db| {
            cortex_core::access::switch_tx(db, "t", "auto", "fixture-auto", "acp_set_mode")
        })
        .unwrap();
        check(&w,"command_run",json!({"argv":["/usr/bin/touch",outside.0.join("auto-effect")],"request_key":"auto-effect"}),json!({"/result/structuredContent/exit_code":0,"/result/structuredContent/profile":"outside_confirmed"})).await;
        assert!(outside.0.join("auto-effect").exists());
        check(&w,"command_run",json!({"argv":["/bin/pwd"],"cwd":"/","request_key":"outside-cwd"}),
            json!({"/result/structuredContent/exit_code":0,"/result/structuredContent/output":"/\n"})).await;
        // A timeout belongs only to its own host command. The first command is
        // still running and can finish normally; neither wait relaunches it.
        check(&w, "command_run",
            json!({"argv":["/bin/sh","-c","while [ ! -f release-parallel ]; do sleep 0.05; done"],"request_key":"parallel-live","allow_wait":true,"timeout_seconds":20}),
            json!({"/result/isError":false,"/result/structuredContent/state":"running"})).await;
        check(&w, "command_run",
            json!({"argv":["/bin/sleep","10"],"request_key":"parallel-timeout","timeout_seconds":1}),
            json!({"/result/isError":false,"/result/structuredContent/settled":true,
                "/result/structuredContent/complete":false,"/result/structuredContent/failure":"timeout"})).await;
        let command = |key: &str| {
            s.read(|db| {
                let raw: String = db.query_row(
                "SELECT coalesce(json_extract(result_json,'$.reply.structuredContent'),result_json)
                 FROM runtime_requests WHERE request_key=? AND operation='outside_command'",
                [format!("{key}.host")], |row| row.get(0))?;
                Ok(serde_json::from_str::<Value>(&raw)?)
            })
            .unwrap()
        };
        let pending: Value = s.read(|db| {
            let raw: String = db.query_row(
                "SELECT result_json FROM runtime_requests WHERE request_key='parallel-live.host' AND operation='outside_command'",
                [], |row| row.get(0),
            )?;
            Ok(serde_json::from_str(&raw)?)
        }).unwrap();
        assert_eq!(pending["complete"], false);
        assert_eq!(pending["wait_supported"], true);
        assert!(pending["tool_call_ref"].is_string());
        assert_ne!(pending["settled"], true);
        // The same request repeated while its host command is still observed is an
        // engine redelivery of one admitted effect: it answers the tracked running
        // reference of that single launch, never `outside_outcome_unknown`.
        check(&w, "command_run",
            json!({"argv":["/bin/sh","-c","while [ ! -f release-parallel ]; do sleep 0.05; done"],"request_key":"parallel-live","allow_wait":true,"timeout_seconds":20}),
            json!({"/result/isError":false,"/result/structuredContent/state":"running",
                "/result/structuredContent/tool_call_ref":pending["tool_call_ref"],
                "/result/structuredContent/wait_supported":true})).await;
        let timed = command("parallel-timeout");
        assert!(timed["tool_call_ref"].is_string());
        check(&w, "command_run",
            json!({"argv":["/bin/sh","-c","kill -TERM $$"],"request_key":"parallel-signal"}),
            json!({"/result/isError":false,"/result/structuredContent/settled":true,
                "/result/structuredContent/complete":false,"/result/structuredContent/failure":"process_signalled",
                "/result/structuredContent/signal":15})).await;
        check(
            &w,
            "command_run",
            json!({"argv":["/bin/sh","-c","exit 7"],"request_key":"parallel-nonzero"}),
            json!({"/result/isError":false,"/result/structuredContent/complete":true,
                "/result/structuredContent/exit_code":7}),
        )
        .await;
        check(&w, "command_wait",
            json!({"tool_call_ref":command("parallel-signal")["tool_call_ref"],"request_key":"wait-parallel-signal"}),
            json!({"/result/isError":false,"/result/structuredContent/state":"incomplete",
                "/result/structuredContent/failure":"process_signalled","/result/structuredContent/signal":15})).await;
        check(&w, "command_wait",
            json!({"tool_call_ref":command("parallel-nonzero")["tool_call_ref"],"request_key":"wait-parallel-nonzero"}),
            json!({"/result/isError":false,"/result/structuredContent/state":"exited",
                "/result/structuredContent/exit_code":7})).await;
        assert_ne!(command("parallel-live")["settled"], true);
        check(
            &w,
            "command_wait",
            json!({"tool_call_ref":timed["tool_call_ref"],"request_key":"wait-parallel-timeout"}),
            json!({"/result/isError":false,"/result/structuredContent/state":"incomplete",
                "/result/structuredContent/failure":"timeout"}),
        )
        .await;
        std::fs::write(p.0.join("release-parallel"), "ready").unwrap();
        tokio::time::timeout(Duration::from_secs(8), async {
            while command("parallel-live")["settled"] != true {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .unwrap();
        let finished = command("parallel-live");
        check(
            &w,
            "command_wait",
            json!({"tool_call_ref":finished["tool_call_ref"],"request_key":"wait-parallel-live"}),
            json!({"/result/isError":false,"/result/structuredContent/state":"exited",
                "/result/structuredContent/exit_code":0}),
        )
        .await;
        // The rest of the journey exercises the sandboxed (Landlock) Development profile and its receipts.
        s.write(|db| {
            cortex_core::access::switch_tx(
                db,
                "t",
                "development",
                "fixture-development-2",
                "acp_set_mode",
            )
        })
        .unwrap();
        check(&w,"command_run",json!({"argv":["/bin/cat","src/value"],"request_key":"cat"}),json!({"/result/structuredContent/exit_code":0,"/result/structuredContent/output":"written","/result/structuredContent/complete":true})).await;
        check(
            &w,
            "command_run",
            json!({"argv":["/bin/cat","src/value"],"request_key":"cat"}),
            json!({"/result/structuredContent/output":"written"}),
        )
        .await;
        check(
            &w,
            "command_run",
            json!({"argv":["/usr/bin/touch","src/conflict"],"request_key":"cat"}),
            json!({"/result/isError":true,"/result/structuredContent/code":"request_key_conflict","/result/structuredContent/field":"request_key"}),
        )
        .await;
        assert!(!p.0.join("src/conflict").exists());
        check(&w,"command_run",json!({"argv":["/bin/cat","src/large"],"request_key":"large"}),json!({"/result/structuredContent/exit_code":0,"/result/structuredContent/byte_count":70000,"/result/structuredContent/output_truncated":true,"/result/structuredContent/complete":true})).await;
        let id=s.read(|db|Ok(db.query_row("SELECT json_extract(result_json,'$.large_output_id') FROM runtime_requests WHERE request_key='large'",[],|r|r.get::<_,String>(0))?)).unwrap();
        check(&w,"read_large_output",json!({"large_output_id":id,"offset":69999,"limit":1}),json!({"/result/structuredContent/output":"x","/result/structuredContent/next_offset":null})).await;
        check(
            &w,
            "command_run",
            json!({"argv":["/bin/sh","-c","echo changed > src/effect"],"request_key":"effect"}),
            json!({"/result/structuredContent/exit_code":0}),
        )
        .await;
        assert!(p.0.join("src/effect").is_file());
        // This legacy fixture grants the whole checkout. Landlock cannot mask
        // a name inside that open write tree. Use fixture text so command output
        // proves the access without reading or exporting a live database file.
        std::fs::write(
            p.0.join(".cortex-dev/command-fixture.txt"),
            "legacy checkout fixture",
        )
        .unwrap();
        check(&w,"command_run",json!({"argv":["/bin/cat",".cortex-dev/command-fixture.txt"],"request_key":"private"}),json!({"/result/structuredContent/exit_code":0,"/result/structuredContent/output":"legacy checkout fixture"})).await;
        // Exercise nested private-state writes before the existing timeout cases.
        // Removing the synthetic store changes its parent's ctime; the later
        // comparison needs a quiet checkout to obtain a revision binding.
        std::fs::create_dir_all(p.0.join("src/nested/.cortex-dev")).unwrap();
        check(&w,"command_run",json!({"argv":["/usr/bin/touch","src/private-scope-effect"],"request_key":"private-scope"}),json!({"/result/structuredContent/exit_code":0})).await;
        assert!(p.0.join("src/private-scope-effect").exists());
        check(&w,"command_run",json!({"argv":["/usr/bin/touch","src/nested/.cortex-dev/allowed"],"request_key":"private-child"}),json!({"/result/structuredContent/exit_code":0})).await;
        assert!(p.0.join("src/nested/.cortex-dev/allowed").exists());
        std::fs::remove_dir_all(p.0.join("src/nested/.cortex-dev")).unwrap();
        check(&w,"command_run",json!({"argv":["/bin/sleep","5"],"timeout_seconds":1,"request_key":"timeout"}),json!({"/result/structuredContent/complete":false,"/result/structuredContent/failure":"timeout"})).await;
        s.read(|db|{
            let process:String=db.query_row("SELECT p.payload_json FROM runtime_requests r JOIN runtime_events p ON p.task_id=r.task_id
                AND p.type='NATIVE_COMMAND_PROCESS' AND json_extract(p.payload_json,'$.ref')=json_extract(r.result_json,'$.tool_call_ref')
                WHERE r.request_key='timeout'",[],|r|r.get(0))?;
            let process:Value=serde_json::from_str(&process)?;
            assert!(process["process_identity"]["pid"].as_u64().unwrap()>0);
            assert!(process["process_identity"]["start_ticks"].as_u64().unwrap()>0);
            assert!(!process["process_identity"]["boot_id"].as_str().unwrap().is_empty());
            let digest:Option<String>=db.query_row("SELECT json_extract(result_json,'$.revision_digest') FROM runtime_requests WHERE request_key='cat'",[],|r|r.get(0))?;
            assert!(digest.is_none(),"trivial reads have no check revision binding");
            let changed:Option<String>=db.query_row("SELECT json_extract(result_json,'$.revision_digest') FROM runtime_requests WHERE request_key='effect'",[],|r|r.get(0))?;
            assert!(changed.is_none(),"a mutating command must not certify an unchanged revision");
            Ok(())
        }).unwrap();
        check(
            &w,
            "command_run",
            json!({"argv":["/bin/sleep","5"],"timeout_seconds":1,"request_key":"timeout"}),
            json!({"/result/structuredContent/failure":"timeout"}),
        )
        .await;
        let (file,reference)=s.read(|db|Ok(db.query_row("SELECT l.filename,json_extract(r.result_json,'$.tool_call_ref') FROM large_outputs l JOIN runtime_requests r ON json_extract(r.result_json,'$.large_output_id')=l.id WHERE r.request_key='large'",[],|r|Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?)))?)).unwrap();
        std::fs::write(source_dir.join(".native-output").join(file), "tampered").unwrap();
        check(
            &w,
            "read_large_output",
            json!({"large_output_id":id}),
            json!({"/result/isError":true}),
        )
        .await;
        let receipt=s.read(|db|Ok(db.query_row("SELECT result_json FROM runtime_requests WHERE operation='command_run' AND request_key='cat'",[],|r|r.get::<_,String>(0))?)).unwrap();
        let receipt: Value = serde_json::from_str(&receipt).unwrap();
        let trivial_ref = receipt["tool_call_ref"].clone();
        check(
            &w,
            "command_run",
            json!({"argv":["/usr/bin/cmp","src/value","src/value"],"request_key":"check-cmp"}),
            json!({"/result/structuredContent/exit_code":0}),
        )
        .await;
        let receipt=s.read(|db|Ok(db.query_row("SELECT result_json FROM runtime_requests WHERE operation='command_run' AND request_key='check-cmp'",[],|r|r.get::<_,String>(0))?)).unwrap();
        let receipt: Value = serde_json::from_str(&receipt).unwrap();
        // Owner write denials stay enforced by Landlock (Guarded; Auto and host commands are not sandboxed).
        s.write(|db| {
            cortex_core::access::switch_tx(db, "t", "guarded", "fixture-guarded-2", "acp_set_mode")
        })
        .unwrap();
        s.write(|db| {
            cortex_core::lifecycle::event_tx(
                db,
                "t",
                "USER_STEERING",
                json!({"deny_write":["src/denied"]}),
            )
        })
        .unwrap();
        check(
            &w,
            "command_run",
            // Landlock refuses the write (timestamps are not covered: touch would succeed).
            json!({"argv":["/usr/bin/tee","src/denied"],"request_key":"owner-denied"}),
            json!({"/result/structuredContent/exit_code":1}),
        )
        .await;
        s.write(|db| {
            cortex_core::access::switch_tx(
                db,
                "t",
                "development",
                "fixture-development-3",
                "acp_set_mode",
            )
        })
        .unwrap();
        check(
            &w,
            "command_run",
            json!({"argv":["/bin/sleep","30"], "request_key":"uncited-live","timeout_seconds":30}),
            json!({"/result/structuredContent/state":"running"}),
        )
        .await;
        let stray: String = s.read(|db| Ok(db.query_row(
            "SELECT json_extract(result_json,'$.tool_call_ref') FROM runtime_requests WHERE request_key='uncited-live'",
            [], |row| row.get(0))?)).unwrap();
        let args = json!({"report":"# Tool evidence\nObserved native tools.","summary":"Native tools checked","request_key":"result","checks":[{"name":"cmp","outcome":"passed","command":["/usr/bin/cmp","src/value","src/value"],"tool_call_ref":receipt["tool_call_ref"]},{"name":"tampered","outcome":"passed","tool_call_ref":reference},{"name":"cat","outcome":"passed","tool_call_ref":trivial_ref},{"name":"unknown","outcome":"passed","tool_call_ref":"native-command:unknown"}]});
        check(&w, "result_submit", args.clone(),
            json!({"/result/structuredContent/code":"report_sections_missing","/result/structuredContent/recorded":false})).await;
        check(&w, "command_status", json!({"tool_call_ref":stray}),
            json!({"/result/structuredContent/state":"running","/result/structuredContent/tool_call_ref":stray})).await;
        submit_result(&h, &w, "t", &o, "a", args.clone()).await;
        let _ = w.prompt(&call("result_submit", with_sections(args))).await;
        s.read(|db| {
            let settlements = db.query_row(
                "SELECT count(*) FROM runtime_events WHERE task_id='t' AND type='NATIVE_COMMAND_FINISHED'
                 AND json_extract(payload_json,'$.receipt.tool_call_ref')=?",
                [&stray], |row| row.get::<_, i64>(0),
            )?;
            assert_eq!(settlements, 1, "accepted submission stops the same command once");
            let outcome: String = db.query_row(
                "SELECT json_extract(result_json,'$.failure') FROM runtime_requests WHERE request_key='uncited-live'",
                [], |row| row.get(0),
            )?;
            // The runtime stopped it, never the owner.
            assert!(matches!(outcome.as_str(), "runtime_stopped" | "authority_changed"), "{outcome}");
            Ok(())
        }).unwrap();
        s.read(|db| {
            let result: String = db.query_row(
                "SELECT result_json FROM runtime_nodes WHERE assignment_ref='a'",
                [],
                |r| r.get(0),
            )?;
            let result: Value = serde_json::from_str(&result)?;
            assert_eq!(result["checks"][0]["evidence_strength"], "verified");
            for (index, gap) in [
                (1, "call_incomplete"),
                (2, "trivial_command"),
                (3, "tool_call_ref_unknown"),
            ] {
                assert_eq!(result["checks"][index]["outcome"], "unverified");
                assert_eq!(result["checks"][index]["claimed_outcome"], "passed");
                assert_eq!(result["checks"][index]["evidence_strength"], "none");
                assert_eq!(result["checks"][index]["evidence_gap"], gap);
            }
            assert_eq!(
                result["checks"][0]["revision_digest"],
                receipt["revision_digest"]
            );
            Ok(())
        })
        .unwrap();
    } else {
        println!("native command sandbox unavailable: positive command paths unverified");
    }
    w.shutdown().await.unwrap();
    s.write(|db|{db.execute("INSERT INTO runtime_nodes VALUES ('t',1,'r','worker-explorer','Inspect','[]','[]','execution','running','b',NULL)",[])?;Ok(())}).unwrap();
    let r = h
        .dispatch(
            "t".into(),
            o.clone(),
            SessionRole::Worker {
                assignment: "b".into(),
            },
            p.legacy_route(),
        )
        .await
        .unwrap();
    check(
        &r,
        "project_write",
        json!({"path":"src/value","content":"forged","expected_sha256":"absent"}),
        json!({"/error/code":-32001}),
    )
    .await;
    if verification_available(&p.0) {
        check(&r,"command_run",json!({"argv":["/bin/cat","src/value"],"request_key":"ro-read"}),json!({"/result/structuredContent/exit_code":0,"/result/structuredContent/profile":"read_only"})).await;
        check(
            &r,
            "command_run",
            json!({"argv":["/usr/bin/grep","-Fn","--","written","src/value"],"request_key":"read-only-text-search"}),
            json!({
                "/result/structuredContent/exit_code":0,
                "/result/structuredContent/output":"1:written\n",
                "/result/structuredContent/profile":"read_only"
            }),
        )
        .await;
        check(
            &r,
            "command_run",
            json!({"argv":["/usr/bin/touch","src/forbidden"],"request_key":"ro-write"}),
            json!({"/result/structuredContent/exit_code":1}),
        )
        .await;
        assert!(!p.0.join("src/forbidden").exists());
        let id=s.read(|db|Ok(db.query_row("SELECT json_extract(result_json,'$.large_output_id') FROM runtime_requests WHERE request_key='large'",[],|r|r.get::<_,String>(0))?)).unwrap();
        check(
            &r,
            "read_large_output",
            json!({"large_output_id":id}),
            json!({"/result/isError":true}),
        )
        .await;
        let other: String = s.read(|db| Ok(db.query_row("SELECT json_extract(result_json,'$.tool_call_ref') FROM runtime_requests WHERE request_key='background'",[],|row|row.get(0))?)).unwrap();
        check(
            &r,
            "command_status",
            json!({"tool_call_ref":other}),
            json!({"/result/structuredContent/code":"unknown_command_ref"}),
        )
        .await;
        // Fail only the final receipt transaction after the process has run.
        s.write(|db| { db.execute_batch("CREATE TRIGGER fixture_refuse_settlement BEFORE INSERT ON large_outputs BEGIN SELECT RAISE(ABORT,'fixture'); END")?; Ok(()) }).unwrap();
        let lost = json!({"argv":["/bin/true"],"request_key":"settlement-failure"});
        check(
            &r,
            "command_run",
            lost.clone(),
            json!({"/result/structuredContent/code":"command_outcome_unknown"}),
        )
        .await;
        s.write(|db| {
            db.execute_batch("DROP TRIGGER fixture_refuse_settlement")?;
            Ok(())
        })
        .unwrap();
        // The supervisor finished, so the receipt is settled at once: its outcome stays
        // unrecorded (never a success) and the same request is never run again.
        check(
            &r,
            "command_run",
            lost,
            json!({"/result/structuredContent/settled":true,"/result/structuredContent/complete":false,
                "/result/structuredContent/failure":"outcome_not_recorded","/result/structuredContent/exit_code":0}),
        )
        .await;
        s.read(|db|{
            let count:i64=db.query_row("SELECT count(*) FROM runtime_events WHERE type='NATIVE_COMMAND_DIAGNOSTIC' AND json_extract(payload_json,'$.phase')='settlement' AND json_extract(payload_json,'$.stage')='after_process_registration'",[],|row|row.get(0))?;
            assert_eq!(count,1);
            Ok(())
        }).unwrap();
        // A launch that fails before its supervisor is bound (here: the handle write is
        // refused) never releases the payload; its receipt is settled as not started,
        // so no unknown outcome is left behind for close or repair.
        s.write(|db| { db.execute_batch("CREATE TRIGGER fixture_refuse_handle BEFORE UPDATE ON runtime_requests
            WHEN json_type(NEW.result_json,'$.handle')='object' BEGIN SELECT RAISE(ABORT,'fixture'); END")?; Ok(()) }).unwrap();
        check(
            &r,
            "command_run",
            json!({"argv":["/bin/cat","src/value"],"request_key":"launch-failure"}),
            json!({"/result/isError":true}),
        )
        .await;
        s.write(|db| {
            db.execute_batch("DROP TRIGGER fixture_refuse_handle")?;
            Ok(())
        })
        .unwrap();
        let receipt: Value = s
            .read(|db| {
                Ok(serde_json::from_str(&db.query_row(
                    "SELECT result_json FROM runtime_requests WHERE request_key='launch-failure'",
                    [],
                    |r| r.get::<_, String>(0),
                )?)?)
            })
            .unwrap();
        assert_eq!(receipt["settled"], true, "{receipt}");
        assert_eq!(receipt["complete"], false);
        assert_eq!(receipt["failure"], "command_not_started");
        assert_eq!(receipt["launched"], false);
        assert!(receipt["handle"].is_null());
        s.read(|db| {
            assert!(!db.query_row("SELECT EXISTS(SELECT 1 FROM runtime_requests WHERE operation='command_run'
                AND json_extract(result_json,'$.settled') IS NOT 1 AND json_extract(result_json,'$.complete') IS NOT 1
                AND request_key IN ('launch-failure','settlement-failure'))",[],|r|r.get::<_,bool>(0))?);
            Ok(())
        }).unwrap();
    }
    r.shutdown().await.unwrap();
    drop(s);
    close(h).await;
}
async fn plan_missing_piece_returns_located_refusal_through_gateway() {
    for (key, deliverable) in [
        ("default", None),
        ("changes", Some("changes")),
        ("first-answer", Some("answer")),
    ] {
        let p = Project::new();
        let h = p.host().await;
        let o = h
            .create("t".into(), "Fix the code".into(), "owner".into())
            .await
            .unwrap();
        let d = h
            .dispatch("t".into(), o, SessionRole::Coordinator, p.route())
            .await
            .unwrap();
        let mut plan = json!({"tasks":[{"id":"w","role":"general","objective":"Inspect or change the code","dependencies":[],"scope":["src"],"model":"auto"}],
            "verification":[["cargo","test"]],"missing_piece":"gap"});
        if let Some(value) = deliverable {
            plan["deliverable"] = json!(value);
        }
        if deliverable == Some("answer") {
            plan["verification"] = json!([]);
            plan["tasks"][0]["role"] = json!("explorer");
            plan["tasks"][0]["scope"] = json!(["."]);
        }
        fixture_choices::fill_plan_choices(&mut plan);
        let request = json!({"name":"plan_submit","arguments":{"request_key":key,"plan":plan.clone()},
            "__fixture_capture_reply":true,
            "__fixture_expect":{"/result/isError":true,"/result/structuredContent/code":"plan_missing_piece_unexpected",
                "/result/structuredContent/field":"plan.missing_piece"}});
        let response =
            tokio::time::timeout(Duration::from_secs(8), d.prompt(&format!("call:{request}")))
                .await
                .unwrap_or_else(|_| {
                    panic!(
                        "fixture {key}: {}",
                        std::fs::read_to_string(p.0.join(".cortex-dev/fixture-tool-reply.json"))
                            .unwrap_or_default()
                    )
                });
        assert_eq!(response.unwrap().stop_reason, "end_turn");
        assert_eq!(h.state("t".into()).await.unwrap(), TaskState::Planning);
        if deliverable == Some("answer") {
            plan["missing_piece"] = json!(" \n\t");
            let blank = json!({"name":"plan_submit","arguments":{"request_key":"blank-gap","plan":plan},
                "__fixture_expect":{"/result/isError":true,
                    "/result/structuredContent/code":"invalid_plan_missing_piece",
                    "/result/structuredContent/field":"plan.missing_piece"}});
            assert_eq!(
                d.prompt(&format!("call:{blank}"))
                    .await
                    .unwrap()
                    .stop_reason,
                "end_turn"
            );
            assert_eq!(h.state("t".into()).await.unwrap(), TaskState::Planning);
            plan.as_object_mut().unwrap().remove("missing_piece");
            let retry = json!({"name":"plan_submit","arguments":{"request_key":"valid-answer","plan":plan},
                "__fixture_expect":{"/result/isError":false}});
            assert_eq!(
                d.prompt(&format!("call:{retry}"))
                    .await
                    .unwrap()
                    .stop_reason,
                "end_turn"
            );
            assert_eq!(h.state("t".into()).await.unwrap(), TaskState::PlanReady);
            // Settle the first answer plan as in the core lifecycle fixture, then
            // submit the eligible second answer through the same gateway.
            let store = p.store();
            store.write(|db| {
                use cortex_core::lifecycle::{completion::{self, EvidenceSnapshot}, domain};
                let revision = domain::task_tx(db, "t")?.1;
                db.execute("UPDATE runtime_tasks SET state='EXECUTING' WHERE task_id='t'", [])?;
                db.execute("INSERT OR IGNORE INTO reports VALUES (?,'t','report','r.md','now')",
                    [format!("r{revision}")])?;
                db.execute("UPDATE runtime_nodes SET status='completed',assignment_ref='a'||revision,result_json=? WHERE task_id='t' AND revision=?",
                    (json!({"report_ref":format!("r{revision}"),"report_digest":"f".repeat(64),"summary":"Found it","checks":[]}).to_string(), revision))?;
                completion::add_review_tx(db, "t", &EvidenceSnapshot::default())?;
                domain::settle_recovery_tx(db, "t", TaskState::Planning)
            }).unwrap();
            plan["missing_piece"] = json!("The remaining evidence");
            let second = json!({"name":"plan_submit","arguments":{"request_key":"second-answer","plan":plan},
                "__fixture_expect":{"/result/isError":false}});
            assert_eq!(d.prompt(&format!("call:{second}")).await.unwrap().stop_reason, "end_turn");
            assert_eq!(h.state("t".into()).await.unwrap(), TaskState::PlanReady);
        }
        d.shutdown().await.unwrap();
        close(h).await;
    }
}

async fn coordinator_tools_not_chat_and_lease() {
    let p = Project::new();
    let h = p.host().await;
    let key = p.key();
    assert!(tokio::task::spawn_blocking(move || NativeHost::open(key))
        .await
        .unwrap()
        .is_err());
    let o = h
        .create("t".into(), "Explain".into(), "owner".into())
        .await
        .unwrap();
    let dispatched = h
        .dispatch("t".into(), o.clone(), SessionRole::Coordinator, p.route())
        .await;
    if dispatched.is_err() {
        let diagnostic=p.store().read(|db|Ok(db.query_row("SELECT payload_json FROM runtime_events WHERE type=\'NATIVE_SESSION_START_FAILED\' ORDER BY id DESC LIMIT 1",[],|r|r.get::<_,String>(0))?)).unwrap();
        panic!("native start diagnostic: {diagnostic}");
    }
    let d = dispatched.unwrap();
    assert!(h
        .dispatch("t".into(), o.clone(), SessionRole::Coordinator, p.route())
        .await
        .is_err());
    d.prompt(r#"{"name":"answer_submit","arguments":{"text":"Forged","request_key":"chat"}}"#)
        .await
        .unwrap();
    assert_eq!(h.state("t".into()).await.unwrap(), TaskState::Planning);
    assert_eq!(
        d.prompt(&call("plan_submit", json!({})))
            .await
            .unwrap()
            .stop_reason,
        "refusal"
    );
    assert_eq!(h.state("t".into()).await.unwrap(), TaskState::Planning);
    // A verification that only prints a search (no `-q`: its status asserts nothing the
    // output does not) is a correctable content error with its exact code, never an
    // authority refusal; nothing is recorded and the coordinator may retry.
    let trivial = json!({"name":"plan_submit","arguments":{"request_key":"trivial","plan":{
        "tasks":[{"id":"w","role":"general","objective":"Write notes.txt","dependencies":[],
            "scope":["notes.txt"],"model":"auto"}],
        "verification":[["grep","-x","ok","notes.txt"]]}},
        "__fixture_expect":{"/result/isError":true,
            "/result/structuredContent/code":"verification_trivial_command",
            "/result/structuredContent/recorded":false}});
    assert_eq!(
        d.prompt(&format!("call:{trivial}"))
            .await
            .unwrap()
            .stop_reason,
        "end_turn"
    );
    assert_eq!(h.state("t".into()).await.unwrap(), TaskState::Planning);
    let answer = call(
        "answer_submit",
        json!({"text":"Observed answer.","request_key":"answer","informational":true,"informational_reason":"asks only for information"}),
    );
    assert_eq!(d.prompt(&answer).await.unwrap().stop_reason, "end_turn");
    assert_eq!(d.prompt(&answer).await.unwrap().stop_reason, "end_turn");
    // The delivered answer leaves the task open, waiting for the owner.
    assert_eq!(h.state("t".into()).await.unwrap(), TaskState::WaitingUser);
    d.shutdown().await.unwrap();
    let s = p.store();
    s.read(|db| {
        let count: i64 = db.query_row(
            "SELECT count(*) FROM runtime_events WHERE type='ANSWER_SUBMITTED'",
            [],
            |r| r.get(0),
        )?;
        assert_eq!(count, 1);
        let busy: i64 = db.query_row(
            "SELECT count(*) FROM capacity_reservations WHERE state!='released'",
            [],
            |r| r.get(0),
        )?;
        assert_eq!(busy, 0);
        Ok(())
    })
    .unwrap();
    drop(s);
    close(h).await;
}
/// sudo in a host command asks the owner through the askpass route, and a writing
/// worker's command_run that needs the host is rerun there by the runtime. A fake
/// `sudo` stands in for the real one; no real sudo runs and no real password exists.
/// A command's start never waits for a project walk or digest: the process event of
/// a supervised launch carries no digest or tree-walk stage, a writing command's
/// change record still names the file it changed, and its "before" observation is
/// either complete before the release or checked against it. With
/// `CORTEX_LATENCY_SOURCE` (a Git checkout cloned into the disposable project) and
/// `CORTEX_LATENCY_IGNORED` (Git-ignored files to add), it also prints the start
/// latency (NATIVE_COMMAND_STARTED to NATIVE_COMMAND_PROCESS) of 20-command series.
async fn command_start_never_waits_for_project_observation() {
    let p = Project::new_temp("command-start-latency");
    let git = |args: &[&str], at: &std::path::Path| {
        assert!(std::process::Command::new("git")
            .args([
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.invalid",
                "-c",
                "core.hooksPath=/dev/null"
            ])
            .args(args)
            .current_dir(at)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .stdout(std::process::Stdio::null())
            .status()
            .unwrap()
            .success());
    };
    match std::env::var("CORTEX_LATENCY_SOURCE") {
        Ok(source) => git(&["clone", "-q", "--shared", &source, "."], &p.0),
        Err(_) => {
            std::fs::create_dir_all(p.0.join("src")).unwrap();
            for n in 0..200 {
                std::fs::write(
                    p.0.join(format!("src/f{n}.rs")),
                    format!("fn f{n}() {{}}\n").repeat(200),
                )
                .unwrap();
            }
            git(&["init", "-q"], &p.0);
            git(&["add", "."], &p.0);
            git(&["commit", "-qm", "fixture"], &p.0);
        }
    }
    std::fs::write(p.0.join("edited-by-command"), "0\n").unwrap();
    git(&["add", "edited-by-command"], &p.0);
    git(&["commit", "-qm", "edit target"], &p.0);
    let ignored: usize = std::env::var("CORTEX_LATENCY_IGNORED")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    use std::io::Write as _;
    writeln!(
        std::fs::OpenOptions::new()
            .append(true)
            .open(p.0.join(".git/info/exclude"))
            .unwrap(),
        "/bulk/"
    )
    .unwrap();
    for n in 0..ignored {
        let dir = p.0.join(format!("bulk/pkg{}/lib", n / 100));
        if n % 100 == 0 {
            std::fs::create_dir_all(&dir).unwrap();
        }
        std::fs::write(dir.join(format!("m{n}.js")), "module.exports = 1;\n").unwrap();
    }
    let h = p.host().await;
    let o = h
        .create("t".into(), "Command start latency".into(), "owner".into())
        .await
        .unwrap();
    let s = p.store();
    s.write(|db| {
        db.execute("UPDATE runtime_tasks SET state='EXECUTING',revision=1 WHERE task_id='t'", [])?;
        db.execute("INSERT INTO runtime_nodes VALUES ('t',1,'n','worker-backend-dev','Work','[]','[\"**\"]','execution','running','a',NULL)", [])?;
        cortex_core::access::switch_tx(db, "t", "development", "fixture", "acp_set_mode")
    })
    .unwrap();
    let d = h
        .dispatch(
            "t".into(),
            o,
            SessionRole::Worker {
                assignment: "a".into(),
            },
            p.legacy_route(),
        )
        .await
        .unwrap();
    let python = ["/usr/bin/python3", "/bin/python3"]
        .into_iter()
        .find(|p| std::path::Path::new(p).exists());
    let quick: Vec<String> = match python {
        Some(py) => vec![py.into(), "-c".into(), "pass".into()],
        None => vec!["/bin/sh".into(), "-c".into(), ":".into()],
    };
    let edit: Vec<String> = match python {
        Some(py) => vec![
            py.into(),
            "-c".into(),
            "open('edited-by-command','a').write('x\\n')".into(),
        ],
        None => vec![
            "/bin/sh".into(),
            "-c".into(),
            "echo x >> edited-by-command".into(),
        ],
    };
    let mut supervised = false;
    // Guarded hides the project's secret files (the whole-checkout grant needs none);
    // a Guarded command cannot run outside the checkout, so it runs the edit series only.
    for (index, mode) in ["development", "guarded", "auto"].into_iter().enumerate() {
        s.write(|db| {
            cortex_core::access::switch_tx(
                db,
                "t",
                mode,
                &format!("fixture-{mode}"),
                "acp_set_mode",
            )
        })
        .unwrap();
        for (series, argv, cwd) in [("tmp", &quick, Some("/tmp")), ("edit", &edit, None)] {
            if mode == "guarded" && series == "tmp" {
                continue;
            }
            let first: i64 = s
                .read(|db| {
                    Ok(
                        db.query_row("SELECT coalesce(max(id),0) FROM runtime_events", [], |r| {
                            r.get(0)
                        })?,
                    )
                })
                .unwrap();
            let started = std::time::Instant::now();
            for n in 0..20 {
                let mut args = json!({"argv":argv,"request_key":format!("{mode}-{series}-{n}"),"timeout_seconds":60});
                if let Some(cwd) = cwd {
                    args["cwd"] = json!(cwd);
                }
                let prompt = format!(
                    "call:{}",
                    json!({"name":"command_run","arguments":args,
                    "__fixture_expect":{"/result/structuredContent/exit_code":0}})
                );
                assert_eq!(
                    d.prompt(&prompt).await.unwrap().stop_reason,
                    "end_turn",
                    "{mode} {series} {n}"
                );
            }
            let total = started.elapsed().as_millis();
            let (mut latencies, processes): (Vec<f64>, Vec<Value>) = s
                .read(|db| {
                    let mut q = db.prepare(
                        "SELECT (julianday(p.created_at)-julianday(b.created_at))*86400000.0, p.payload_json
                         FROM runtime_events b JOIN runtime_events p ON p.type='NATIVE_COMMAND_PROCESS'
                         AND json_extract(p.payload_json,'$.ref')=json_extract(b.payload_json,'$.ref')
                         WHERE b.type='NATIVE_COMMAND_STARTED' AND b.id>? ORDER BY b.id",
                    )?;
                    let rows = q.query_map([first], |r| Ok((r.get::<_, f64>(0)?, r.get::<_, String>(1)?)))?;
                    let mut out = (Vec::new(), Vec::new());
                    for row in rows {
                        let (ms, payload) = row?;
                        out.0.push(ms);
                        out.1.push(serde_json::from_str(&payload).unwrap());
                    }
                    Ok(out)
                })
                .unwrap();
            assert_eq!(latencies.len(), 20, "{mode} {series}");
            for process in &processes {
                let timings = &process["timings"];
                for stage in ["digest_ms", "tree_walk_ms", "tree_entries"] {
                    assert!(timings.get(stage).is_none(), "{mode} {series}: {process}");
                }
                supervised |= process["supervised"] == true;
            }
            latencies.sort_by(f64::total_cmp);
            println!(
                "start latency {mode} {series}: median {:.1} ms, p95 {:.1} ms, max {:.1} ms; series of 20 took {total} ms",
                latencies[9] / 2.0 + latencies[10] / 2.0,
                latencies[18],
                latencies[19]
            );
        }
        // The edits are still attributed to the task after each command ended.
        let records: Vec<Value> = s
            .read(|db| {
                let mut q = db.prepare(
                    "SELECT json_extract(payload_json,'$.receipt.observation') FROM runtime_events
                     WHERE type='NATIVE_COMMAND_FINISHED' AND json_extract(payload_json,'$.receipt.argv') LIKE '%edited-by-command%'",
                )?;
                let rows = q.query_map([], |r| r.get::<_, Option<String>>(0))?;
                Ok(rows.filter_map(|r| r.ok().flatten()).map(|r| serde_json::from_str(&r).unwrap()).collect())
            })
            .unwrap();
        assert_eq!(records.len(), 20 * (index + 1), "{records:?}");
        {
            for record in &records {
                assert_eq!(record["changed_paths_complete"], true, "{record}");
                assert!(
                    record["changed_paths"]
                        .as_array()
                        .unwrap()
                        .contains(&json!("edited-by-command")),
                    "{record}"
                );
                assert!(
                    record["revision_digest"].is_null(),
                    "a writing command binds no revision: {record}"
                );
                assert!(record["before_observation"].is_string(), "{record}");
            }
        }
    }
    assert!(supervised, "no supervised launch was observed");
    d.shutdown().await.unwrap();
}

async fn sudo_prompts_and_host_reroute() {
    use std::os::unix::fs::PermissionsExt;
    use workspace_service::native_askpass as askpass;
    // The fake sudo is not root: accept its helper and its shared pipe (fixtures only).
    askpass::trust_any_caller_for_tests();
    const SECRET: &str = "fixture-sudo-secret-7Qx2";
    let digest = |text: &str| {
        use sha2::Digest;
        format!("{:x}", sha2::Sha256::digest(text.as_bytes()))
    };
    let outside = Project::new();
    let bin = outside.0.join("bin");
    std::fs::create_dir(&bin).unwrap();
    // Asks for the password the way sudo does (argv `-A` first) and prints only its digest.
    std::fs::write(
        bin.join("sudo"),
        "#!/bin/sh\n[ \"$1\" = \"-A\" ] || { echo missing-askpass-flag; exit 3; }\n\
         pw=$(\"$SUDO_ASKPASS\" '[sudo] password for fixture: ') || { echo askpass-failed; exit 1; }\n\
         printf 'hash=%s\\n' \"$(printf %s \"$pw\" | sha256sum | cut -c1-64)\"\n\
         if [ \"$2\" = repeat-fixture ]; then \"$SUDO_ASKPASS\" 'Another factor:' >/dev/null || exit 2; fi\n",
    )
    .unwrap();
    std::fs::set_permissions(bin.join("sudo"), std::fs::Permissions::from_mode(0o755)).unwrap();
    let fake = bin.join("sudo").to_str().unwrap().to_owned();
    async fn checked(
        d: &workspace_service::native_sessions::SessionDriver,
        name: &str,
        args: Value,
        expected: Value,
    ) {
        let prompt = format!(
            "call:{}",
            json!({"name":name,"arguments":args,"__fixture_expect":expected})
        );
        assert_eq!(d.prompt(&prompt).await.unwrap().stop_reason, "end_turn");
    }
    /// Answers the next prompt of task `t` once it opens, after checking what it names.
    fn answer_next(answer: Option<&'static str>) -> tokio::task::JoinHandle<Value> {
        tokio::spawn(async move {
            for _ in 0..500 {
                if let Some(prompt) = askpass::pending().into_iter().find(|p| p["taskId"] == "t") {
                    let id = prompt["promptId"].as_str().unwrap();
                    let reply = match answer {
                        Some(text) => askpass::Answer::Password(askpass::Secret::new(text.into())),
                        None => askpass::Answer::Cancel,
                    };
                    askpass::answer(id, reply).unwrap();
                    return prompt;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            panic!("no sudo prompt opened");
        })
    }

    let p = Project::new();
    let machine = Project::new();
    let service = workspace_service::Service::bind(workspace_service::Config {
        runtime_dir: machine.0.join("socket"),
        state_dir: machine.0.join("state"),
        allowed_root: p.0.parent().unwrap().to_path_buf(),
        launch: workspace_service::LaunchSpec::bare(),
        request_timeout: Duration::from_secs(3),
        shutdown_timeout: Duration::from_secs(2),
        event_capacity: 32,
    })
    .await
    .unwrap();
    let project = service.register(&p.0, "Sudo fixture").await.unwrap();
    let h = p.host().await;
    let o = h
        .create("t".into(), "Install the build tools".into(), "owner".into())
        .await
        .unwrap();
    let s = p.store();
    s.write(|db| {
        db.execute("UPDATE runtime_tasks SET state='EXECUTING',revision=1 WHERE task_id='t'", [])?;
        db.execute("INSERT INTO runtime_nodes VALUES ('t',1,'n','worker-backend-dev','Work','[]','[\"src\"]','execution','running','a',NULL)", [])?;
        cortex_core::access::switch_tx(db, "t", "auto", "fixture", "acp_set_mode")
    })
    .unwrap();
    let d = h
        .dispatch(
            "t".into(),
            o,
            SessionRole::Worker {
                assignment: "a".into(),
            },
            p.legacy_route(),
        )
        .await
        .unwrap();
    // 1. A writing worker's command_run with sudo runs on the host at once (Auto
    // requires no consent card); sudo gets `-A` and the owner's answer, and the
    // receipt names the Auto host route and how the password prompt ended.
    let answered = answer_next(Some(SECRET));
    let run = json!({"argv":[fake,"install-fixture"],"request_key":"sudo-run"});
    checked(
        &d,
        "command_run",
        run.clone(),
        json!({
            "/result/isError":false,
            "/result/structuredContent/profile":"outside_confirmed",
            "/result/structuredContent/exit_code":0,
            "/result/structuredContent/output":format!("hash={}\n", digest(SECRET)),
            "/result/structuredContent/rerouted/from":"command_run",
            "/result/structuredContent/rerouted/reason":"auto_host",
            "/result/structuredContent/sudo_prompts":["answered"],
        }),
    )
    .await;
    let prompt = answered.await.unwrap();
    assert_eq!(prompt["title"], "Password for sudo");
    assert_eq!(prompt["worker"], "worker-backend-dev");
    assert_eq!(prompt["task"], "Install the build tools");
    assert!(prompt["command"]
        .as_str()
        .unwrap()
        .ends_with("install-fixture"));
    assert!(!prompt.to_string().contains(SECRET));
    // 2. The same request again answers the same host receipt: nothing runs, nothing asks.
    checked(
        &d,
        "command_run",
        run,
        json!({
            "/result/structuredContent/rerouted/reason":"auto_host",
            "/result/structuredContent/sudo_prompts":["answered"],
        }),
    )
    .await;
    assert!(!askpass::pending().iter().any(|p| p["taskId"] == "t"));
    // 3. A cancelled prompt fails sudo normally; the receipt says it was cancelled.
    let cancelled = answer_next(None);
    checked(
        &d,
        "outside_command",
        json!({"argv":[fake,"cancel-fixture"],"request_key":"sudo-cancel"}),
        json!({
            "/result/structuredContent/exit_code":1,
            "/result/structuredContent/output":"sudo password prompt: cancelled\naskpass-failed\n",
            "/result/structuredContent/sudo_prompts":["cancelled"],
        }),
    )
    .await;
    cancelled.await.unwrap();
    // 4. In Auto the payload runs once, unsandboxed, on the host; only the host receipt exists.
    let output = "unshare: unshare failed: Operation not permitted\nsudo: effective uid is not 0\n";
    // The sandbox may mount the project root read-only for a plain-folder fixture.
    // The separate disposable /tmp fixture is writable in both execution routes.
    let marker = outside.0.join("runs");
    let command = json!({
        "argv": [
            "/bin/sh", "-c",
            format!("echo ran >> \"$1\" || exit 10; printf '%s' '{output}'; exit 4"),
            "fixture", marker,
        ],
        "request_key": "nested",
    });
    let _ = d
        .prompt(&call("command_run", command.clone()))
        .await
        .unwrap();
    let receipt = |key: &str| -> Value {
        s.read(|db| {
            let raw: String = db.query_row(
                "SELECT result_json FROM runtime_requests WHERE task_id='t' AND request_key=?",
                [key],
                |r| r.get(0),
            )?;
            Ok(serde_json::from_str(&raw)?)
        })
        .unwrap()
    };
    // Auto runs the command once, unsandboxed, on the host as the owner: only the
    // host receipt exists, no sandbox receipt and no nested-sandbox classification.
    assert!(s
        .read(|db| Ok(db
            .query_row(
                "SELECT count(*) FROM runtime_requests WHERE task_id='t' AND request_key='nested' AND operation='command_run'",
                [],
                |r| r.get::<_, i64>(0)
            )?))
        .unwrap()
        == 0);
    let host = receipt("nested.host");
    assert_eq!(host["complete"], true);
    let host_reply = &host["reply"]["structuredContent"];
    assert_eq!(host_reply["profile"], "outside_confirmed");
    assert_eq!(host_reply["exit_code"], 4);
    assert_eq!(host_reply["output"], output);
    assert_eq!(host_reply["rerouted"]["reason"], "auto_host");
    let expected = json!({
        "/result/structuredContent/profile":"outside_confirmed",
        "/result/structuredContent/exit_code":4,
        "/result/structuredContent/tool_call_ref":host_reply["tool_call_ref"],
        "/result/structuredContent/rerouted/reason":"auto_host",
    });
    // The same request answers the same receipt: the payload is not run again.
    checked(&d, "command_run", command.clone(), expected).await;
    assert_eq!(std::fs::read_to_string(marker).unwrap(), "ran\n");
    let outside_runs: i64 = s
        .read(|db| Ok(db.query_row(
            "SELECT count(*) FROM runtime_events WHERE task_id='t' AND type='NATIVE_OUTSIDE_SETTLED' AND json_extract(payload_json,'$.decider')='mode:auto'",
            [], |r| r.get(0))?))
        .unwrap();
    assert_eq!(outside_runs, 3);
    println!("auto host routing verified: one unsandboxed run, receipt not replayed");

    // Exercise the new owner RPCs against the exact runtime command and its helper.
    let runner = tokio::spawn(service.clone().serve());

    async fn owner(service: &workspace_service::Service, method: &str, params: Value) -> Value {
        use tokio::io::AsyncWriteExt;
        let mut socket = workspace_service::connect(service.socket_path())
            .await
            .unwrap();
        socket
            .write_all(
                &workspace_protocol::encode_frame(
                    &json!({"jsonrpc":"2.0","id":1,"method":method,"params":params}),
                )
                .unwrap(),
            )
            .await
            .unwrap();
        workspace_service::read_frame(&mut socket).await.unwrap()
    }
    async fn next(service: &workspace_service::Service, previous: Option<&Value>) -> Value {
        for _ in 0..500 {
            let response = owner(service, "askpass.list", json!({})).await;
            if let Some(prompt) = response["result"]["prompts"]
                .as_array()
                .unwrap()
                .iter()
                .find(|p| p["taskId"] == "t" && previous != Some(&p["promptId"]))
            {
                return prompt.clone();
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("no sudo prompt opened on the owner socket");
    }

    let remember = async {
        let prompt = next(&service, None).await;
        let id = &prompt["promptId"];
        assert_eq!(prompt["projectId"], project["projectId"]);
        assert_eq!(prompt["savedAvailable"], false);
        assert!(prompt.get("savedExpiresAt").is_none());
        assert_eq!(
            owner(
                &service,
                "askpass.remember",
                json!({"promptId":id,"password":SECRET})
            )
            .await["error"]["message"],
            "invalid_params"
        );
        assert_eq!(
            owner(
                &service,
                "askpass.remember",
                json!({"promptId":id,"password":SECRET,"hours":3})
            )
            .await["result"],
            json!({"outcome":"answered"})
        );
        assert_eq!(
            owner(&service, "askpass.useSaved", json!({"promptId":id})).await["error"]["message"],
            "unknown_sudo_prompt"
        );
    };
    let expected_hash = format!("hash={}\n", digest(SECRET));
    tokio::join!(
        remember,
        checked(
            &d,
            "outside_command",
            json!({"argv":[fake,"remember-fixture"],"request_key":"sudo-remember"}),
            json!({"/result/structuredContent/exit_code":0,
            "/result/structuredContent/output":expected_hash,
            "/result/structuredContent/sudo_prompts":["answered"]})
        )
    );

    let use_saved = async {
        let prompt = next(&service, None).await;
        let id = &prompt["promptId"];
        assert_eq!(prompt["savedAvailable"], true);
        assert_eq!(&next(&service, None).await["promptId"], id);
        assert!(prompt["savedExpiresAt"].as_u64().unwrap() > prompt["openedAt"].as_u64().unwrap());
        assert!(!prompt.to_string().contains(SECRET));
        assert_eq!(
            owner(&service, "askpass.useSaved", json!({"promptId":"abcd"})).await["error"]
                ["message"],
            "unknown_sudo_prompt"
        );
        assert_eq!(
            owner(
                &service,
                "askpass.useSaved",
                json!({"promptId":id,"hours":3})
            )
            .await["error"]["message"],
            "invalid_params"
        );
        let (a, b) = tokio::join!(
            owner(&service, "askpass.useSaved", json!({"promptId":id})),
            owner(&service, "askpass.useSaved", json!({"promptId":id})),
        );
        let both = [a, b];
        assert_eq!(
            both.iter()
                .filter(|r| r["result"] == json!({"outcome":"answered"}))
                .count(),
            1
        );
        assert_eq!(
            both.iter()
                .filter(|r| r["error"]["message"] == "unknown_sudo_prompt")
                .count(),
            1
        );
        let repeat = next(&service, Some(id)).await;
        assert_eq!(repeat["prompt"], "Another factor:");
        assert_eq!(repeat["savedAvailable"], false);
        let id = &repeat["promptId"];
        assert_eq!(
            owner(&service, "askpass.useSaved", json!({"promptId":id})).await["error"]["message"],
            "saved_unavailable"
        );
        assert_eq!(
            owner(
                &service,
                "askpass.answer",
                json!({"promptId":id,"cancel":true})
            )
            .await["result"],
            json!({"outcome":"cancelled"})
        );
    };
    let repeat = json!({"argv":[fake,"repeat-fixture"],"request_key":"sudo-use-saved"});
    tokio::join!(
        use_saved,
        checked(
            &d,
            "outside_command",
            repeat.clone(),
            json!({"/result/structuredContent/exit_code":2,
            "/result/structuredContent/output":format!("{expected_hash}sudo password prompt: cancelled\n"),
            "/result/structuredContent/sudo_prompts":["answered","cancelled"]})
        )
    );
    checked(
        &d,
        "outside_command",
        repeat,
        json!({"/result/structuredContent/exit_code":2,
            "/result/structuredContent/sudo_prompts":["answered","cancelled"]}),
    )
    .await;

    let after_repeat = async {
        let prompt = next(&service, None).await;
        let id = &prompt["promptId"];
        assert_eq!(prompt["savedAvailable"], false);
        assert_eq!(
            owner(&service, "askpass.forget", json!({})).await["result"],
            json!({"forgotten":false})
        );
        assert_eq!(
            owner(
                &service,
                "askpass.answer",
                json!({"promptId":id,"cancel":true})
            )
            .await["result"],
            json!({"outcome":"cancelled"})
        );
    };
    tokio::join!(
        after_repeat,
        checked(
            &d,
            "outside_command",
            json!({"argv":[fake,"after-repeat"],"request_key":"sudo-after-repeat"}),
            json!({"/result/structuredContent/exit_code":1,
            "/result/structuredContent/sudo_prompts":["cancelled"]})
        )
    );

    service.stop().await.unwrap();
    runner.await.unwrap().unwrap();
    d.shutdown().await.unwrap();
    drop(s);
    close(h).await;
    // 5. In Auto a read-only role is not sandboxed either: its sudo is rerouted to the host
    // through the same consent route and runs as the owner.
    // no consent card opens and nothing outside the project is written.
    let r = Project::new();
    // The marker is outside the read-only command's private scratch and checkout.
    let marker = std::env::temp_dir().join(format!(
        "cw-reader-sudo-{}-{}",
        std::process::id(),
        digest(&format!("{:?}", std::time::SystemTime::now()))[..12].to_owned()
    ));
    std::fs::write(
        bin.join("sudo-writer"),
        "#!/bin/sh\nfor a; do last=$a; done\n: > \"$last\"\n",
    )
    .unwrap();
    std::fs::set_permissions(
        bin.join("sudo-writer"),
        std::fs::Permissions::from_mode(0o755),
    )
    .unwrap();
    std::fs::create_dir(outside.0.join("as-sudo")).unwrap();
    std::os::unix::fs::symlink(bin.join("sudo-writer"), outside.0.join("as-sudo/sudo")).unwrap();
    let h = r.host().await;
    let o = h
        .create("t".into(), "Read only".into(), "owner".into())
        .await
        .unwrap();
    let s = r.store();
    s.write(|db| {
        db.execute("UPDATE runtime_tasks SET state='EXECUTING',revision=1 WHERE task_id='t'", [])?;
        db.execute("INSERT INTO runtime_nodes VALUES ('t',1,'n','worker-explorer','Observe','[]','[\"src\"]','execution','running','a',NULL)", [])?;
        cortex_core::access::switch_tx(db, "t", "auto", "fixture", "acp_set_mode")
    })
    .unwrap();
    let d = h
        .dispatch(
            "t".into(),
            o,
            SessionRole::Worker {
                assignment: "a".into(),
            },
            r.legacy_route(),
        )
        .await
        .unwrap();
    let _ = d
        .prompt(&call(
            "command_run",
            json!({"argv":[outside.0.join("as-sudo/sudo"),marker],"request_key":"reader-sudo"}),
        ))
        .await
        .unwrap();
    let leaked = marker.exists();
    let _ = std::fs::remove_file(&marker);
    // Auto: every role (read-only included) runs its command unsandboxed on the host as the owner.
    assert!(
        leaked,
        "an Auto read-only role command did not run on the host"
    );
    let asked: i64 = s
        .read(|db| Ok(db.query_row("SELECT count(*) FROM runtime_events WHERE task_id='t' AND type='NATIVE_OUTSIDE_REQUESTED'", [], |r| r.get(0))?))
        .unwrap();
    assert_eq!(asked, 1);
    d.shutdown().await.unwrap();
    drop(s);
    close(h).await;

    // The password reached only the fake sudo: no store row, event, receipt, output
    // file or other project file holds it.
    fn files(dir: &std::path::Path, out: &mut Vec<PathBuf>) {
        for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let path = entry.path();
            match entry.file_type() {
                Ok(t) if t.is_dir() => files(&path, out),
                Ok(t) if t.is_file() => out.push(path),
                _ => {}
            }
        }
    }
    let mut all = Vec::new();
    for root in [&p.0, &r.0, &outside.0] {
        files(root, &mut all);
    }
    assert!(
        all.iter()
            .any(|f| f.extension().is_some_and(|e| e == "bin")),
        "no command output retained"
    );
    assert!(all
        .iter()
        .any(|f| f.file_name().is_some_and(|n| n == "cortex.sqlite3")));
    for file in all {
        let bytes = std::fs::read(&file).unwrap_or_default();
        assert!(
            !bytes.windows(SECRET.len()).any(|w| w == SECRET.as_bytes()),
            "the sudo password appears in {}",
            file.display()
        );
    }
}
/// Exercises the hardened askpass caller checks against the real setuid sudo
/// binary. It never supplies a password. The prompt is cancelled and the
/// receipt must retain the cancelled outcome.
async fn real_sudo_prompt_cancel() {
    use workspace_service::native_askpass as askpass;
    let p = Project::new();
    let h = p.host().await;
    let o = h
        .create(
            "t".into(),
            "Real sudo prompt fixture".into(),
            "owner".into(),
        )
        .await
        .unwrap();
    let s = p.store();
    s.write(|db| {
        db.execute(
            "UPDATE runtime_tasks SET state='EXECUTING',revision=1 WHERE task_id='t'",
            [],
        )?;
        db.execute(
            "INSERT INTO runtime_nodes VALUES ('t',1,'n','worker-backend-dev','Work','[]','[\"src\"]','execution','running','a',NULL)",
            [],
        )?;
        cortex_core::access::switch_tx(db, "t", "auto", "fixture", "acp_set_mode")
    })
    .unwrap();
    let d = h
        .dispatch(
            "t".into(),
            o,
            SessionRole::Worker {
                assignment: "a".into(),
            },
            p.legacy_route(),
        )
        .await
        .unwrap();
    let cancel = tokio::spawn(async {
        for _ in 0..450 {
            if let Some(prompt) = askpass::pending().into_iter().find(|p| p["taskId"] == "t") {
                assert_eq!(prompt["title"], "Password for sudo");
                assert!(prompt["command"]
                    .as_str()
                    .unwrap()
                    .contains("/usr/bin/true"));
                let id = prompt["promptId"].as_str().unwrap().to_owned();
                askpass::answer(&id, askpass::Answer::Cancel).unwrap();
                return prompt;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("real sudo did not open an askpass prompt");
    });
    let reply = tokio::time::timeout(
        Duration::from_secs(90),
        d.prompt(&call(
            "command_run",
            json!({
                "argv": ["/usr/bin/sudo", "-A", "-k", "/usr/bin/true"],
                "request_key": "real-sudo-cancel"
            }),
        )),
    )
    .await
    .expect("real sudo command exceeded deadline")
    .unwrap();
    let prompt = cancel.await.unwrap();
    assert_eq!(reply.stop_reason, "end_turn");
    let stored: Value = s
        .read(|db| {
            let raw: String = db.query_row(
                "SELECT result_json FROM runtime_requests WHERE task_id='t' AND request_key='real-sudo-cancel.host'",
                [],
                |r| r.get(0),
            )?;
            Ok(serde_json::from_str(&raw)?)
        })
        .unwrap();
    let receipt = stored["reply"]["structuredContent"].clone();
    assert_eq!(receipt["sudo_prompts"][0], "cancelled", "{receipt}");
    assert_eq!(receipt["exit_code"], 1, "{receipt}");
    assert!(
        prompt.get("password").is_none(),
        "prompt leaked a secret field"
    );
    d.shutdown().await.unwrap();
    drop(s);
    close(h).await;
}

// A running supervised host command ends within a second of its channel losing
// authority, whichever way the authority is lost, and its receipt says so.
async fn outside_command_stops_when_authority_is_lost() {
    for (index, loss) in ["channel_revoked", "node_completed", "policy_changed"]
        .into_iter()
        .enumerate()
    {
        let p = Project::new();
        let h = p.host().await;
        let o = h
            .create(
                "t".into(),
                "Stop a revoked host command".into(),
                "owner".into(),
            )
            .await
            .unwrap();
        let s = p.store();
        s.write(|db| {
            db.execute("UPDATE runtime_tasks SET state='EXECUTING',revision=1 WHERE task_id='t'", [])?;
            db.execute("INSERT INTO runtime_nodes VALUES ('t',1,'n','worker-backend-dev','Work','[]','[\"src\"]','execution','running','a',NULL)", [])?;
            cortex_core::access::switch_tx(db, "t", "auto", "fixture", "acp_set_mode")
        })
        .unwrap();
        let d = h
            .dispatch(
                "t".into(),
                o,
                SessionRole::Worker {
                    assignment: "a".into(),
                },
                p.legacy_route(),
            )
            .await
            .unwrap();
        let key = format!("revoked-{index}");
        let prompt = format!(
            "call:{}",
            json!({"name":"command_run","arguments":{"argv":["/bin/sleep","60"],"request_key":key,
                "allow_wait":true,"timeout_seconds":120},
                "__fixture_expect":{"/result/isError":false,"/result/structuredContent/state":"running"}})
        );
        assert_eq!(d.prompt(&prompt).await.unwrap().stop_reason, "end_turn");
        let receipt = |s: &cortex_core::store::Store| -> Value {
            s.read(|db| {
                let raw: String = db.query_row(
                    "SELECT result_json FROM runtime_requests WHERE task_id='t' AND request_key=? AND operation='outside_command'",
                    [format!("{key}.host")], |r| r.get(0))?;
                Ok(serde_json::from_str(&raw)?)
            })
            .unwrap()
        };
        let live = receipt(&s);
        assert_ne!(live["settled"], true, "{live}");
        let started = std::time::Instant::now();
        s.write(|db| {
            if loss == "channel_revoked" {
                db.execute("UPDATE trusted_channels SET revoked_at=? WHERE task_id='t' AND role='worker'", [cortex_core::now()])?;
            } else if loss == "policy_changed" {
                cortex_core::access::switch_tx(db, "t", "development", "fixture-change", "acp_set_mode")?;
            } else {
                db.execute("UPDATE runtime_nodes SET status='completed',result_json='{}' WHERE task_id='t' AND assignment_ref='a'", [])?;
            }
            Ok(())
        })
        .unwrap();
        let settled = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let value = receipt(&s);
                if value["settled"] == true {
                    return value;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap_or_else(|_| {
            panic!(
                "{loss}: the command outlived its authority: {}",
                receipt(&s)
            )
        });
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "{loss}: {:?}",
            started.elapsed()
        );
        let expected = if loss == "policy_changed" {
            "execution_policy_changed"
        } else {
            "authority_changed"
        };
        assert_eq!(settled["failure"], expected, "{loss}: {settled}");
        assert_eq!(settled["complete"], false, "{loss}: {settled}");
        drop(s);
        let _ = d.shutdown().await;
        close(h).await;
    }
}

async fn access_modes_and_outside_routes() {
    // A writing worker keeps the same asking/workspace-write mode in every access
    // mode: no session runs in bypassPermissions or agent-full-access.
    for (engine, floor, automatic) in [
        (EngineKind::Codex, "workspace-write", "workspace-write"),
        (EngineKind::Claude, "default", "default"),
        (EngineKind::OpenCode, "cortex", "cortex"),
    ] {
        for mode in ["guarded", "development", "auto"] {
            let p = Project::new();
            let outside = Project::new();
            let h = p.host().await;
            let o = h
                .create("t".into(), "Work".into(), "owner".into())
                .await
                .unwrap();
            let s = p.store();
            s.write(|db|{
                db.execute("UPDATE runtime_tasks SET state='EXECUTING',revision=1 WHERE task_id='t'",[])?;
                db.execute("INSERT INTO runtime_nodes VALUES ('t',1,'n','worker-backend-dev','Work','[]','[\"src\"]','execution','running','a',NULL)",[])?;
                cortex_core::access::switch_tx(db,"t",mode,"fixture","acp_set_mode")
            }).unwrap();
            let mut route = p.route();
            route.launch.engine = engine;
            if engine == EngineKind::OpenCode {
                std::fs::create_dir(p.0.join("opencode")).unwrap();
                route.launch.credential_directory = p.0.join("opencode");
            }
            // A caller-supplied mode cannot override the channel's policy floor.
            route
                .parameters
                .insert("mode".into(), "untrusted-mode".into());
            let d=h.dispatch("t".into(),o.clone(),SessionRole::Worker{assignment:"a".into()},route).await.unwrap_or_else(|e| {
                let why=s.read(|db|Ok(db.query_row("SELECT payload_json FROM runtime_events WHERE type='NATIVE_SESSION_START_FAILED' ORDER BY id DESC LIMIT 1",[],|r|r.get::<_,String>(0))?)).unwrap();
                panic!("fixture engine {engine:?} access {mode}: {e:?}; {why}");
            });
            let confirmed=s.read(|db|Ok(db.query_row("SELECT json_extract(payload_json,'$.mode') FROM runtime_events WHERE type='NATIVE_ACCESS_MODE_CONFIRMED'",[],|r|r.get::<_,String>(0))?)).unwrap();
            assert_eq!(confirmed, if mode == "auto" { automatic } else { floor });
            async fn checked(
                d: &workspace_service::native_sessions::SessionDriver,
                name: &str,
                args: Value,
                expected: Value,
                stop: &str,
            ) {
                let prompt = format!(
                    "call:{}",
                    json!({"name":name,"arguments":args,"__fixture_expect":expected})
                );
                assert_eq!(d.prompt(&prompt).await.unwrap().stop_reason, stop);
            }
            d.prompt(&format!(
                "permission-request:{}",
                json!({"toolCall":{"toolCallId":"fixture-fetch","title":"Fixture",
                "kind":"fetch","rawInput":{"url":"https://example.invalid"}},
                "options":[{"optionId":"yes","name":"Allow","kind":"allow_once"}]})
            ))
            .await
            .unwrap();
            // The fixture's page fetch: the engine's own fetch is allowed without an
            // owner card in every access mode (permission.rs `native_fetch`).
            let expected = "NATIVE_PERMISSION_DECIDED";
            assert_eq!(
                s.read(|db| Ok(db.query_row(
                    "SELECT count(*) FROM runtime_events WHERE type=?",
                    [expected],
                    |r| r.get::<_, i64>(0)
                )?))
                .unwrap(),
                1,
                "{engine:?} access {mode}: expected one {expected}"
            );
            let path = outside.0.join("output.txt");
            // A write outside the project asks the owner in Guarded and Development
            // (no owner surface here: refused) and is allowed in Auto.
            let write = json!({"path":path,"content":"first","request_key":"write"});
            checked(
                &d,
                "outside_write",
                write.clone(),
                json!({"/result/isError":mode!="auto"}),
                "end_turn",
            )
            .await;
            if mode != "auto" {
                assert!(!path.exists());
            } else {
                assert_eq!(std::fs::read_to_string(&path).unwrap(), "first");
            }
            if path.exists() {
                std::fs::write(&path, "newer").unwrap();
            }
            checked(
                &d,
                "outside_write",
                write,
                json!({"/result/isError":mode!="auto"}),
                "end_turn",
            )
            .await;
            if mode == "auto" {
                assert_eq!(std::fs::read_to_string(&path).unwrap(), "newer");
            } else {
                assert!(!path.exists());
            }
            checked(
                &d,
                "outside_write",
                json!({"path":path,"content":"conflict","request_key":"write"}),
                json!({"/result/isError":true,"/result/structuredContent/code":"request_key_conflict"}),
                "end_turn",
            )
            .await;
            let command = json!({"argv":["/bin/sh","-c","printf 'host output'; printf 'effect' >> count"],"cwd":outside.0,"request_key":"command"});
            checked(
                &d,
                "outside_command",
                command.clone(),
                json!({"/result/isError":mode!="auto"}),
                "end_turn",
            )
            .await;
            checked(
                &d,
                "outside_command",
                command,
                json!({"/result/isError":mode!="auto"}),
                "end_turn",
            )
            .await;
            if mode == "auto" {
                checked(&d,"outside_command",json!({"argv":["/usr/bin/head","-c","70000","/dev/zero"],"request_key":"bounded-output"}),
                    json!({"/result/structuredContent/complete":true,"/result/structuredContent/output_truncated":true,
                        "/result/structuredContent/byte_count":70000,"/result/structuredContent/exit_code":0}),"end_turn").await;
                checked(&d,"outside_command",json!({"argv":["/bin/sleep","5"],"timeout_seconds":1,"request_key":"timeout"}),
                    json!({"/result/structuredContent/complete":false,"/result/structuredContent/exit_code":null,
                        "/result/structuredContent/failure":"timeout"}),"end_turn").await;
                let lingering = json!({"argv":["/bin/sh","-c",
                    "printf '%s' \"$CORTEX_COMMAND_TMPDIR\" > scratch-path; /bin/sleep 15 >/dev/null & printf '%s' \"$!\" > descendant; /bin/sleep 0.3"],
                    "cwd":outside.0,"request_key":"descendant-stderr"});
                let expected = json!({"/result/structuredContent/settled":true,
                    "/result/structuredContent/launched":true,"/result/structuredContent/exit_code":0,
                    "/result/structuredContent/complete":false,"/result/structuredContent/output_complete":false,
                    "/result/structuredContent/failure":"output_incomplete"});
                tokio::time::timeout(
                    Duration::from_secs(8),
                    checked(
                        &d,
                        "outside_command",
                        lingering.clone(),
                        expected.clone(),
                        "end_turn",
                    ),
                )
                .await
                .expect("stderr holder must settle within the drain window");
                let scratch = std::fs::read_to_string(outside.0.join("scratch-path")).unwrap();
                assert!(!scratch.is_empty() && !std::path::Path::new(&scratch).exists());
                let pid = std::fs::read_to_string(outside.0.join("descendant")).unwrap();
                let alive = std::fs::read_to_string(format!("/proc/{pid}/stat"))
                    .ok()
                    .and_then(|stat| {
                        stat.rsplit_once(") ")
                            .map(|(_, rest)| !rest.starts_with('Z'))
                    });
                assert_ne!(alive, Some(true), "stderr holder survived group cleanup");
                checked(&d, "outside_command", lingering, expected, "end_turn").await;
                assert_eq!(
                    std::fs::read_to_string(outside.0.join("count")).unwrap(),
                    "effect"
                );
            } else {
                assert!(!outside.0.join("count").exists());
            }
            // Auto allows the outside write, including store-class filenames.
            // Guarded and Development ask for private state and refuse store files.
            // The outside project is never opened as a store; these are plain text files.
            for store in [".cortex", ".cortex-dev"] {
                std::fs::create_dir(outside.0.join(store)).unwrap();
                let target = outside.0.join(store).join("db");
                std::fs::write(&target, "fixture").unwrap();
                if mode == "auto" {
                    checked(
                        &d,
                        "outside_write",
                        json!({"path":target,"content":"yes","request_key":store}),
                        json!({"/result/isError":false}),
                        "end_turn",
                    )
                    .await;
                    assert_eq!(std::fs::read_to_string(&target).unwrap(), "yes");
                } else {
                    checked(&d,"outside_write",json!({"path":target,"content":"no","request_key":store}),
                        json!({"/result/isError":true,"/result/content/0/text":"outside_action_not_confirmed"}),"end_turn").await;
                    assert_eq!(std::fs::read_to_string(&target).unwrap(), "fixture");
                }
                let live = outside.0.join(store).join("cortex.sqlite3");
                std::fs::write(&live, "fixture").unwrap();
                let live_reply = if mode == "auto" {
                    json!({"/result/isError":false})
                } else {
                    json!({"/result/isError":true,"/result/content/0/text":"cortex_live_store"})
                };
                checked(
                    &d,
                    "outside_write",
                    json!({"path":live,"content":"updated","request_key":format!("{store}-live")}),
                    live_reply,
                    "end_turn",
                )
                .await;
                assert_eq!(
                    std::fs::read_to_string(live).unwrap(),
                    if mode == "auto" { "updated" } else { "fixture" },
                    "{engine:?} {mode} {store}"
                );
            }
            checked(
                &d,
                "outside_write",
                json!({"path":p.0.join("inside"),"content":"no","request_key":"inside"}),
                json!({"/result/isError":true,"/result/structuredContent/code":"outside_path_inside_project","/result/structuredContent/field":"path"}),
                "end_turn",
            )
            .await;
            std::os::unix::fs::symlink(&p.0, outside.0.join("alias")).unwrap();
            checked(
                &d,
                "outside_write",
                json!({"path":outside.0.join("alias/inside"),"content":"no","request_key":"alias"}),
                json!({"/result/isError":true,"/result/structuredContent/code":"outside_symlink_refused"}),
                "end_turn",
            )
            .await;
            consult_worker_question(&p, &h, &o, "t", d.prompt(&call(
                "ask_question",
                json!({"recommended":1,"question":"Wait?","options":["Yes","No"],"request_key":"wait"}),
            )))
            .await
            .unwrap();
            checked(
                &d,
                "outside_write",
                json!({"path":outside.0.join("waiting"),"content":"no","request_key":"waiting"}),
                json!({"/result/isError":true,"/result/structuredContent/code":"worker_waiting_for_answer"}),
                "end_turn",
            )
            .await;
            assert!(!outside.0.join("waiting").exists());
            d.shutdown().await.unwrap();
            drop(s);
            close(h).await;
        }
    }
    for role in ["worker-explorer", "worker-code-reviewer"] {
        let p = Project::new();
        let outside = Project::new();
        let h = p.host().await;
        let o = h
            .create("t".into(), "Read only".into(), "owner".into())
            .await
            .unwrap();
        let s = p.store();
        s.write(|db|{
            db.execute("UPDATE runtime_tasks SET state='EXECUTING',revision=1 WHERE task_id='t'",[])?;
            db.execute("INSERT INTO runtime_nodes VALUES ('t',1,'n',?,'Observe','[]','[\"src\"]','execution','running','a',NULL)",[role])?;
            cortex_core::access::switch_tx(db,"t","auto","fixture","acp_set_mode")
        }).unwrap();
        let d = h
            .dispatch(
                "t".into(),
                o,
                SessionRole::Worker {
                    assignment: "a".into(),
                },
                p.route(),
            )
            .await
            .unwrap();
        for (name, args) in [
            (
                "outside_write",
                json!({"path":outside.0.join("no"),"content":"no","request_key":"readonly-write"}),
            ),
            (
                "outside_command",
                json!({"argv":["/bin/touch",outside.0.join("no")],"request_key":"readonly-command"}),
            ),
        ] {
            // Auto runs every role's commands unsandboxed on the host as the owner; a
            // read-only role still cannot write through the outside_write route.
            let expected = if name == "outside_command" {
                "end_turn"
            } else {
                "refusal"
            };
            assert_eq!(
                d.prompt(&call(name, args)).await.unwrap().stop_reason,
                expected
            );
        }
        assert!(outside.0.join("no").exists());
        d.prompt("permission").await.unwrap();
        assert_eq!(
            s.read(|db| Ok(db.query_row(
                "SELECT count(*) FROM runtime_events WHERE type='NATIVE_PERMISSION_CANCELLED'",
                [],
                |r| r.get::<_, i64>(0)
            )?))
            .unwrap(),
            1
        );
        d.shutdown().await.unwrap();
        drop(s);
        close(h).await;
    }
    // A non-confirming engine cannot prompt, and its owned process is reaped.
    let p = Project::new();
    std::fs::write(p.0.join("scenario.txt"), "mode-not-confirmed").unwrap();
    let h = p.host().await;
    let o = h
        .create("t".into(), "Work".into(), "owner".into())
        .await
        .unwrap();
    assert!(h
        .dispatch("t".into(), o, SessionRole::Coordinator, p.route())
        .await
        .is_err());
    assert_eq!(
        p.store()
            .read(|db| Ok(db.query_row(
                "SELECT count(*) FROM capacity_reservations WHERE state!='released'",
                [],
                |r| r.get::<_, i64>(0)
            )?))
            .unwrap(),
        0
    );
    close(h).await;
}
/// claude-agent-acp asks for every tool in its `default` floor (coordinators
/// always; workers outside Auto). Bodies follow claude-agent-acp 0.100.0:
/// Cortex/external MCP tools carry `_meta.claudeCode.toolName`, native tools
/// only kind/locations/rawInput, with allow-once/allow-always/reject options.
async fn claude_permission_requests_follow_runtime_policy() {
    use workspace_service::native_sessions::SessionDriver;
    fn options() -> Value {
        json!([{"optionId":"allow-once","name":"Yes","kind":"allow_once"},
            {"optionId":"allow-with-updates","name":"Yes, and don't ask again","kind":"allow_always"},
            {"optionId":"reject","name":"No","kind":"reject_once"}])
    }
    fn mcp(tool: &str) -> Value {
        json!({"toolCall":{"toolCallId":"toolu_mcp","title":tool,"kind":"other","rawInput":{"request_key":"k"},
            "_meta":{"claudeCode":{"toolName":format!("mcp__cortex__{tool}"),
                "mcpServer":{"name":"cortex","source":"dynamic"}}}},"options":options()})
    }
    fn native(kind: &str, raw: Value, location: Option<PathBuf>) -> Value {
        json!({"toolCall":{"toolCallId":"toolu_native","title":kind,"kind":kind,"rawInput":raw,
            "locations":location.iter().map(|p|json!({"path":p})).collect::<Vec<_>>()},"options":options()})
    }
    fn named(tool: &str) -> Value {
        json!({"toolCall":{"toolCallId":"toolu_named","title":tool,"kind":"other","rawInput":{},
            "_meta":{"claudeCode":{"toolName":tool}}},"options":options()})
    }
    async fn answer(d: &SessionDriver, s: &Store, request: &Value) -> Value {
        assert_eq!(
            d.prompt(&format!("permission-request:{request}"))
                .await
                .unwrap_or_else(|e| panic!("{request}: {e:?}"))
                .stop_reason,
            "end_turn"
        );
        let raw = s
            .read(|db| {
                Ok(db.query_row(
                    "SELECT payload_json FROM runtime_events WHERE type IN
            ('NATIVE_PERMISSION_DECIDED','NATIVE_PERMISSION_CANCELLED','NATIVE_PERMISSION_AUTO_ALLOWED') ORDER BY id DESC LIMIT 1",
                    [],
                    |r| r.get::<_, String>(0),
                )?)
            })
            .unwrap();
        serde_json::from_str::<Value>(&raw).unwrap()["outcome"].clone()
    }
    let allow = json!({"outcome":"selected","optionId":"allow-once"});
    let reject = json!({"outcome":"selected","optionId":"reject"});
    // Coordinators are read-only: channel MCP and native reads pass, edits do not.
    for mode in ["guarded", "development", "auto"] {
        let p = Project::new();
        let h = p.host().await;
        let o = h
            .create("t".into(), "Plan".into(), "owner".into())
            .await
            .unwrap();
        let s = p.store();
        s.write(|db| cortex_core::access::switch_tx(db, "t", mode, "fixture", "acp_set_mode"))
            .unwrap();
        let mut route = p.route();
        route.launch.engine = EngineKind::Claude;
        let d = h
            .dispatch("t".into(), o, SessionRole::Coordinator, route)
            .await
            .unwrap();
        let file = p.0.join("src/a.txt");
        for (request, expected) in [
            (mcp("plan_submit"), &allow),
            (mcp("project_read"), &allow),
            (mcp("user_question_request"), &allow),
            (
                native("read", json!({"file_path":file}), Some(file.clone())),
                &allow,
            ),
            (
                {
                    // Claude names its search tools; a project search is
                    // allowed by the name, so the fixture carries it.
                    let mut search = native("search", json!({"pattern":"x"}), None);
                    search["toolCall"]["_meta"] = json!({"claudeCode":{"toolName":"Grep"}});
                    search
                },
                &allow,
            ),
            (
                native("edit", json!({"file_path":file}), Some(file.clone())),
                &reject,
            ),
            (native("execute", json!({"command":"ls"}), None), &reject),
            (named("Agent"), &reject),
            (named("AskUserQuestion"), &reject),
        ] {
            assert_eq!(
                &answer(&d, &s, &request).await,
                expected,
                "coordinator {mode}: {request}"
            );
        }
        d.shutdown().await.unwrap();
        drop(s);
        close(h).await;
    }
    // Writers: Guarded keeps native effects inside the project, Development
    // lets them work on the host, and a deletion waits for the owner.
    for mode in ["guarded", "development", "auto"] {
        let p = Project::new();
        let outside = Project::new();
        let h = p.host().await;
        let o = h
            .create("t".into(), "Work".into(), "owner".into())
            .await
            .unwrap();
        let s = p.store();
        s.write(|db|{
            db.execute("UPDATE runtime_tasks SET state='EXECUTING',revision=1 WHERE task_id='t'",[])?;
            db.execute("INSERT INTO runtime_nodes VALUES ('t',1,'n','worker-backend-dev','Work','[]','[\"src\"]','execution','running','a',NULL)",[])?;
            cortex_core::access::switch_tx(db,"t",mode,"fixture","acp_set_mode")
        }).unwrap();
        let mut route = p.route();
        route.launch.engine = EngineKind::Claude;
        let d = h
            .dispatch(
                "t".into(),
                o,
                SessionRole::Worker {
                    assignment: "a".into(),
                },
                route,
            )
            .await
            .unwrap();
        let inside = p.0.join("src/a.txt");
        let host = outside.0.join("b.txt");
        let guarded = mode == "guarded";
        let host_effect = if guarded { &reject } else { &allow };
        let owner_confirmed = if mode == "auto" { &allow } else { &reject };
        let control = p.0.join(".cortex-dev/injected");
        for (request, expected) in [
            (mcp("result_submit"), &allow),
            (
                native("edit", json!({"file_path":inside}), Some(inside.clone())),
                &allow,
            ),
            // Outside the project: a read asks in Guarded (no client here: refused) and
            // is allowed in Development and Auto; a write asks in Guarded and Development.
            (
                native("read", json!({"file_path":inside}), Some(inside.clone())),
                &allow,
            ),
            (
                native("read", json!({"file_path":host}), Some(host.clone())),
                host_effect,
            ),
            (
                native("edit", json!({"file_path":host}), Some(host.clone())),
                owner_confirmed,
            ),
            (
                native(
                    "edit",
                    json!({"file_path":p.0.join("src/../../escape")}),
                    Some(p.0.join("src/../../escape")),
                ),
                owner_confirmed,
            ),
            // Cortex private state is allowed on request: Auto allows, otherwise it
            // asks (no client here: refused).
            (
                native("edit", json!({"file_path":control}), Some(control.clone())),
                owner_confirmed,
            ),
            (
                native("read", json!({"file_path":control}), Some(control.clone())),
                owner_confirmed,
            ),
            (
                native("execute", json!({"command":"ls"}), None),
                host_effect,
            ),
            (
                native("execute", json!({"command":"cd src && rm -rf build"}), None),
                owner_confirmed,
            ),
            (
                native("execute", json!({"command":"bash -c 'rm -f a'"}), None),
                owner_confirmed,
            ),
            (
                native("delete", json!({"path":inside}), Some(inside.clone())),
                owner_confirmed,
            ),
            (named("Task"), &reject),
            (named("request_user_input"), &reject),
        ] {
            assert_eq!(
                &answer(&d, &s, &request).await,
                expected,
                "writer {mode}: {request}"
            );
        }
        // An engine that offers no reject option is cancelled, never approved.
        let mut bare = native("execute", json!({"command":"rm a"}), None);
        bare["options"] = json!([{"optionId":"allow-once","name":"Yes","kind":"allow_once"}]);
        let bare_expected = if mode == "auto" {
            allow.clone()
        } else {
            json!({"outcome":"cancelled"})
        };
        assert_eq!(answer(&d, &s, &bare).await, bare_expected);
        let (requested, ruled): (i64, i64) = s.read(|db| Ok((
            db.query_row("SELECT count(*) FROM runtime_events WHERE type IN ('NATIVE_PERMISSION_REQUESTED','NATIVE_PERMISSION_AUTO_ALLOWED')",[],|r|r.get(0))?,
            db.query_row("SELECT count(*) FROM runtime_events WHERE type IN ('NATIVE_PERMISSION_DECIDED','NATIVE_PERMISSION_CANCELLED','NATIVE_PERMISSION_AUTO_ALLOWED')
                AND json_extract(payload_json,'$.rule') IS NOT NULL",[],|r|r.get(0))?,
        ))).unwrap();
        assert_eq!((requested, ruled), (15, 15));
        // A channel tool the access mode allows leaves one combined record; every other
        // request keeps its request record and its separate decision record.
        let (combined, pairs, decisions): (i64, i64, i64) = s.read(|db| Ok((
            db.query_row("SELECT count(*) FROM runtime_events WHERE type='NATIVE_PERMISSION_AUTO_ALLOWED'
                AND json_extract(payload_json,'$.rule')='channel_mcp' AND json_extract(payload_json,'$.decider') LIKE 'mode:%'
                AND json_extract(payload_json,'$.tool') LIKE 'mcp__cortex__%'",[],|r|r.get(0))?,
            db.query_row("SELECT count(*) FROM runtime_events WHERE type='NATIVE_PERMISSION_REQUESTED'",[],|r|r.get(0))?,
            db.query_row("SELECT count(*) FROM runtime_events WHERE type IN ('NATIVE_PERMISSION_DECIDED','NATIVE_PERMISSION_CANCELLED')",[],|r|r.get(0))?,
        ))).unwrap();
        assert!(combined > 0, "{mode}");
        assert_eq!(pairs, decisions, "{mode}");
        assert_eq!(combined + pairs, 15, "{mode}");
        d.shutdown().await.unwrap();
        drop(s);
        close(h).await;
    }
}
/// Reviewers and read-only specialists run in the engine's read-only/asking mode
/// In a native Workspace task (no incoming ACP client) an "ask the owner" native
/// permission request becomes an owner decision of kind `permission` in the
/// task's decisions projection: it waits while open, Allow once and Deny reach the
/// engine as its own options with a permission receipt, a pause withdraws it and
/// cancels the request, a service restart withdraws what it left open, and
/// Cortex's own `outside_write` asks on the same card in Development.
async fn desktop_permission_decisions() {
    use cortex_core::workspace::control;
    async fn bound(
        mode: &str,
        engine: EngineKind,
    ) -> (
        Project,
        NativeHost,
        Store,
        workspace_service::native_sessions::SessionDriver,
        Project,
    ) {
        let p = Project::new();
        let outside = Project::new();
        let h = p.host().await;
        let o = h
            .create("t".into(), "Work".into(), "owner".into())
            .await
            .unwrap();
        let s = p.store();
        let root = p.0.to_str().unwrap().to_owned();
        let epoch = o.epoch;
        s.write(|db| {
            db.execute("UPDATE runtime_tasks SET state='EXECUTING',revision=1 WHERE task_id='t'", [])?;
            db.execute("INSERT INTO runtime_nodes VALUES ('t',1,'n','worker-backend-dev','Work','[]','[\"src\"]','execution','running','a',NULL)", [])?;
            db.execute("INSERT INTO acp_host_sessions VALUES ('host',?,'t','{\"name\":\"cortex-native\"}','{}','[]','2026-11-17T00:00:00Z',NULL)", [&root])?;
            db.execute("INSERT INTO workspace_projects VALUES ('wp',?,'actor','2026-11-17T00:00:00Z',1)", [&root])?;
            db.execute("INSERT INTO workspace_tasks(task_id,project_id,description,execution_id,created_at) VALUES ('wt','wp','Work','we','2026-11-17T00:00:00Z')", [])?;
            db.execute("INSERT INTO workspace_executions VALUES ('we','wt','t','host',?,1,'2026-11-17T00:00:00Z')", [epoch])?;
            cortex_core::access::switch_tx(db, "t", mode, "fixture", "acp_set_mode")
        })
        .unwrap();
        let mut route = p.route();
        route.launch.engine = engine;
        let d = h
            .dispatch(
                "t".into(),
                o,
                SessionRole::Worker {
                    assignment: "a".into(),
                },
                route,
            )
            .await
            .unwrap();
        (p, h, s, d, outside)
    }
    let list = |s: &Store| -> Vec<Value> {
        control::decisions(
            s,
            "wp",
            "actor",
            &json!({"operation":"decisions.list","target":"we","limit":100}),
        )
        .unwrap()["items"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|d| d["kind"] == "permission")
            .cloned()
            .collect()
    };
    async fn pending(s: &Store, list: &dyn Fn(&Store) -> Vec<Value>, n: usize) -> Value {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let items = list(s);
                if let Some(d) = items
                    .iter()
                    .filter(|d| d["status"] == "pending")
                    .nth(0)
                    .filter(|_| items.len() > n)
                {
                    return d.clone();
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("no pending permission decision")
    }
    let answer = |s: &Store, d: &Value, label: &str, request: &str| {
        let option = d["options"]
            .as_array()
            .unwrap()
            .iter()
            .find(|o| o["label"] == label)
            .unwrap()["optionId"]
            .clone();
        control::answer(
            s,
            "wp",
            "actor",
            &json!({"protocol":{"major":1,"minor":8},"projectId":"wp","actorId":"actor",
            "requestId":request,"operation":"decisions.answer","target":d["decisionId"],"expectedVersion":d["version"],
            "ownerEpoch":d["ownerEpoch"],"payload":{"executionId":"we","acpSessionId":"host","batchId":null,"answers":[{
                "decisionId":d["decisionId"],"questionId":d["questionId"],"expectedVersion":d["version"],"optionId":option,"text":null}]}}),
        )
    };
    let last = |s: &Store, kind: &str| -> Value {
        serde_json::from_str(
            &s.read(|db| {
                Ok(db.query_row(
                    "SELECT payload_json FROM runtime_events WHERE type=? ORDER BY id DESC LIMIT 1",
                    [kind],
                    |r| r.get::<_, String>(0),
                )?)
            })
            .unwrap(),
        )
        .unwrap()
    };
    let (p, h, s, d, outside) = bound("guarded", EngineKind::Claude).await;
    let host = outside.0.join("notes.txt");
    let request = json!({"toolCall":{"toolCallId":"toolu_read","title":"Read","kind":"read","rawInput":{"file_path":host},
        "locations":[{"path":host}]},"options":[{"optionId":"allow-once","name":"Yes","kind":"allow_once"},
        {"optionId":"reject","name":"No","kind":"reject_once"}]});
    let text = format!("permission-request:{request}");
    for (n, (label, option, receipt)) in [
        ("Allow once", "allow-once", "allow_once"),
        ("Deny", "reject", "reject_once"),
    ]
    .into_iter()
    .enumerate()
    {
        let owner = async {
            let item = pending(&s, &list, n).await;
            // The decision names who asks, what, where, why and the access mode.
            assert_eq!(item["askedBy"], "backend-dev");
            assert_eq!(item["permission"]["operation"], "read");
            assert_eq!(item["permission"]["paths"], json!([host]));
            assert_eq!(item["permission"]["reason"], "outside_project");
            assert_eq!(item["permission"]["access"], "guarded");
            assert_eq!(item["allowedOperations"], json!(["decisions.answer"]));
            let labels: Vec<_> = item["options"]
                .as_array()
                .unwrap()
                .iter()
                .map(|o| o["label"].clone())
                .collect();
            assert_eq!(labels, [json!("Allow once"), json!("Deny")]);
            workspace_protocol::validate(
                "DecisionPage",
                &control::decisions(
                    &s,
                    "wp",
                    "actor",
                    &json!({"operation":"decisions.list","target":"we","limit":100}),
                )
                .unwrap(),
            )
            .unwrap();
            // The notifier's selection of tasks with an open question includes it.
            let asking: i64 = s.read(|db| Ok(db.query_row("SELECT count(DISTINCT e.task_id) FROM pending_questions q JOIN workspace_executions e
                ON e.runtime_task_id=q.task_id WHERE q.status='open'", [], |r| r.get(0))?)).unwrap();
            assert_eq!(asking, 1);
            // Still pending: no decision recorded until the owner answers.
            let decided: i64 = s.read(|db| Ok(db.query_row("SELECT count(*) FROM runtime_events WHERE type='NATIVE_PERMISSION_DECIDED'",
                [], |r| r.get(0))?)).unwrap();
            assert_eq!(decided, n as i64);
            answer(&s, &item, label, &format!("answer-{n}")).unwrap();
        };
        let (turn, ()) = tokio::join!(d.prompt(&text), owner);
        assert_eq!(turn.unwrap().stop_reason, "end_turn");
        let decided = last(&s, "NATIVE_PERMISSION_DECIDED");
        assert_eq!(
            (
                decided["outcome"]["optionId"].as_str(),
                decided["decider"].as_str(),
                decided["rule"].as_str()
            ),
            (Some(option), Some("owner"), Some("outside_read"))
        );
        let receipts: Vec<String> = s
            .read(|db| {
                let mut q = db.prepare(
                    "SELECT host_outcome FROM permission_receipts WHERE task_id='t' ORDER BY rowid",
                )?;
                let rows = q
                    .query_map([], |r| r.get(0))?
                    .collect::<Result<Vec<_>, _>>()?;
                Ok(rows)
            })
            .unwrap();
        assert_eq!(receipts.last().map(String::as_str), Some(receipt));
        let answered = list(&s).into_iter().nth(n).unwrap();
        assert_eq!(answered["status"], "answered");
        assert_eq!(
            answered["answerText"],
            if n == 0 { "Allowed once" } else { "Denied" }
        );
    }
    // A pause while the decision is open withdraws it and cancels the engine's request.
    let owner = async {
        let item = pending(&s, &list, 2).await;
        s.write(|db| {
            Ok(db.execute(
                "UPDATE runtime_tasks SET state='PAUSED' WHERE task_id='t'",
                [],
            )?)
        })
        .unwrap();
        item
    };
    // The owner denied notes.txt, which is final; this is another request.
    let paused = outside.0.join("paused.txt");
    let paused_request = json!({"toolCall":{"toolCallId":"toolu_read","title":"Read","kind":"read","rawInput":{"file_path":paused},
        "locations":[{"path":paused}]},"options":[{"optionId":"allow-once","name":"Yes","kind":"allow_once"},
        {"optionId":"reject","name":"No","kind":"reject_once"}]});
    let paused_text = format!("permission-request:{paused_request}");
    let (turn, item) = tokio::join!(d.prompt(&paused_text), owner);
    let _ = turn;
    let withdrawn = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let x = list(&s)
                .into_iter()
                .find(|x| x["decisionId"] == item["decisionId"])
                .unwrap();
            if x["status"] != "pending" {
                return x;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("decision stayed pending after the pause");
    assert_eq!(withdrawn["status"], "superseded");
    assert_eq!(
        withdrawn["headline"],
        "The task was paused before you answered."
    );
    assert_eq!(withdrawn["allowedOperations"], json!([]));
    assert!(answer(&s, &withdrawn, "Allow once", "late").is_err());
    let _ = d.shutdown().await;
    drop(s);
    close(h).await;
    // A decision a stopped service left open is withdrawn when the service starts.
    let s = p.store();
    let id = s
        .write(|db| {
            db.execute(
                "UPDATE runtime_tasks SET state='EXECUTING' WHERE task_id='t'",
                [],
            )?;
            cortex_core::permission_decisions::open_tx(
                db,
                "t",
                Some("a"),
                "gone",
                "r",
                "Owner decision: x",
                &json!({"operation":"read"}),
            )
        })
        .unwrap();
    drop(s);
    let h = p.host().await;
    let s = p.store();
    let status: String = s
        .read(|db| {
            Ok(db.query_row(
                "SELECT status FROM pending_questions WHERE id=?",
                [&id],
                |r| r.get(0),
            )?)
        })
        .unwrap();
    assert_eq!(status, "withdrawn");
    assert_eq!(
        last(&s, "NATIVE_PERMISSION_DECISION_WITHDRAWN")["reason"],
        "service_restarted"
    );
    drop(s);
    close(h).await;
    drop(outside);
    // Cortex's own outside_write asks the owner on the same card in Development.
    let (_p, h, s, d, outside) = bound("development", EngineKind::Codex).await;
    let target = outside.0.join("written.txt");
    let owner = async {
        let item = pending(&s, &list, 0).await;
        assert_eq!(item["permission"]["operation"], "write");
        assert_eq!(item["permission"]["access"], "development");
        answer(&s, &item, "Allow once", "outside-answer").unwrap();
    };
    let write = call(
        "outside_write",
        json!({"path":target,"content":"owner said yes","request_key":"w"}),
    );
    let (turn, ()) = tokio::join!(d.prompt(&write), owner);
    assert_eq!(turn.unwrap().stop_reason, "end_turn");
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "owner said yes");
    let settled = last(&s, "NATIVE_OUTSIDE_SETTLED");
    assert_eq!(
        (
            settled["allowed"].as_bool(),
            settled["decider"].as_str(),
            settled["rule"].as_str()
        ),
        (Some(true), Some("owner"), Some("outside_write"))
    );
    d.shutdown().await.unwrap();
    drop(s);
    close(h).await;
}
/// Exercise an explicit host command through a dispatched channel in each task mode.
fn assert_no_credential_in_store(path: &std::path::Path, sentinel: &str) -> (usize, usize) {
    let (mut sqlite, mut markdown) = (0, 0);
    for entry in std::fs::read_dir(path).unwrap() {
        let entry = entry.unwrap();
        let kind = entry.file_type().unwrap();
        if kind.is_dir() {
            let (databases, reports) = assert_no_credential_in_store(&entry.path(), sentinel);
            sqlite += databases;
            markdown += reports;
        } else if kind.is_file() {
            sqlite += usize::from(entry.file_name() == "cortex.sqlite3");
            markdown += usize::from(entry.path().extension() == Some(std::ffi::OsStr::new("md")));
            let bytes = std::fs::read(entry.path()).unwrap();
            assert!(
                !bytes
                    .windows(sentinel.len())
                    .any(|w| w == sentinel.as_bytes()),
                "synthetic credential in persisted Store data"
            );
        }
    }
    (sqlite, markdown)
}

async fn trusted_credential_check() {
    use std::os::unix::fs::PermissionsExt;
    if let Some(socket) = std::env::var_os("CORTEX_CREDENTIAL_TEST_SYSTEMD_SOCKET") {
        let runtime = PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR").unwrap())
            .canonicalize()
            .unwrap();
        assert!(runtime.parent().is_some_and(hermetic::is_private_home));
        let manager = runtime.join("systemd");
        std::fs::create_dir(&manager).unwrap();
        std::os::unix::fs::symlink(socket, manager.join("private")).unwrap();
    }
    let config = Project::new();
    std::env::set_var("XDG_CONFIG_HOME", &config.0);
    let project = Project::new();
    assert!(std::process::Command::new("/usr/bin/git")
        .args(["init", "-q"])
        .current_dir(&project.0)
        .status()
        .unwrap()
        .success());
    let channel = workspace_protocol::channel::current();
    let key = ProjectKey::new(
        &project.0,
        if channel.is_dev() {
            StoreChannel::Dev
        } else {
            StoreChannel::Release
        },
    )
    .unwrap();
    let mut directory = config.0.clone();
    for component in [
        "cortex",
        "command-credentials",
        &channel.name,
        &key.identity(),
        "fixture",
    ] {
        directory.push(component);
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&directory)
            .unwrap();
    }
    let file = directory.join(".netrc");
    let fake = "fixture-credential-only-62384";
    std::fs::write(&file,format!("# cortex-basic-v1 https://example.invalid/status\nmachine example.invalid login fixture password {fake}\n")).unwrap();
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
    let host = project.host().await;
    let owner = host
        .create(
            "t".into(),
            "Check registered fixture".into(),
            "owner".into(),
        )
        .await
        .unwrap();
    project
        .store()
        .write(|db| cortex_core::access::switch_tx(db, "t", "auto", "fixture", "acp_set_mode"))
        .unwrap();
    let driver = host
        .dispatch("t".into(), owner, SessionRole::Coordinator, project.route())
        .await
        .unwrap();
    let worker_owner = host
        .create("w".into(), "Check admission".into(), "owner".into())
        .await
        .unwrap();
    project.store().write(|db|{
        db.execute("UPDATE runtime_tasks SET state='EXECUTING',revision=1 WHERE task_id='w'",[])?;
        db.execute("INSERT INTO runtime_nodes VALUES ('w',1,'n','worker-backend-dev','Check','[]','[]','execution','running','a',NULL)",[])?;
        cortex_core::access::switch_tx(db,"w","auto","fixture","acp_set_mode")
    }).unwrap();
    let worker = host
        .dispatch(
            "w".into(),
            worker_owner,
            SessionRole::Worker {
                assignment: "a".into(),
            },
            project.legacy_route(),
        )
        .await
        .unwrap();
    let opaque = "FxT0-X6aeD2x";
    for (tool, args, request_key) in [
        (
            "command_run",
            vec!["curl", "-udemo:{fixture-private-a}"],
            "reject-curl",
        ),
        (
            "outside_command",
            vec!["git", "grep", "{fixture-private-a}"],
            "reject-git",
        ),
        (
            "outside_command",
            vec!["curl", "--user", "demo:{fixture-private-a}"],
            "reject-outside",
        ),
        (
            "command_run",
            vec!["git", "grep", "-F", "{fixture-private-a}"],
            "reject-fixed",
        ),
    ] {
        let prompt = format!(
            "call:{}",
            json!({"name":tool,"arguments":{"argv":args,"request_key":request_key},"__fixture_expect":{"/result/isError":true,"/result/structuredContent/code":"credential_in_command_arguments"}})
        );
        let sender = if tool == "command_run" {
            &worker
        } else {
            &driver
        };
        assert_eq!(
            sender.prompt(&prompt).await.unwrap().stop_reason,
            "end_turn"
        );
    }
    worker.shutdown().await.unwrap();
    project
        .store()
        .read(|db| {
            let n: i64 = db.query_row(
                "SELECT count(*) FROM runtime_requests WHERE request_key LIKE 'reject-%'",
                [],
                |r| r.get(0),
            )?;
            assert_eq!(n, 0);
            Ok(())
        })
        .unwrap();
    assert_no_credential_in_store(&project.store().key().directory(), opaque);
    for (key, body, code, output) in [
        (
            "clean",
            "fixture clean",
            0,
            "credential_absent_from_index\n",
        ),
        ("found", fake, 1, "credential_present_in_index\n"),
    ] {
        std::fs::write(project.0.join("tracked"), body).unwrap();
        assert!(std::process::Command::new("/usr/bin/git")
            .args(["add", "tracked"])
            .current_dir(&project.0)
            .status()
            .unwrap()
            .success());
        let prompt = format!(
            "call:{}",
            json!({"name":"outside_command","arguments":{"argv":["cortex-credential","tracked-scan","fixture"],"request_key":key},"__fixture_expect":{"/result/structuredContent/launched":true,"/result/structuredContent/exit_code":code,"/result/structuredContent/output":output}})
        );
        assert_eq!(
            driver.prompt(&prompt).await.unwrap().stop_reason,
            "end_turn"
        );
        project.store().read(|db|{
            let receipt:String=db.query_row("SELECT result_json FROM runtime_requests WHERE request_key=? AND operation='outside_command'",[key],|r|r.get(0))?;
            assert!(!receipt.contains(fake));
            Ok(())
        }).unwrap();
    }
    let observed = std::fs::read_to_string(project.0.join("credential-fixture-cgroup")).unwrap();
    if std::env::var_os("CORTEX_REQUIRE_CREDENTIAL_SCOPE").is_some() {
        assert!(
            observed.contains("/run-") && observed.trim().ends_with(".scope"),
            "missing transient scope"
        );
    }
    assert_no_credential_in_store(&project.store().key().directory(), fake);
    println!(
        "credential fixture: two settled Store receipts, private descriptor, cgroup {}",
        observed.trim()
    );
    driver.shutdown().await.unwrap();
    close(host).await;
    let restarted = std::process::Command::new(std::env::current_exe().unwrap())
        .arg("credential-restart-child")
        .arg(&project.0)
        .status()
        .unwrap();
    assert!(restarted.success());
    assert_no_credential_in_store(&project.store().key().directory(), opaque);
}

async fn credential_restart_child() {
    // The parent owns this fixture and removes it after the restarted host exits.
    let project =
        std::mem::ManuallyDrop::new(Project(PathBuf::from(std::env::args_os().nth(2).unwrap())));
    let host = project.host().await;
    let owner = host
        .create(
            "again".into(),
            "Check admission after restart".into(),
            "owner".into(),
        )
        .await
        .unwrap();
    project
        .store()
        .write(|db| cortex_core::access::switch_tx(db, "again", "auto", "fixture", "acp_set_mode"))
        .unwrap();
    let driver = host
        .dispatch(
            "again".into(),
            owner,
            SessionRole::Coordinator,
            project.route(),
        )
        .await
        .unwrap();
    for (key, argv, expected) in [
        (
            "blocked",
            vec!["git", "grep", "{fixture-private-a}"],
            json!({"/result/isError":true,"/result/structuredContent/code":"credential_in_command_arguments"}),
        ),
        (
            "permitted",
            vec!["git", "grep", "-F", "ordinary-test-word"],
            json!({"/result/structuredContent/launched":true,"/result/structuredContent/exit_code":1}),
        ),
        (
            "regex",
            vec!["git", "grep", "ordinary.*word"],
            json!({"/result/structuredContent/launched":true,"/result/structuredContent/exit_code":1}),
        ),
    ] {
        let prompt = format!(
            "call:{}",
            json!({"name":"outside_command","arguments":{"argv":argv,"request_key":key},"__fixture_expect":expected})
        );
        assert_eq!(
            driver.prompt(&prompt).await.unwrap().stop_reason,
            "end_turn"
        );
    }
    driver.shutdown().await.unwrap();
    close(host).await;
}

async fn outside_tool_path() {
    use std::os::unix::fs::PermissionsExt;
    let settings = Project::new();
    let tools = Project::new();
    let script = tools.0.join("cortex-fixture-npm");
    std::fs::write(&script, "#!/usr/bin/env cortex-fixture-node\n").unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    let interpreter = tools.0.join("cortex-fixture-node");
    std::fs::write(
        &interpreter,
        "#!/bin/sh\nprintf 'fixture tests ran\\n'\nexit 7\n",
    )
    .unwrap();
    std::fs::set_permissions(interpreter, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::write(
        settings.0.join("machine.json"),
        json!({"toolPathExtra":[tools.0]}).to_string(),
    )
    .unwrap();
    workspace_service::tool_path::start(&settings.0);

    let project = Project::new();
    let host = project.host().await;
    let owner = host
        .create("t".into(), "Run project checks".into(), "owner".into())
        .await
        .unwrap();
    project
        .store()
        .write(|db| cortex_core::access::switch_tx(db, "t", "auto", "fixture", "acp_set_mode"))
        .unwrap();
    let driver = host
        .dispatch("t".into(), owner, SessionRole::Coordinator, project.route())
        .await
        .unwrap();
    for (program, expected) in [
        (
            "cortex-fixture-npm",
            json!({"/result/structuredContent/launched":true,"/result/structuredContent/exit_code":7,"/result/structuredContent/output":"fixture tests ran\n"}),
        ),
        (
            "cortex-fixture-no-such-program",
            json!({"/result/structuredContent/launched":false,"/result/structuredContent/failure":"command_not_started","/result/structuredContent/cause":"executable_or_interpreter_not_found"}),
        ),
    ] {
        let prompt = format!(
            "call:{}",
            json!({"name":"outside_command","arguments":{"argv":[program],"request_key":program},"__fixture_expect":expected})
        );
        assert_eq!(
            driver.prompt(&prompt).await.unwrap().stop_reason,
            "end_turn"
        );
    }
    driver.shutdown().await.unwrap();
    close(host).await;
}

async fn host_access_requires_owner_only_when_mode_requires_it() {
    use cortex_engine::{engine::PermissionDecision, FutureResult};
    struct Owner {
        cards: tokio::sync::mpsc::Sender<Value>,
        answers: tokio::sync::Mutex<tokio::sync::mpsc::Receiver<String>>,
    }
    impl workspace_service::native_sessions::ClientPermissions for Owner {
        fn decide<'a>(
            &'a self,
            _: &'a str,
            request: &'a Value,
        ) -> FutureResult<'a, PermissionDecision> {
            Box::pin(async move {
                let _ = self.cards.send(request.clone()).await;
                Ok(match self.answers.lock().await.recv().await {
                    Some(option) => PermissionDecision::Selected(option),
                    None => PermissionDecision::Cancelled,
                })
            })
        }
    }
    // The dispatcher may request host access from an ordinary checkout or a
    // read-oriented coordinator channel. Each operation is authorised separately.
    for (mode, coordinator) in [
        ("auto", false),
        ("development", false),
        ("guarded", false),
        ("auto", true),
        ("development", true),
        ("guarded", true),
    ] {
        let project = Project::new();
        let outside = Project::new();
        let readable = outside.0.join("owner-readable-0600.txt");
        std::fs::write(&readable, "host-secret-fixture").unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&readable, std::fs::Permissions::from_mode(0o600)).unwrap();
        let host = project.host().await;
        let (sender, receiver) = tokio::sync::mpsc::channel(4);
        let (card_sender, mut cards) = tokio::sync::mpsc::channel(4);
        host.bind_permissions(std::sync::Arc::new(Owner {
            cards: card_sender,
            answers: tokio::sync::Mutex::new(receiver),
        }));
        let owner = host
            .create("t".into(), "Host access".into(), "owner".into())
            .await
            .unwrap();
        let store = project.store();
        let root = project.0.to_str().unwrap().to_owned();
        store.write(|db| {
            if !coordinator {
                db.execute("UPDATE runtime_tasks SET state='EXECUTING',revision=1 WHERE task_id='t'", [])?;
                db.execute("INSERT INTO runtime_nodes VALUES ('t',1,'n','worker-backend-dev','Work','[]','[\"src\"]','execution','running','a',NULL)", [])?;
            }
            db.execute("INSERT INTO acp_host_sessions VALUES ('host',?,'t','{\"name\":\"cortex-rust-acp\"}','{}','[]','2026-11-17T00:00:00Z',NULL)", [&root])?;
            cortex_core::access::switch_tx(db, "t", mode, "fixture", "acp_set_mode")
        }).unwrap();
        let mut route = project.route();
        route.launch.engine = EngineKind::Codex;
        let role = if coordinator {
            SessionRole::Coordinator
        } else {
            SessionRole::Worker {
                assignment: "a".into(),
            }
        };
        let driver = host.dispatch("t".into(), owner, role, route).await.unwrap();
        let outside_path = outside.0.to_str().unwrap();
        let count = outside.0.join("command-count");
        for (key, argv, allow) in [
            (
                "read-host",
                vec!["/bin/cat", readable.to_str().unwrap()],
                true,
            ),
            (
                "deny-write",
                vec!["/bin/sh", "-c", "printf x >> command-count"],
                false,
            ),
            (
                "allow-write",
                vec!["/bin/sh", "-c", "printf x >> command-count"],
                true,
            ),
        ] {
            if mode == "auto" && !allow {
                continue;
            }
            let request = call(
                "outside_command",
                json!({"argv":argv,"cwd":outside_path,"request_key":key}),
            );
            // Start the actual prompt and service the card concurrently. A test
            // that answers before the card appears cannot establish this boundary.
            let decide = async {
                if mode != "auto" {
                    let card = tokio::time::timeout(Duration::from_secs(8), cards.recv())
                        .await
                        .expect("host permission card missing")
                        .unwrap();
                    assert_eq!(card["toolCall"]["rawInput"]["argv"], json!(argv));
                    assert_eq!(card["toolCall"]["rawInput"]["cwd"], outside_path);
                    assert!(
                        !count.exists(),
                        "{mode}: command ran before the owner answered"
                    );
                    let kind = if allow { "allow_once" } else { "reject_once" };
                    let option = card["options"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .find(|option| option["kind"] == kind)
                        .expect("missing one-shot decision");
                    sender
                        .send(option["optionId"].as_str().unwrap().to_owned())
                        .await
                        .unwrap();
                }
            };
            let (turn, ()) = tokio::join!(driver.prompt(&request), decide);
            assert_eq!(turn.unwrap().stop_reason, "end_turn");
            let receipt: Value = store
                .read(|db| {
                    let raw: String = db.query_row(
                    "SELECT result_json FROM runtime_requests WHERE task_id='t' AND request_key=?",
                    [key], |r| r.get(0),
                )?;
                    Ok(serde_json::from_str(&raw)?)
                })
                .unwrap();
            assert_eq!(receipt["complete"], true, "{mode}/{key}: {receipt}");
            if key == "read-host" {
                assert_eq!(
                    receipt["reply"]["structuredContent"]["output"], "host-secret-fixture",
                    "{mode}/{key}: {receipt}"
                );
            } else if allow {
                assert_eq!(std::fs::read_to_string(&count).unwrap(), "x");
                let replay = tokio::time::timeout(Duration::from_secs(8), driver.prompt(&request))
                    .await
                    .expect("replay asked the owner again")
                    .unwrap();
                assert_eq!(replay.stop_reason, "end_turn");
                assert_eq!(std::fs::read_to_string(&count).unwrap(), "x");
            } else {
                assert!(!count.exists(), "{mode}: denied command was executed");
            }
            assert!(
                cards.try_recv().is_err(),
                "{mode}: unexpected card after settlement"
            );
        }
        if mode == "auto" && coordinator {
            let gh = outside.0.join("gh");
            std::fs::write(
                &gh,
                r#"#!/bin/sh
case "$1/$2" in
workflow/run) printf x >> dispatch-count; echo https://github.com/example/fixture/actions/runs/42 ;;
run/watch) printf 'Run 42\nJOBS\n  ✓ Completed step\n  X Failed step\n'; exit 1 ;;
*) exit 42 ;;
esac
"#,
            )
            .unwrap();
            std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o755)).unwrap();
            let dispatch = |key| {
                call(
                    "outside_command",
                    json!({"argv":[gh,"workflow","run","deploy-production.yml","--ref","main"],
                "cwd":outside_path,"request_key":key}),
                )
            };
            driver.prompt(&dispatch("first-dispatch")).await.unwrap();
            let dispatched = outside.0.join("dispatch-count");
            assert_eq!(std::fs::read(&dispatched).unwrap(), b"x");
            let watch = call(
                "outside_command",
                json!({"argv":[gh,"run","watch","42","--repo","example/fixture","--exit-status"],
                "cwd":outside_path,"request_key":"watch-dispatch"}),
            );
            driver.prompt(&watch).await.unwrap();
            let retry = dispatch("second-dispatch");
            let answer = async {
                let card = tokio::time::timeout(Duration::from_secs(8), cards.recv())
                    .await
                    .unwrap()
                    .unwrap();
                let prompt = card["toolCall"]["title"].as_str().unwrap();
                assert!(
                    prompt.contains("accepted (exit 0)")
                        && prompt.contains("example/fixture/actions/runs/42"),
                    "{prompt}"
                );
                assert!(
                    prompt.contains("exit 1") && prompt.contains("1 succeeded, 1 failed"),
                    "{prompt}"
                );
                assert_eq!(std::fs::read(&dispatched).unwrap(), b"x");
                let allow = card["options"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|o| o["kind"] == "allow_once")
                    .unwrap();
                sender
                    .send(allow["optionId"].as_str().unwrap().to_string())
                    .await
                    .unwrap();
            };
            let (turn, ()) = tokio::join!(driver.prompt(&retry), answer);
            assert_eq!(turn.unwrap().stop_reason, "end_turn");
            driver.prompt(&retry).await.unwrap();
            assert_eq!(std::fs::read(&dispatched).unwrap(), b"xx");
            assert!(cards.try_recv().is_err());
        }
        println!(
            "host access: {mode} {} passed",
            if coordinator { "coordinator" } else { "worker" }
        );
        driver.shutdown().await.unwrap();
        drop(store);
        close(host).await;
    }
}

/// An owner card keeps the request pending and records the selected one-shot decision.
async fn owner_cards_stay_pending_and_record_the_owner() {
    use cortex_engine::{engine::PermissionDecision, FutureResult};
    struct Owner {
        cards: std::sync::Mutex<Vec<Value>>,
        answers: tokio::sync::Mutex<tokio::sync::mpsc::Receiver<String>>,
    }
    impl workspace_service::native_sessions::ClientPermissions for Owner {
        fn decide<'a>(
            &'a self,
            _session: &'a str,
            request: &'a Value,
        ) -> FutureResult<'a, PermissionDecision> {
            Box::pin(async move {
                self.cards.lock().unwrap().push(request.clone());
                Ok(match self.answers.lock().await.recv().await {
                    Some(option) => PermissionDecision::Selected(option),
                    None => PermissionDecision::Cancelled,
                })
            })
        }
    }
    let p = Project::new();
    let outside = Project::new();
    let h = p.host().await;
    let (answer, answers) = tokio::sync::mpsc::channel(4);
    let owner = std::sync::Arc::new(Owner {
        cards: Default::default(),
        answers: tokio::sync::Mutex::new(answers),
    });
    h.bind_permissions(owner.clone());
    let o = h
        .create("t".into(), "Work".into(), "owner".into())
        .await
        .unwrap();
    let s = p.store();
    let root = p.0.to_str().unwrap().to_owned();
    s.write(|db| {
        db.execute("UPDATE runtime_tasks SET state='EXECUTING',revision=1 WHERE task_id='t'", [])?;
        db.execute("INSERT INTO runtime_nodes VALUES ('t',1,'n','worker-backend-dev','Work','[]','[\"src\"]','execution','running','a',NULL)", [])?;
        db.execute("INSERT INTO acp_host_sessions VALUES ('host',?,'t','{\"name\":\"cortex-rust-acp\"}','{}','[]','2026-11-17T00:00:00Z',NULL)", [&root])?;
        cortex_core::access::switch_tx(db, "t", "guarded", "fixture", "acp_set_mode")
    })
    .unwrap();
    let mut route = p.route();
    route.launch.engine = EngineKind::Claude;
    let d = h
        .dispatch(
            "t".into(),
            o,
            SessionRole::Worker {
                assignment: "a".into(),
            },
            route,
        )
        .await
        .unwrap();
    // A denied request is final, so each answer concerns its own file.
    let request_for = |host: &PathBuf| {
        json!({"toolCall":{"toolCallId":"toolu_read","title":"Read","kind":"read","rawInput":{"file_path":host},
        "locations":[{"path":host}]},"options":[{"optionId":"allow-once","name":"Yes","kind":"allow_once"},
        {"optionId":"allow-always","name":"Always","kind":"allow_always"},{"optionId":"reject","name":"No","kind":"reject_once"}]})
    };
    let decided = |s: &Store| {
        s.read(|db| Ok(db.query_row(
        "SELECT count(*) FROM runtime_events WHERE type IN ('NATIVE_PERMISSION_DECIDED','NATIVE_PERMISSION_CANCELLED')",
        [], |r| r.get::<_, i64>(0))?)).unwrap()
    };
    for (n, (choice, expected)) in [
        ("allow-once", "allow-once"),
        ("reject", "reject"),
        ("allow-always", "reject"),
    ]
    .into_iter()
    .enumerate()
    {
        let host = outside.0.join(format!("notes{n}.txt"));
        let request = request_for(&host);
        let text = format!("permission-request:{request}");
        let prompt = d.prompt(&text);
        let owner_side = async {
            // The card is open and the engine's request is still pending.
            tokio::time::timeout(Duration::from_secs(5), async {
                while owner.cards.lock().unwrap().len() <= n {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("no owner card");
            tokio::time::sleep(Duration::from_millis(200)).await;
            assert_eq!(decided(&s), n as i64, "decided before the owner answered");
            answer.send(choice.to_owned()).await.unwrap();
        };
        let (turn, ()) = tokio::join!(prompt, owner_side);
        assert_eq!(turn.unwrap().stop_reason, "end_turn");
        let card = owner.cards.lock().unwrap()[n].clone();
        assert_eq!(
            card["toolCall"]["title"],
            format!("Owner decision: worker-backend-dev wants to read {} because it reads outside the project", host.display())
        );
        let kinds: Vec<&str> = card["options"]
            .as_array()
            .unwrap()
            .iter()
            .map(|o| o["kind"].as_str().unwrap())
            .collect();
        assert_eq!(kinds, ["allow_once", "reject_once"]);
        let payload: Value = serde_json::from_str(&s.read(|db| Ok(db.query_row(
            "SELECT payload_json FROM runtime_events WHERE type='NATIVE_PERMISSION_DECIDED' ORDER BY id DESC LIMIT 1",
            [], |r| r.get::<_, String>(0))?)).unwrap()).unwrap();
        // A denial (or an option the card did not offer) goes back as the engine's reject.
        assert_eq!(
            (
                payload["outcome"]["optionId"].as_str(),
                payload["rule"].as_str(),
                payload["decider"].as_str()
            ),
            (Some(expected), Some("outside_read"), Some("owner")),
            "{choice}"
        );
    }
    // The owner denied notes1.txt: the same request asked again is refused without a
    // new card and recorded; a different request still raises its own card.
    let cards = owner.cards.lock().unwrap().len();
    let denied_again = request_for(&outside.0.join("notes1.txt"));
    let turn = d
        .prompt(&format!("permission-request:{denied_again}"))
        .await
        .unwrap();
    assert_eq!(turn.stop_reason, "end_turn");
    assert_eq!(
        owner.cards.lock().unwrap().len(),
        cards,
        "a denied request raised a new card"
    );
    let auto: Value = serde_json::from_str(&s.read(|db| Ok(db.query_row(
        "SELECT payload_json FROM runtime_events WHERE type='NATIVE_PERMISSION_AUTO_DENIED' ORDER BY id DESC LIMIT 1",
        [], |r| r.get::<_, String>(0))?)).unwrap()).unwrap();
    assert_eq!(auto["reason"], "repeated_after_owner_deny");
    let last: Value = serde_json::from_str(&s.read(|db| Ok(db.query_row(
        "SELECT payload_json FROM runtime_events WHERE type='NATIVE_PERMISSION_DECIDED' ORDER BY id DESC LIMIT 1",
        [], |r| r.get::<_, String>(0))?)).unwrap()).unwrap();
    assert_eq!(
        (
            last["outcome"]["optionId"].as_str(),
            last["decider"].as_str()
        ),
        (Some("reject"), Some("runtime"))
    );
    let other = request_for(&outside.0.join("other.txt"));
    let other_text = format!("permission-request:{other}");
    let prompt = d.prompt(&other_text);
    let owner_side = async {
        tokio::time::timeout(Duration::from_secs(5), async {
            while owner.cards.lock().unwrap().len() <= cards {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("a different request raised no card");
        answer.send("reject".to_owned()).await.unwrap();
    };
    let (turn, ()) = tokio::join!(prompt, owner_side);
    assert_eq!(turn.unwrap().stop_reason, "end_turn");
    d.shutdown().await.unwrap();
    drop(s);
    close(h).await;
}
/// in every access mode (never bypassPermissions/agent-full-access); a native
/// write or execute request from them is denied by the runtime and recorded; a
/// Claude session never carries native shell/edit tools; and an adapter without
/// a restricted mode refuses the start instead of running unrestricted.
async fn read_only_channels_start_restricted_in_every_access_mode() {
    fn options() -> Value {
        json!([{"optionId":"allow-once","name":"Yes","kind":"allow_once"},
            {"optionId":"reject","name":"No","kind":"reject_once"}])
    }
    fn native(kind: &str, raw: Value, location: Option<PathBuf>) -> Value {
        json!({"toolCall":{"toolCallId":"toolu_native","title":kind,"kind":kind,"rawInput":raw,
            "locations":location.iter().map(|p|json!({"path":p})).collect::<Vec<_>>()},"options":options()})
    }
    fn last_decision(s: &Store) -> (String, Value) {
        let (kind, raw) = s
            .read(|db| {
                Ok(db.query_row(
                    "SELECT type,payload_json FROM runtime_events WHERE type IN
                    ('NATIVE_PERMISSION_DECIDED','NATIVE_PERMISSION_CANCELLED') ORDER BY id DESC LIMIT 1",
                    [],
                    |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
                )?)
            })
            .unwrap();
        (kind, serde_json::from_str(&raw).unwrap())
    }
    let claude_meta = json!({"/claudeCode/options/allowDangerouslySkipPermissions":false,
        "/claudeCode/options/strictMcpConfig":true,"/claudeCode/options/managedSettings/disableAllHooks":true,
        "/claudeCode/options/settings/autoMemoryEnabled":false,"/claudeCode/options/settingSources":["project"],
        "disallowed:Bash":true,"disallowed:Edit":true,"disallowed:Write":true,"disallowed:NotebookEdit":true,
        "disallowed:Agent":true,"disallowed:Read":true,"disallowed:Grep":true,"disallowed:Glob":true,
        "disallowed:WebFetch":false});
    for (engine, restricted) in [
        (EngineKind::Claude, "default"),
        (EngineKind::Codex, "read-only"),
    ] {
        for access in ["auto", "guarded", "development"] {
            for (profile, stage) in [
                ("worker-code-reviewer", "review"),
                ("worker-explorer", "execution"),
                ("worker-backend-dev", "review"),
            ] {
                let p = Project::new();
                let outside = Project::new();
                let h = p.host().await;
                let o = h
                    .create("t".into(), "Work".into(), "owner".into())
                    .await
                    .unwrap();
                let s = p.store();
                s.write(|db| {
                    let state = if stage == "review" { "REVIEWING" } else { "EXECUTING" };
                    db.execute("UPDATE runtime_tasks SET state=?,revision=1 WHERE task_id='t'", [state])?;
                    db.execute(
                        "INSERT INTO runtime_nodes VALUES ('t',1,'n',?,'Work','[]','[\"src\"]',?,'running','a',NULL)",
                        [profile, stage],
                    )?;
                    cortex_core::access::switch_tx(db, "t", access, "fixture", "acp_set_mode")
                })
                .unwrap();
                let mut route = p.route();
                route.launch.engine = engine;
                let d = h
                    .dispatch(
                        "t".into(),
                        o,
                        SessionRole::Worker {
                            assignment: "a".into(),
                        },
                        route,
                    )
                    .await
                    .unwrap_or_else(|e| panic!("{engine:?} {access} {profile}@{stage}: {e:?}"));
                let confirmed = s.read(|db| Ok(db.query_row(
                    "SELECT json_extract(payload_json,'$.mode') FROM runtime_events WHERE type='NATIVE_ACCESS_MODE_CONFIRMED'",
                    [], |r| r.get::<_, String>(0))?)).unwrap();
                assert_eq!(
                    confirmed, restricted,
                    "{engine:?} {access} {profile}@{stage}"
                );
                let expected_meta = if engine == EngineKind::Claude {
                    claude_meta.clone()
                } else {
                    json!({"":null})
                };
                assert_eq!(
                    d.prompt(&format!("session-meta:{expected_meta}"))
                        .await
                        .unwrap()
                        .stop_reason,
                    "end_turn",
                    "{engine:?} session/new _meta"
                );
                let inside = p.0.join("src/a.txt");
                let host = outside.0.join("notes.txt");
                for (request, decided, rule) in [
                    (
                        native("execute", json!({"command":"git commit -am x"}), None),
                        false,
                        "read_only",
                    ),
                    (
                        native("edit", json!({"file_path":inside}), Some(inside.clone())),
                        false,
                        "read_only",
                    ),
                    (
                        native("delete", json!({"path":inside}), Some(inside.clone())),
                        false,
                        "read_only",
                    ),
                    (
                        native("read", json!({"file_path":host}), Some(host.clone())),
                        access != "guarded",
                        match access {
                            "auto" => "auto_outside_read",
                            _ => "outside_read",
                        },
                    ),
                    (
                        native("read", json!({"file_path":inside}), Some(inside.clone())),
                        true,
                        "",
                    ),
                ] {
                    assert_eq!(
                        d.prompt(&format!("permission-request:{request}"))
                            .await
                            .unwrap()
                            .stop_reason,
                        "end_turn"
                    );
                    let (kind, payload) = last_decision(&s);
                    let label = format!("{engine:?} {access} {profile}@{stage}: {request}");
                    // The runtime answers Claude and Codex itself, with the offered
                    // option, and records the decision with its rule.
                    assert_eq!(kind, "NATIVE_PERMISSION_DECIDED", "{label}");
                    if !rule.is_empty() {
                        assert_eq!(payload["rule"], rule, "{label}");
                    }
                    if decided {
                        assert_eq!(
                            payload["outcome"],
                            json!({"outcome":"selected","optionId":"allow-once"}),
                            "{label}"
                        );
                        assert_eq!(payload["decider"], format!("mode:{access}"), "{label}");
                    } else {
                        assert_eq!(payload["rule"], rule, "{label}");
                        assert_eq!(
                            payload["outcome"],
                            json!({"outcome":"selected","optionId":"reject"}),
                            "{label}"
                        );
                    }
                }
                d.shutdown().await.unwrap();
                drop(s);
                close(h).await;
            }
        }
    }
    // A writing worker's Claude session carries the same native tool restriction.
    let p = Project::new();
    let h = p.host().await;
    let o = h
        .create("t".into(), "Work".into(), "owner".into())
        .await
        .unwrap();
    let s = p.store();
    s.write(|db| {
        db.execute("UPDATE runtime_tasks SET state='EXECUTING',revision=1 WHERE task_id='t'", [])?;
        db.execute("INSERT INTO runtime_nodes VALUES ('t',1,'n','worker-backend-dev','Work','[]','[\"src\"]','execution','running','a',NULL)", [])?;
        cortex_core::access::switch_tx(db, "t", "auto", "fixture", "acp_set_mode")
    })
    .unwrap();
    let mut route = p.route();
    route.launch.engine = EngineKind::Claude;
    let d = h
        .dispatch(
            "t".into(),
            o,
            SessionRole::Worker {
                assignment: "a".into(),
            },
            route,
        )
        .await
        .unwrap();
    assert_eq!(
        d.prompt(&format!("session-meta:{claude_meta}"))
            .await
            .unwrap()
            .stop_reason,
        "end_turn"
    );
    d.shutdown().await.unwrap();
    drop(s);
    close(h).await;
    // A writing Codex worker runs in the Cortex worker permission profile when its
    // engine offers it (the native Codex launcher defines it), in every access mode,
    // and its escalations (an apply_patch outside the project, into credentials, Git
    // controls or Cortex state) are answered by the runtime per the decision table.
    for access in ["auto", "guarded", "development"] {
        let p = Project::new();
        assert!(std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(&p.0)
            .status()
            .unwrap()
            .success());
        std::fs::write(p.0.join("codex-permission-profile"), "").unwrap();
        let outside = Project::new();
        let h = p.host().await;
        let o = h
            .create("t".into(), "Work".into(), "owner".into())
            .await
            .unwrap();
        let s = p.store();
        s.write(|db| {
            db.execute("UPDATE runtime_tasks SET state='EXECUTING',revision=1 WHERE task_id='t'", [])?;
            db.execute("INSERT INTO runtime_nodes VALUES ('t',1,'n','worker-backend-dev','Work','[]','[\"src\",\"nested/leaf\"]','execution','running','a',NULL)", [])?;
            cortex_core::access::switch_tx(db, "t", access, "fixture", "acp_set_mode")
        })
        .unwrap();
        let d = h
            .dispatch(
                "t".into(),
                o,
                SessionRole::Worker {
                    assignment: "a".into(),
                },
                p.route(),
            )
            .await
            .unwrap();
        let confirmed = s.read(|db| Ok(db.query_row(
            "SELECT json_extract(payload_json,'$.mode') FROM runtime_events WHERE type='NATIVE_ACCESS_MODE_CONFIRMED'",
            [], |r| r.get::<_, String>(0))?)).unwrap();
        assert_eq!(confirmed, "permission-profile:cortex-workspace", "{access}");
        let inside = p.0.join("src/a.rs");
        for (target, outcome, rule) in [
            (
                inside.clone(),
                "allow-once",
                if access == "auto" {
                    "auto"
                } else if access == "development" {
                    "native_development"
                } else {
                    "native_project"
                },
            ),
            // Auto allows everything but Cortex private state (with a rule naming
            // what it allowed); outside Auto the rest asks, and with no owner client
            // connected here an ask is refused.
            (
                outside.0.join("b.rs"),
                if access == "auto" {
                    "allow-once"
                } else {
                    "reject"
                },
                if access == "auto" {
                    "auto_outside_write"
                } else {
                    "outside_write"
                },
            ),
            (
                p.0.join("deploy/server.pem"),
                if access == "auto" {
                    "allow-once"
                } else {
                    "reject"
                },
                if access == "auto" {
                    "auto_credential"
                } else {
                    "credential"
                },
            ),
            (
                p.0.join(".git/config"),
                if access == "auto" {
                    "allow-once"
                } else {
                    "reject"
                },
                if access == "auto" {
                    "auto_control"
                } else {
                    "control_target"
                },
            ),
            // Cortex private state is allowed on request like credentials; the live
            // store files are refused in every mode.
            (
                p.0.join(".cortex/injected"),
                if access == "auto" {
                    "allow-once"
                } else {
                    "reject"
                },
                if access == "auto" {
                    "auto_private"
                } else {
                    "cortex_private"
                },
            ),
            (
                p.0.join(".cortex-dev/injected"),
                if access == "auto" {
                    "allow-once"
                } else {
                    "reject"
                },
                if access == "auto" {
                    "auto_private"
                } else {
                    "cortex_private"
                },
            ),
            (
                p.0.join(".cortex/cortex.sqlite3-wal"),
                "reject",
                "cortex_live_store",
            ),
        ] {
            let request = native("edit", json!({"path":target}), Some(target.clone()));
            assert_eq!(
                d.prompt(&format!("permission-request:{request}"))
                    .await
                    .unwrap()
                    .stop_reason,
                "end_turn"
            );
            let (kind, payload) = last_decision(&s);
            assert_eq!(kind, "NATIVE_PERMISSION_DECIDED", "{access} {target:?}");
            assert_eq!(
                (
                    payload["outcome"]["optionId"].as_str(),
                    payload["rule"].as_str()
                ),
                (Some(outcome), Some(rule)),
                "{access} {target:?}"
            );
            let decider = if outcome == "allow-once" {
                format!("mode:{access}")
            } else if rule == "cortex_live_store" {
                "runtime".into()
            } else {
                "no_owner_client".into()
            };
            assert_eq!(payload["decider"], decider, "{access} {target:?}");
        }
        // The sandbox itself (the fixture follows Codex 0.166 under the profile): an
        // ordinary project patch is written without a request; a patch into Cortex
        // state or Git controls fails the sandbox check, becomes an approval request
        // and is written only when the runtime allows it.
        let requested =
            |s: &Store| -> i64 {
                s.read(|db| {
                    Ok(db.query_row(
                "SELECT count(*) FROM runtime_events WHERE type='NATIVE_PERMISSION_REQUESTED'",
                [], |r| r.get(0))?)
                })
                .unwrap()
            };
        std::fs::create_dir_all(p.0.join("src")).unwrap();
        std::fs::create_dir_all(p.0.join(".cortex")).unwrap();
        let before = requested(&s);
        let patch = json!({"path":"src/plain.rs","content":"fn plain() {}\n"});
        assert_eq!(
            d.prompt(&format!("sandbox-patch:{patch}"))
                .await
                .unwrap()
                .stop_reason,
            "end_turn"
        );
        assert_eq!(
            std::fs::read_to_string(p.0.join("src/plain.rs")).unwrap(),
            "fn plain() {}\n"
        );
        assert_eq!(
            requested(&s),
            before,
            "{access}: an ordinary patch asks nothing"
        );
        for (relative, rule) in [
            (
                ".cortex/patched.md",
                if access == "auto" {
                    "auto_private"
                } else {
                    "cortex_private"
                },
            ),
            (
                ".git/patched",
                if access == "auto" {
                    "auto_control"
                } else {
                    "control_target"
                },
            ),
            // A credential file the profile keeps read-only (the project root `.env`).
            (
                ".env",
                if access == "auto" {
                    "auto_credential"
                } else {
                    "credential"
                },
            ),
        ] {
            let patch = json!({"path":relative,"content":"patched"});
            assert_eq!(
                d.prompt(&format!("sandbox-patch:{patch}"))
                    .await
                    .unwrap()
                    .stop_reason,
                "end_turn"
            );
            let (kind, payload) = last_decision(&s);
            assert_eq!(kind, "NATIVE_PERMISSION_DECIDED", "{access} {relative}");
            assert_eq!(payload["rule"], rule, "{access} {relative}");
            let written = std::fs::read_to_string(p.0.join(relative)).ok();
            if access == "auto" {
                assert_eq!(payload["decider"], "mode:auto", "{relative}");
                assert_eq!(written.as_deref(), Some("patched"), "{relative}");
            } else {
                assert_eq!(payload["decider"], "no_owner_client", "{access} {relative}");
                assert_eq!(written, None, "{access} {relative}");
            }
        }
        // The gateway reaches the same paths only through a runtime decision: Cortex
        // state on request (missing parents included), Git reads without one, and
        // live-store-class writes are sealed in every access mode.
        async fn call(
            d: &workspace_service::native_sessions::SessionDriver,
            name: &str,
            args: Value,
            expected: Value,
        ) {
            let prompt = format!(
                "call:{}",
                json!({"name":name,"arguments":args,"__fixture_expect":expected})
            );
            assert_eq!(
                d.prompt(&prompt).await.unwrap().stop_reason,
                "end_turn",
                "{name} {args}"
            );
        }
        let auto = access == "auto";
        let refused = json!({"/result/isError":true,"/result/structuredContent/code":"protected_path_not_confirmed"});
        call(&d, "project_write", json!({"path":".cortex/gateway/note.md","content":"note\n","expected_sha256":"absent","request_key":"gw-write"}),
            if auto { json!({"/result/isError":false}) } else { refused.clone() }).await;
        assert_eq!(
            std::fs::read_to_string(p.0.join(".cortex/gateway/note.md"))
                .ok()
                .as_deref(),
            auto.then_some("note\n"),
            "{access}"
        );
        call(
            &d,
            "project_read",
            json!({"path":".cortex/gateway/note.md"}),
            if auto {
                json!({"/result/isError":false})
            } else {
                refused.clone()
            },
        )
        .await;
        call(
            &d,
            "project_read",
            json!({"path":".git/HEAD"}),
            json!({"/result/isError":false}),
        )
        .await;
        // The fixture uses the Dev store; this release-channel path has no
        // database. Exercise the filename policy without touching an open store.
        assert!(!p.0.join(".cortex/cortex.sqlite3").exists());
        let journal = ".cortex/cortex.sqlite3-journal";
        let journal_reply =
            json!({"/result/isError":true,"/result/structuredContent/code":"cortex_live_store"});
        call(&d, "project_write", json!({"path":journal,"content":"x","expected_sha256":"absent","request_key":"gw-live"}),
            journal_reply).await;
        assert!(!p.0.join(journal).exists());
        std::fs::write(p.0.join(journal), "sealed fixture").unwrap();
        use sha2::{Digest, Sha256};
        call(&d, "project_delete", json!({"path":journal,"expected_sha256":format!("{:x}", Sha256::digest(b"sealed fixture")),"request_key":"gw-live-delete"}),
            json!({"/result/isError":true,"/result/structuredContent/code":"private_or_invalid_path"})).await;
        assert_eq!(
            std::fs::read_to_string(p.0.join(journal)).unwrap(),
            "sealed fixture"
        );
        // A Git control file and credential files (by name, in any directory) are
        // decided the same way for gateway writes; reading a credential file and
        // writing ordinary source that merely mentions a token need no decision.
        call(&d, "project_write", json!({"path":".git/qa-note","content":"1\n","expected_sha256":"absent","request_key":"gw-git"}),
            if auto { json!({"/result/isError":false}) } else { refused.clone() }).await;
        assert_eq!(
            std::fs::read_to_string(p.0.join(".git/qa-note"))
                .ok()
                .as_deref(),
            auto.then_some("1\n"),
            "{access}"
        );
        call(&d, "project_write", json!({"path":"config/.env.production","content":"QA=1\n","expected_sha256":"absent","request_key":"gw-env"}),
            if auto { json!({"/result/isError":false}) } else { refused.clone() }).await;
        assert_eq!(
            std::fs::read_to_string(p.0.join("config/.env.production"))
                .ok()
                .as_deref(),
            auto.then_some("QA=1\n"),
            "{access}"
        );
        std::fs::create_dir_all(p.0.join("app")).unwrap();
        std::fs::write(p.0.join("app/.env"), "SAMPLE=1\n").unwrap();
        call(
            &d,
            "project_read",
            json!({"path":"app/.env"}),
            json!({"/result/isError":false}),
        )
        .await;
        call(&d, "project_edit", json!({"path":"app/.env","edits":[{"old_string":"SAMPLE=1\n","new_string":"SAMPLE=1\nQA=2\n"}],"request_key":"gw-env-edit"}),
            if auto { json!({"/result/isError":false}) } else { refused.clone() }).await;
        assert_eq!(
            std::fs::read_to_string(p.0.join("app/.env")).unwrap(),
            if auto {
                "SAMPLE=1\nQA=2\n"
            } else {
                "SAMPLE=1\n"
            },
            "{access}"
        );
        call(&d, "project_write", json!({"path":"src/token.rs","content":"pub fn token() {}\n","expected_sha256":"absent","request_key":"gw-source"}),
            json!({"/result/isError":false})).await;
        // An absolute host path is the gateway's only read outside the project; it
        // gets the table every native read gets. Inside the project: no decision.
        // Outside: Guarded asks (no owner client here, so refused), Development
        // and Auto allow, recorded.
        let inside_abs = p.0.join("inside-abs.txt");
        std::fs::write(&inside_abs, "inside\n").unwrap();
        call(
            &d,
            "project_read",
            json!({"path":inside_abs}),
            json!({"/result/isError":false}),
        )
        .await;
        // Outside the project and outside every Git work tree: a Git-ignored directory
        // (for example a TMPDIR below the checkout's `.tmp`) lists no files, so the
        // outside search below would find nothing.
        let outside_dir = scratch::scratch_parent()
            .join(format!("cortex-host-read-{access}-{}", std::process::id()));
        std::fs::create_dir_all(&outside_dir).unwrap();
        let outside_file = outside_dir.join("outside.txt");
        std::fs::write(&outside_file, "outside\n").unwrap();
        call(
            &d,
            "project_read",
            json!({"path":outside_file}),
            if access == "guarded" {
                refused.clone()
            } else {
                json!({"/result/isError":false})
            },
        )
        .await;
        // Search follows the same table: the project is searched without a decision,
        // a path outside asks in Guarded.
        std::fs::write(p.0.join("found-here.txt"), "needle-in-project\n").unwrap();
        call(
            &d,
            "project_search",
            json!({"pattern":"needle-in-project","literal":true}),
            json!({"/result/isError":false,"/result/structuredContent/count":1}),
        )
        .await;
        call(
            &d,
            "project_glob",
            json!({"pattern":"found-*.txt"}),
            json!({"/result/isError":false,"/result/structuredContent/count":1}),
        )
        .await;
        call(
            &d,
            "project_search",
            json!({"pattern":"outside","path":outside_dir}),
            if access == "guarded" {
                refused.clone()
            } else {
                json!({"/result/isError":false,"/result/structuredContent/count":1})
            },
        )
        .await;
        // An image at an absolute path inside the project comes back as an image block.
        let shot = p.0.join("inside-abs.png");
        std::fs::write(
            &shot,
            [b"\x89PNG\r\n\x1a\n".as_slice(), &[0u8; 16]].concat(),
        )
        .unwrap();
        call(&d, "project_read", json!({"path":shot}),
            json!({"/result/isError":false,"/result/content/1/type":"image","/result/content/1/mimeType":"image/png"})).await;
        std::fs::remove_dir_all(&outside_dir).unwrap();
        let host_reads: Vec<(String, bool, String)> = s.read(|db| {
            let mut q = db.prepare("SELECT json_extract(payload_json,'$.rule'),json_extract(payload_json,'$.allowed'),json_extract(payload_json,'$.decider')
                FROM runtime_events WHERE type='NATIVE_PROTECTED_PATH_DECIDED' AND json_extract(payload_json,'$.path') LIKE '/%' ORDER BY id")?;
            let rows = q.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.collect::<Result<Vec<_>, _>>()?;
            Ok(rows)
        }).unwrap();
        assert_eq!(
            host_reads,
            vec![
                match access {
                    "guarded" => (
                        "outside_read".to_owned(),
                        false,
                        "no_owner_client".to_owned()
                    ),
                    "development" => (
                        "outside_read".to_owned(),
                        true,
                        "mode:development".to_owned()
                    ),
                    _ => ("auto_outside_read".to_owned(), true, "mode:auto".to_owned()),
                };
                2
            ],
            "{access}"
        );
        let decided: Vec<(String, bool, String)> = s.read(|db| {
            let mut q = db.prepare("SELECT json_extract(payload_json,'$.rule'),json_extract(payload_json,'$.allowed'),json_extract(payload_json,'$.decider')
                FROM runtime_events WHERE type='NATIVE_PROTECTED_PATH_DECIDED' AND json_extract(payload_json,'$.path') NOT LIKE '/%' ORDER BY id")?;
            let rows = q.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.collect::<Result<Vec<_>, _>>()?;
            Ok(rows)
        }).unwrap();
        let asked = if auto {
            ("cortex_private".to_owned(), true, "mode:auto".to_owned())
        } else {
            (
                "cortex_private".to_owned(),
                false,
                "no_owner_client".to_owned(),
            )
        };
        let rule = |rule: &str| (rule.to_owned(), asked.1, asked.2.clone());
        let journal_decision = ("cortex_live_store".into(), false, "runtime".into());
        assert_eq!(
            decided,
            vec![
                asked.clone(),
                asked.clone(),
                journal_decision,
                rule("control_target"),
                rule("credential"),
                rule("credential")
            ],
            "{access}"
        );
        d.shutdown().await.unwrap();
        drop(s);
        close(h).await;
    }
    // No restricted mode offered: the read-only session does not start.
    for engine in [EngineKind::Codex, EngineKind::Claude] {
        let p = Project::new();
        std::fs::write(p.0.join("no-restricted-modes"), "").unwrap();
        let h = p.host().await;
        let o = h
            .create("t".into(), "Review".into(), "owner".into())
            .await
            .unwrap();
        let s = p.store();
        s.write(|db| {
            db.execute("UPDATE runtime_tasks SET state='REVIEWING',revision=1 WHERE task_id='t'", [])?;
            db.execute("INSERT INTO runtime_nodes VALUES ('t',1,'n','worker-code-reviewer','Review','[]','[\"src\"]','review','running','a',NULL)", [])?;
            cortex_core::access::switch_tx(db, "t", "auto", "fixture", "acp_set_mode")
        })
        .unwrap();
        let mut route = p.route();
        route.launch.engine = engine;
        assert!(h
            .dispatch(
                "t".into(),
                o,
                SessionRole::Worker {
                    assignment: "a".into()
                },
                route
            )
            .await
            .is_err());
        let failure: Value = serde_json::from_str(&s.read(|db| Ok(db.query_row(
            "SELECT payload_json FROM runtime_events WHERE type='NATIVE_SESSION_START_FAILED' ORDER BY id DESC LIMIT 1",
            [], |r| r.get::<_, String>(0))?)).unwrap()).unwrap();
        assert_eq!(
            (failure["phase"].as_str(), failure["error"].as_str()),
            (Some("access_mode"), Some("restricted_mode_unavailable")),
            "{engine:?}"
        );
        // The deterministic refusal holds the connection out of route selection, so the
        // next start goes to a compatible route instead of repeating it here.
        let holds: Vec<Value> = s
            .read(|db| {
                let mut q = db.prepare(
                    "SELECT payload_json FROM runtime_events WHERE type='ROUTE_UNAVAILABLE'",
                )?;
                let rows = q
                    .query_map([], |r| r.get::<_, String>(0))?
                    .collect::<Result<Vec<_>, _>>()?;
                Ok(rows)
            })
            .unwrap()
            .iter()
            .map(|raw| serde_json::from_str(raw).unwrap())
            .collect();
        assert_eq!(holds.len(), 1, "{engine:?}: {holds:?}");
        assert_eq!(holds[0]["reason"], "restricted_mode_unavailable");
        assert!(holds[0]["connection_id"].is_string() && holds[0]["expires_at"].is_string());
        let configured: i64 = s
            .read(|db| {
                Ok(db.query_row(
                    "SELECT count(*) FROM runtime_events WHERE type='NATIVE_ACCESS_MODE_CONFIRMED'",
                    [],
                    |r| r.get(0),
                )?)
            })
            .unwrap();
        assert_eq!(configured, 0);
        drop(s);
        close(h).await;
    }
}
/// The configured-session record carries the engine's own name for the model: an alias such as
/// `default` reads with the concrete model its entry describes.
async fn engine_model_name_is_recorded_with_the_configured_session() {
    for (model, label) in [
        ("default", Some("Default (Opus 5.5)")),
        ("fixture-model", Some("Fixture")),
    ] {
        let p = Project::new();
        std::fs::write(p.0.join("model-alias"), "").unwrap();
        let h = p.host().await;
        let o = h
            .create("t".into(), "Work".into(), "owner".into())
            .await
            .unwrap();
        let s = p.store();
        s.write(|db| {
            db.execute("UPDATE runtime_tasks SET state='EXECUTING',revision=1 WHERE task_id='t'", [])?;
            db.execute("INSERT INTO runtime_nodes VALUES ('t',1,'n','worker-backend-dev','Work','[]','[\"src\"]','execution','running','a',NULL)", [])?;
            Ok(())
        })
        .unwrap();
        let mut route = p.route();
        route.model = model.into();
        let d = h
            .dispatch(
                "t".into(),
                o,
                SessionRole::Worker {
                    assignment: "a".into(),
                },
                route,
            )
            .await
            .unwrap();
        let payload: Value = serde_json::from_str(&s.read(|db| Ok(db.query_row(
            "SELECT payload_json FROM runtime_events WHERE type='NATIVE_SESSION_CONFIGURED' ORDER BY id DESC LIMIT 1",
            [], |r| r.get::<_, String>(0))?)).unwrap()).unwrap();
        assert_eq!(payload["model"], model);
        assert_eq!(payload["model_label"].as_str(), label, "{model}: {payload}");
        d.shutdown().await.unwrap();
        drop(s);
        close(h).await;
    }
}
async fn coordinator_session_after_pause_and_host_restart(load_behavior: &str) {
    let missing = load_behavior == "missing";
    let transient = load_behavior == "transient";
    let p = Project::new();
    for (name, contents) in [
        ("load-session.txt", load_behavior),
        ("record-loads", ""),
        ("record-session-opens", ""),
        ("record-prompts", ""),
    ] {
        std::fs::write(p.0.join(name), contents).unwrap();
    }
    let h = p.host().await;
    let o = h
        .create("t".into(), "Goal".into(), "owner".into())
        .await
        .unwrap();
    p.store()
        .write(|db| {
            let root = p.0.to_str().unwrap();
            db.execute("INSERT INTO workspace_projects VALUES ('wp',?,'owner','now',1)", [root])?;
            db.execute("INSERT INTO workspace_tasks(task_id,project_id,description,execution_id,created_at) VALUES ('wt','wp','Goal','we','now')", [])?;
            db.execute("INSERT INTO acp_host_sessions VALUES ('host',?,'t','{\"name\":\"cortex-native\"}','{}','[]','now',NULL)", [root])?;
            db.execute("INSERT INTO workspace_executions VALUES ('we','wt','t','host',?,1,'now')", [o.epoch])?;
            cortex_core::lifecycle::event_tx(
                db, "t", "NATIVE_TASK_SETTINGS", json!({"settings":{"language":"ru"}}),
            )?;
            Ok(())
        })
        .unwrap();
    let d = h
        .dispatch("t".into(), o.clone(), SessionRole::Coordinator, p.route())
        .await
        .unwrap();
    assert_eq!(
        d.prompt("First live coordinator input")
            .await
            .unwrap()
            .stop_reason,
        "end_turn"
    );
    h.owner_action(
        "t".into(),
        o.clone(),
        "pause".into(),
        RuntimeAction::Pause {
            resume: false,
            expected_version: 0,
        },
    )
    .await
    .unwrap();
    assert_eq!(h.state("t".into()).await.unwrap(), TaskState::Paused);
    d.shutdown().await.unwrap();
    close(h).await;

    let h = p.host().await;
    let s = p.store();
    assert_eq!(h.state("t".into()).await.unwrap(), TaskState::Paused);
    let version = s.write(|db| domain::pause_version_tx(db, "t")).unwrap();
    h.owner_action(
        "t".into(),
        o.clone(),
        "resume".into(),
        RuntimeAction::Pause {
            resume: true,
            expected_version: version,
        },
    )
    .await
    .unwrap();
    let mut resumed_route = p.route();
    if transient {
        resumed_route.model = "fixture-other".into();
        resumed_route
            .instructions
            .push_str(" Updated binding after upgrade.");
    }
    let d = h
        .dispatch("t".into(), o, SessionRole::Coordinator, resumed_route)
        .await
        .unwrap();
    assert_eq!(
        d.prompt("Second live coordinator input")
            .await
            .unwrap()
            .stop_reason,
        "end_turn"
    );
    d.shutdown().await.unwrap();

    let read_log = |name| -> Vec<Value> {
        std::fs::read_to_string(p.0.join(name))
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    };
    // The fixture reuses its first local id in each process, so id equality alone
    // would also pass if the replacement process silently started a fresh session.
    let opens = read_log("session-open-log.jsonl");
    let loads = read_log("load-log.jsonl");
    let prompts = read_log("prompt-log.jsonl");
    assert_eq!(opens.len(), if missing { 2 } else { 1 }, "{opens:?}");
    assert_eq!(loads.len(), if transient { 2 } else { 1 }, "{loads:?}");
    for load in loads {
        assert_eq!(load["session"], opens[0]["session"]);
    }
    assert_eq!(prompts.len(), 2, "{prompts:?}");
    let full = "Cortex retained-state recovery capsule.";
    assert!(prompts[0]["prompt"].to_string().contains(full));
    let second = prompts[1]["prompt"].to_string();
    assert_eq!(second.contains(full), missing, "{second}");
    if !missing {
        assert!(second.contains("Continue"), "{second}");
        assert_eq!(second.contains("Updated binding after upgrade."), transient);
    }
    for (prompt, input) in prompts.iter().zip([
        "First live coordinator input",
        "Second live coordinator input",
    ]) {
        assert_eq!(prompt["session"], opens[0]["session"]);
        let content = prompt["prompt"].to_string();
        assert!(content.contains(input), "{prompt}");
        for replayed in ["earlier brief", "earlier answer", "touch replay-effect"] {
            assert!(!content.contains(replayed), "{prompt}");
        }
    }
    let (path_event, path, notices, waits): (i64, String, Vec<String>, i64) = s
        .read(|db| {
            let (event, path) = db.query_row(
                "SELECT id,payload_json FROM runtime_events WHERE task_id='t' AND type='COORDINATOR_SESSION_PATH' ORDER BY id DESC LIMIT 1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?;
            let mut rows = db.prepare(
                "SELECT session_id,seq,update_json FROM host_updates WHERE session_id='host' AND json_valid(update_json) AND json_extract(update_json,'$.sessionUpdate')='workspace_coordinator_session_recovered'",
            )?;
            let mut notices = Vec::new();
            let mut rows = rows.query([])?;
            while let Some(row) = rows.next()? {
                notices.push(history_body(db, row, "update")?);
            }
            let waits = db.query_row(
                "SELECT count(*) FROM runtime_events WHERE task_id='t' AND type='COORDINATOR_SESSION_WAITING' AND json_extract(payload_json,'$.reason')='load_refused'",
                [],
                |row| row.get(0),
            )?;
            Ok((event, path, notices, waits))
        })
        .unwrap();
    let path: Value = serde_json::from_str(&path).unwrap();
    assert_eq!(waits, if transient { 1 } else { 0 });
    if transient {
        assert_eq!(path["previous_model"], "fixture-model", "{path}");
        assert_eq!(path["model"], "fixture-other", "{path}");
    }
    if missing {
        assert_eq!(path["path"], "fresh", "{path}");
        assert_eq!(path["reason"], "session_not_found", "{path}");
        assert_eq!(notices.len(), 1, "{notices:?}");
        let notice: Value = serde_json::from_str(&notices[0]).unwrap();
        assert_eq!(notice["noticeEventId"], path_event.to_string());
        assert!(notice["text"].as_str().unwrap().starts_with("Движок не нашёл"));
    } else {
        assert_eq!(path["path"], "resumed", "{path}");
        assert_eq!(path["replayed_updates"], 3, "{path}");
        assert!(notices.is_empty(), "{notices:?}");
    }
    assert_eq!(path["replayed_requests"], 0, "{path}");
    assert_eq!(path["replay_executed"], 0, "{path}");
    assert!(!p.0.join("replay-effect").exists());
    drop(s);
    close(h).await;
}

async fn worker_reports_continue_the_main_session_one_page_at_a_time() {
    use cortex_core::lifecycle::worker_results;
    let p = Project::new();
    std::fs::write(p.0.join("load-session.txt"), "ok").unwrap();
    std::fs::write(p.0.join("record-loads"), "").unwrap();
    let h = p.host().await;
    let o = h
        .create("t".into(), "Work".into(), "owner".into())
        .await
        .unwrap();
    let s = p.store();
    // Fixture processes reuse their local first session ID. Give workers a
    // different engine so the coordinator history remains unambiguous.
    let mut route = p.route();
    route.launch.engine = EngineKind::Claude;
    eprintln!("worker results: coordinator");
    let first = h
        .dispatch(
            "t".into(),
            o.clone(),
            SessionRole::Coordinator,
            route.clone(),
        )
        .await
        .unwrap();
    first.prompt("Inspect independent work").await.unwrap();
    first.shutdown().await.unwrap();
    s.write(|db| {
        db.execute("UPDATE runtime_tasks SET state='EXECUTING',revision=1 WHERE task_id='t'", [])?;
        for id in ["a", "b", "c"] {
            db.execute("INSERT INTO runtime_nodes VALUES ('t',1,?1,'worker-backend-dev','Work','[]',json_array(?1),'execution','running',?1,NULL)", [id])?;
        }
        Ok(())
    }).unwrap();
    let worker = |id: &str| SessionRole::Worker {
        assignment: id.to_owned(),
    };
    let result = |id: &str| {
        json!({"request_key":format!("result-{id}"),"report":format!("# Report for {id}"),
        "summary":format!("Inspected branch {id}"),"checks":[{"name":"paid desktop check","outcome":"not_run",
            "blocker":"paid live check not requested by the owner"}]})
    };
    eprintln!("worker results: first worker");
    let a = h
        .dispatch("t".into(), o.clone(), worker("a"), p.route())
        .await
        .unwrap();
    eprintln!("worker results: first report");
    submit_result(&h, &a, "t", &o, "a", result("a")).await;
    a.shutdown().await.unwrap();
    eprintln!("worker results: second worker");
    let b = h
        .dispatch("t".into(), o.clone(), worker("b"), p.route())
        .await
        .unwrap();
    // Final execution results are consumed by the ordinary phase boundary.
    // Keep an independent worker active throughout both mid-batch turns.
    let c = h.dispatch("t".into(), o.clone(), worker("c"), p.route()).await.unwrap();
    let pending = || s.read(|db| worker_results::pending(db, "t", 1)).unwrap();
    let page = pending().unwrap();
    let role = |page: &worker_results::Batch| SessionRole::WorkerResults {
        revision: 1,
        after: page.after,
        through: page.through,
    };
    eprintln!("worker results: first results channel");
    let d = h
        .dispatch("t".into(), o.clone(), role(&page), route.clone())
        .await
        .unwrap();
    eprintln!("worker results: concurrent dispatch");
    assert!(matches!(
        h.dispatch("t".into(), o.clone(), role(&page), route.clone())
            .await,
        Err(cortex_core::CoreError::Refused(
            "session_already_provisioned"
        ))
    ));
    // A report published between opening the channel and replying must not
    // be acknowledged by the first channel's end_turn.
    eprintln!("worker results: refusal");
    assert_eq!(
        d.prompt("fixture-usage-refusal").await.unwrap().stop_reason,
        "refusal"
    );
    assert_eq!(pending().unwrap().after, page.after);
    eprintln!("worker results: second report");
    submit_result(&h, &b, "t", &o, "b", result("b")).await;
    b.shutdown().await.unwrap();
    std::fs::write(p.0.join("record-prompts"), "").unwrap();
    eprintln!("worker results: first page");
    let prompt = call(
        "__fixture_pipelined_calls",
        json!({
            "sequential":true, "calls":[{"id":"plan","tool":"plan_submit","arguments":{},
                "expect":{"/error/data/code":"tool_not_offered"}}],
            "reports":page.reports,"source":worker_results::source(page.through)
        }),
    );
    assert_eq!(d.prompt(&prompt).await.unwrap().stop_reason, "end_turn");
    d.shutdown().await.unwrap();
    eprintln!("worker results: second page");
    let second = pending().unwrap();
    assert_eq!(second.after, page.through);
    assert_eq!(second.reports.len(), 1);
    assert_eq!(second.reports[0]["assignment_ref"], "b");
    let trace = std::fs::read_to_string(p.0.join("prompt-log.jsonl")).unwrap();
    let recorded: Value = serde_json::from_str(trace.lines().last().unwrap()).unwrap();
    let wire = recorded["prompt"].to_string();
    assert!(wire.contains(page.reports[0]["report_ref"].as_str().unwrap()));
    assert!(!wire.contains(second.reports[0]["report_ref"].as_str().unwrap()));
    assert!(!wire.contains("Cortex retained-state recovery capsule."));
    let d = h
        .dispatch("t".into(), o.clone(), role(&second), route)
        .await
        .unwrap();
    d.prompt(
        &json!({"reports":second.reports,"source":worker_results::source(second.through)})
            .to_string(),
    )
    .await
    .unwrap();
    d.shutdown().await.unwrap();
    assert!(pending().is_none());
    assert_eq!(
        std::fs::read_to_string(p.0.join("load-log.jsonl"))
            .unwrap()
            .lines()
            .count(),
        2
    );
    submit_result(&h, &c, "t", &o, "c", result("c")).await;
    c.shutdown().await.unwrap();
    assert!(pending().is_none());
    eprintln!("worker results: closing host");
    drop(s);
    close(h).await;
}

async fn technical_recovery_shares_history_but_only_its_decision_is_offered() {
    use cortex_core::lifecycle::automatic::{self, ConsultationAdmission, ConsultationDecision};
    let p = Project::new();
    for (name, value) in [
        ("load-session.txt", "ok"),
        ("record-loads", ""),
        ("record-session-opens", ""),
    ] {
        std::fs::write(p.0.join(name), value).unwrap();
    }
    let h = p.host().await;
    let o = h
        .create("t".into(), "Goal".into(), "owner".into())
        .await
        .unwrap();
    let s = p.store();
    let first = h
        .dispatch("t".into(), o.clone(), SessionRole::Coordinator, p.route())
        .await
        .unwrap();
    first.prompt("Inspect the checkout").await.unwrap();
    assert_eq!(
        s.read(|db| automatic::require_processes_gone(db, "t"))
            .unwrap_err()
            .code(),
        "lost_worker_termination_unconfirmed"
    );
    first.shutdown().await.unwrap();
    let (event, request) = s
        .write(|db| {
            domain::stop_tx(db, "t", "project_unobservable_too_many_paths")?;
            let event = automatic::owed(db, "t")?.unwrap().event;
            let ConsultationAdmission::Run(admission) =
                automatic::admit_consultation_tx(db, "t", event)?
            else {
                panic!("recovery was not admitted")
            };
            Ok((event, format!("stop:{event}:{admission}")))
        })
        .unwrap();
    let recovery = h
        .dispatch(
            "t".into(),
            o.clone(),
            SessionRole::TechnicalRecovery {
                request: request.clone(),
                action: "retry".into(),
            },
            p.route(),
        )
        .await
        .unwrap();
    let decide = cortex_core::channels::TECHNICAL_RECOVERY_TOOL;
    let forbidden = |name| {
        json!({"id":name,"tool":name,"arguments":{},
        "expect":{"/error/data/code":"tool_not_offered"}})
    };
    let turn = recovery.prompt(&call("__fixture_pipelined_calls", json!({
        "sequential":true, "calls":[forbidden("plan_submit"),forbidden("command_run"),
            {"id":"decision","tool":decide,"arguments":{"decision":"retry",
            "reason":"Recheck the corrected checkout observation and assign the remaining work."},
            "expect":{"/result/structuredContent/recorded":true}}]
    }))).await.unwrap();
    assert_eq!(turn.stop_reason, "end_turn");
    recovery.shutdown().await.unwrap();
    s.write(|db| {
        assert_eq!(
            cortex_core::channels::technical_recovery_decision(db, "t", &request)?.as_deref(),
            Some("retry")
        );
        automatic::finish_consultation_tx(db, "t", event, ConsultationDecision::Retry)?;
        let pending = automatic::owed(db, "t")?.unwrap();
        assert!(automatic::resume_tx(db, "t", pending.event)?.is_some());
        assert_eq!(domain::task_tx(db, "t")?.0, TaskState::Planning);
        Ok(())
    })
    .unwrap();
    let next = h
        .dispatch("t".into(), o, SessionRole::Coordinator, p.route())
        .await
        .unwrap();
    let turn = next
        .prompt(&call(
            "__fixture_pipelined_calls",
            json!({
                "sequential":true, "calls":[forbidden(decide)]
            }),
        ))
        .await
        .unwrap();
    assert_eq!(turn.stop_reason, "end_turn");
    next.shutdown().await.unwrap();
    let opens = std::fs::read_to_string(p.0.join("session-open-log.jsonl")).unwrap();
    let loads = std::fs::read_to_string(p.0.join("load-log.jsonl")).unwrap();
    assert_eq!(opens.lines().count(), 1);
    assert_eq!(loads.lines().count(), 2);
    let session = serde_json::from_str::<Value>(opens.trim()).unwrap()["session"].clone();
    for load in loads.lines() {
        assert_eq!(
            serde_json::from_str::<Value>(load).unwrap()["session"],
            session
        );
    }
    s.read(|db| {
        let links: i64 = db.query_row(
            "SELECT count(*) FROM runtime_events c JOIN runtime_events r ON r.task_id=c.task_id
             AND r.type='TECHNICAL_RECOVERY_CHANNEL'
             WHERE c.task_id='t' AND c.type='COORDINATOR_SESSION_RESUME_CLAIMED'
             AND json_extract(r.payload_json,'$.channel_id') IN (
                 json_extract(c.payload_json,'$.from_channel_id'), json_extract(c.payload_json,'$.channel_id'))",
            [], |r| r.get(0),
        )?;
        assert_eq!(links, 2, "recovery must be both a successor and the next predecessor");
        Ok(())
    }).unwrap();
    drop(s);
    close(h).await;
}

// Continuing an earlier engine session (`session/load`) instead of starting a new one.
struct Resumable {
    p: Project,
    h: NativeHost,
    o: cortex_core::ownership::OwnerEpoch,
    s: Store,
}
/// Node `n` runs as assignment `a` in the fake engine's first process, then ends.
async fn resumable_first_worker(load: Option<&str>) -> Resumable {
    let p = Project::new();
    if let Some(load) = load {
        std::fs::write(p.0.join("load-session.txt"), load).unwrap();
    }
    std::fs::write(p.0.join("record-loads"), "").unwrap();
    let h = p.host().await;
    let o = h
        .create("t".into(), "Work".into(), "owner".into())
        .await
        .unwrap();
    let s = p.store();
    s.write(|db| {
        db.execute("UPDATE runtime_tasks SET state='EXECUTING',revision=1 WHERE task_id='t'", [])?;
        db.execute("INSERT INTO runtime_nodes VALUES ('t',1,'n','worker-backend-dev','Work','[]','[\"src\"]','execution','running','a',NULL)", [])?;
        Ok(())
    })
    .unwrap();
    let d = h
        .dispatch(
            "t".into(),
            o.clone(),
            SessionRole::Worker {
                assignment: "a".into(),
            },
            p.route(),
        )
        .await
        .unwrap();
    d.shutdown().await.unwrap();
    Resumable { p, h, o, s }
}
impl Resumable {
    /// The node is retried as assignment `b` (or a second node `m` is started when
    /// `retry` is `None`), the engine process is new, and the recorded path is returned.
    async fn second(&self, retry: Option<Value>, route: SessionRoute) -> Value {
        self.s
            .write(|db| {
                match &retry {
                    Some(retry) => {
                        db.execute("UPDATE runtime_nodes SET status='failed' WHERE node_id='n'", [])?;
                        cortex_core::lifecycle::event_tx(db, "t", "ASSIGNMENT_RETRIED", retry.clone())?;
                        db.execute("UPDATE runtime_nodes SET assignment_ref='b',status='running' WHERE node_id='n'", [])?;
                    }
                    None => {
                        db.execute("UPDATE runtime_nodes SET status='completed' WHERE node_id='n'", [])?;
                        db.execute("INSERT INTO runtime_nodes VALUES ('t',1,'m','worker-backend-dev','Work','[]','[\"src/api\"]','execution','running','b',NULL)", [])?;
                    }
                }
                Ok(())
            })
            .unwrap();
        let d = self
            .h
            .dispatch(
                "t".into(),
                self.o.clone(),
                SessionRole::Worker {
                    assignment: "b".into(),
                },
                route,
            )
            .await
            .unwrap();
        d.shutdown().await.unwrap();
        let raw: String = self
            .s
            .read(|db| {
                Ok(db.query_row(
                    "SELECT payload_json FROM runtime_events WHERE type='NATIVE_SESSION_PATH' AND json_extract(payload_json,'$.assignment')='b'",
                    [],
                    |r| r.get(0),
                )?)
            })
            .unwrap();
        serde_json::from_str(&raw).unwrap()
    }
    fn loads(&self) -> Vec<Value> {
        std::fs::read_to_string(self.p.0.join("load-log.jsonl"))
            .unwrap_or_default()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }
    fn sessions(&self) -> Vec<Value> {
        self.s
            .read(|db| {
                let mut stmt = db.prepare("SELECT payload_json FROM runtime_events WHERE type='NATIVE_SESSION_CONFIGURED' ORDER BY id")?;
                let rows = stmt.query_map([], |r| r.get::<_, String>(0))?.collect::<Result<Vec<_>, _>>()?;
                Ok(rows.iter().map(|r| serde_json::from_str(r).unwrap()).collect())
            })
            .unwrap()
    }
    async fn close(self) {
        drop(self.s);
        close(self.h).await;
    }
}
fn infra() -> Value {
    json!({"node":"n","revision":1,"previous_assignment":"a","failure_class":"owner_paused"})
}
async fn worker_attempts_continue_the_saved_engine_session_when_it_is_safe() {
    // An interrupted node is retried in the same kept copy and the engine advertises
    // loadSession: the new process loads the saved session; its history is replayed
    // to a reader that only counts it, and the new attempt has its own channel.
    let t = resumable_first_worker(Some("ok")).await;
    let path = t.second(Some(infra()), t.p.route()).await;
    assert_eq!(path["path"], "resumed", "{path}");
    assert_eq!(
        (
            path["kind"].as_str(),
            path["reason"].as_str(),
            path["from_assignment"].as_str()
        ),
        (Some("retry_checkpoint"), Some("resumed"), Some("a"))
    );
    assert_eq!(
        (
            path["replayed_updates"].as_u64(),
            path["replayed_requests"].as_u64()
        ),
        (Some(3), Some(0))
    );
    assert_eq!(path["replay_executed"], 0);
    assert_eq!(path["load_supported"], true);
    let loads = t.loads();
    assert_eq!(loads.len(), 1);
    assert_eq!(loads[0]["session"], "fixture-1");
    assert_eq!(
        loads[0]["servers"], 1,
        "relays are supplied fresh to the load"
    );
    let sessions = t.sessions();
    assert_eq!(sessions.len(), 2);
    assert_eq!(sessions[1]["session"], sessions[0]["session"]);
    assert_ne!(sessions[1]["channel_id"], sessions[0]["channel_id"]);
    // The earlier attempt's channel is revoked; replay ran no command and made no request.
    let (revoked, commands): (bool, i64) =
        t.s.read(|db| {
            Ok((
                db.query_row(
                    "SELECT revoked_at IS NOT NULL FROM trusted_channels WHERE channel_id=?",
                    [sessions[0]["channel_id"].as_str().unwrap()],
                    |r| r.get(0),
                )?,
                db.query_row(
                    "SELECT count(*) FROM runtime_events WHERE type LIKE 'NATIVE_COMMAND%'",
                    [],
                    |r| r.get(0),
                )?,
            ))
        })
        .unwrap();
    assert!(revoked);
    assert_eq!(commands, 0);
    assert!(!t.p.0.join("replay-effect").exists());
    // The claim is recorded once and the saved session is not continued again.
    let claims: i64 =
        t.s.read(|db| {
            Ok(db.query_row(
                "SELECT count(*) FROM runtime_events WHERE type='NATIVE_SESSION_RESUME_CLAIMED'",
                [],
                |r| r.get(0),
            )?)
        })
        .unwrap();
    assert_eq!(claims, 1);
    t.close().await;

    // An engine that does not advertise loadSession starts fresh.
    let t = resumable_first_worker(None).await;
    let path = t.second(Some(infra()), t.p.route()).await;
    assert_eq!(
        (
            path["path"].as_str(),
            path["reason"].as_str(),
            path["load_supported"].clone()
        ),
        (Some("fresh"), Some("load_unsupported"), json!(false))
    );
    assert!(t.loads().is_empty());
    t.close().await;

    // A load the engine refuses falls back to a fresh session in the same process.
    let t = resumable_first_worker(Some("fail")).await;
    let path = t.second(Some(infra()), t.p.route()).await;
    assert_eq!(
        (path["path"].as_str(), path["reason"].as_str()),
        (Some("fresh"), Some("load_refused")),
        "{path}"
    );
    assert_eq!(t.loads().len(), 1);
    assert_eq!(t.sessions().len(), 2);
    t.close().await;

    // A quality failure starts fresh with no load at all.
    let t = resumable_first_worker(Some("ok")).await;
    let path = t.second(Some(json!({"node":"n","revision":1,"previous_assignment":"a","failure_class":"result_refused"})), t.p.route()).await;
    assert_eq!(
        (path["path"].as_str(), path["reason"].as_str()),
        (Some("fresh"), Some("quality_failure"))
    );
    assert!(t.loads().is_empty());
    t.close().await;

    // A changed route (model) forces a fresh session.
    let t = resumable_first_worker(Some("ok")).await;
    let mut route = t.p.route();
    route.model = "fixture-other".into();
    let path = t.second(Some(infra()), route).await;
    assert_eq!(
        (path["path"].as_str(), path["reason"].as_str()),
        (Some("fresh"), Some("route_changed"))
    );
    // The fresh session starts from a compact handoff of the session it could not continue.
    assert_eq!(
        (path["seed"].as_str(), path["handoff_from"].as_str()),
        (Some("compact_handoff"), Some("a")),
        "{path}"
    );
    assert!(t.loads().is_empty());
    t.close().await;

    // A node repaired after its own review continues the producer's session.
    let t = resumable_first_worker(Some("ok")).await;
    let path = t.second(Some(json!({"node":"n","revision":1,"previous_assignment":"a","reason":"node_review_changes_requested"})), t.p.route()).await;
    assert_eq!(
        (path["path"].as_str(), path["kind"].as_str()),
        (Some("resumed"), Some("review_repair")),
        "{path}"
    );
    t.close().await;

    // The next node with overlapping paths continues a small session, never a large one.
    for (tokens, expected, reason) in [
        (30_000, "resumed", "resumed"),
        (900_000, "fresh", "context_too_large"),
    ] {
        let t = resumable_first_worker(Some("ok")).await;
        t.s.write(|db| {
            db.execute("INSERT INTO usage_records(id,task_id,attempt_id,engine_session_ref,call_sequence,basis,tokens_json,created_at)
                VALUES ('u','t','x','native:x:fixture-1',1,'engine_reported',?,'2026-12-10T00:00:00Z')",
                [json!({"totalTokens":30_000_000,"contextUsed":tokens}).to_string()])?;
            Ok(())
        }).unwrap();
        let path = t.second(None, t.p.route()).await;
        assert_eq!(
            (path["path"].as_str(), path["reason"].as_str()),
            (Some(expected), Some(reason)),
            "{path}"
        );
        if expected == "resumed" {
            assert_eq!(path["kind"], "same_role_node");
            assert!(path.get("seed").is_none(), "{path}");
        } else {
            // Too large to load: a fresh session seeded with the compact handoff.
            assert_eq!(
                (path["seed"].as_str(), path["handoff_from"].as_str()),
                (Some("compact_handoff"), Some("a")),
                "{path}"
            );
        }
        t.close().await;
    }

    // A next node whose plan selected other competency modules (same profile, route and
    // checkout) still continues the session: only the stable instructions are compared,
    // and the new modules travel in the brief.
    let t = resumable_first_worker(Some("ok")).await;
    t.s.write(|db| {
        db.execute("INSERT INTO usage_records(id,task_id,attempt_id,engine_session_ref,call_sequence,basis,tokens_json,created_at)
            VALUES ('u','t','x','native:x:fixture-1',1,'engine_reported',?,'2026-12-10T00:00:00Z')",
            [json!({"contextUsed":30_000}).to_string()])?;
        db.execute("UPDATE runtime_tasks SET plan_json=? WHERE task_id='t'",
            [json!({"tasks":[{"id":"m","competencies":["frontend"]}]}).to_string()])?;
        Ok(())
    }).unwrap();
    let path = t.second(None, t.p.route()).await;
    assert_eq!(
        (
            path["path"].as_str(),
            path["competencies_changed"].as_bool()
        ),
        (Some("resumed"), Some(true)),
        "{path}"
    );
    let sessions = t.sessions();
    assert_ne!(
        sessions[0]["instructions_sha256"],
        sessions[1]["instructions_sha256"]
    );
    assert_eq!(
        sessions[0]["stable_instructions_sha256"],
        sessions[1]["stable_instructions_sha256"]
    );
    t.close().await;

    // The engine's own `usage_update` (the last request's tokens against its window) is
    // stored with the turn's usage, so the next node is sized by it and not by turn totals.
    let p = Project::new();
    std::fs::write(p.0.join("usage-update"), "48000 258000").unwrap();
    let h = p.host().await;
    let o = h
        .create("t".into(), "Work".into(), "owner".into())
        .await
        .unwrap();
    let s = p.store();
    s.write(|db| {
        db.execute("UPDATE runtime_tasks SET state='EXECUTING',revision=1 WHERE task_id='t'", [])?;
        db.execute("INSERT INTO runtime_nodes VALUES ('t',1,'n','worker-backend-dev','Work','[]','[\"src\"]','execution','running','a',NULL)", [])?;
        Ok(())
    })
    .unwrap();
    let d = h
        .dispatch(
            "t".into(),
            o,
            SessionRole::Worker {
                assignment: "a".into(),
            },
            p.route(),
        )
        .await
        .unwrap();
    let reply =
        tokio::time::timeout(Duration::from_secs(5), d.prompt("fixture-usage-update")).await;
    // The fixture worker keeps its turn open; the update arrives first and the dropped turn banks it.
    drop(reply);
    d.shutdown().await.unwrap();
    let tokens: String = s
        .read(|db| Ok(db.query_row(
            "SELECT tokens_json FROM usage_records WHERE task_id='t' ORDER BY created_at DESC,rowid DESC LIMIT 1",
            [],
            |r| r.get(0),
        )?))
        .unwrap();
    let tokens: Value = serde_json::from_str(&tokens).unwrap();
    assert_eq!(
        (
            tokens["contextUsed"].as_u64(),
            tokens["contextSize"].as_u64()
        ),
        (Some(48_000), Some(258_000)),
        "{tokens}"
    );
    drop(s);
    close(h).await;
}
async fn worker_question_answer_exact_delivery_and_native_denial() {
    let p = Project::new();
    std::fs::write(p.0.join("record-prompts"), "").unwrap();
    let h = p.host().await;
    let o = h
        .create("t".into(), "Work".into(), "owner".into())
        .await
        .unwrap();
    let s = p.store();
    s.write(|db|{
        db.execute("UPDATE runtime_tasks SET state='EXECUTING',revision=1 WHERE task_id='t'",[])?;
        db.execute("INSERT INTO runtime_nodes VALUES ('t',1,'n','worker-backend-dev','Work','[]','[\"src\"]','execution','running','a',NULL)",[])?;
        Ok(())
    }).unwrap();
    let d = h
        .dispatch(
            "t".into(),
            o.clone(),
            SessionRole::Worker {
                assignment: "a".into(),
            },
            p.route(),
        )
        .await
        .unwrap();
    assert_eq!(
        d.prompt(&call(
            "answer_submit",
            json!({"text":"Not worker authority","request_key":"forged"})
        ))
        .await
        .unwrap()
        .stop_reason,
        "refusal"
    );
    assert_eq!(h.state("t".into()).await.unwrap(), TaskState::Executing);
    d.prompt("permission").await.unwrap();
    s.read(|db| {
        assert_eq!(
            db.query_row(
                "SELECT count(*) FROM runtime_events WHERE type='NATIVE_PERMISSION_CANCELLED'",
                [],
                |r| r.get::<_, i64>(0)
            )?,
            1
        );
        Ok(())
    })
    .unwrap();
    let invalid = format!(
        "call:{}",
        json!({"name":"ask_question",
            "arguments":{"recommended":3,"question":"Which output?","options":["Detailed","Brief"],"request_key":"out-of-list","owner_decision_kind":"product_choice","why_only_owner":"Fixture owner choice."},
            "__fixture_expect":{"/result/isError":true,"/result/structuredContent/code":"question_recommendation_invalid"}
        })
    );
    assert_eq!(d.prompt(&invalid).await.unwrap().stop_reason, "end_turn");
    s.read(|db| {
        assert_eq!(
            db.query_row("SELECT count(*) FROM pending_questions", [], |row| row
                .get::<_, i64>(0))?,
            0
        );
        Ok(())
    })
    .unwrap();
    let coordinator_answer = format!(
        "call:{}",
        json!({
            "name":"ask_question",
            "arguments":{"recommended":1,"question":"Is the existing output usable?","options":["Use it","Replace it"],"request_key":"internal","owner_decision_kind":"product_choice","why_only_owner":"Fixture owner choice."},
            "__fixture_expect":{"/result/isError":false,
                "/result/structuredContent/status":"answered_by_coordinator",
                "/result/structuredContent/answer_source":"coordinator",
                "/result/structuredContent/answer":"Use the existing output."}
        })
    );
    assert_eq!(
        consult_worker_question_as(
            &p,
            &h,
            &o,
            "t",
            d.prompt(&coordinator_answer),
            Some("Use the existing output.")
        )
        .await
        .unwrap()
        .stop_reason,
        "end_turn"
    );
    assert_eq!(
        d.prompt(&coordinator_answer).await.unwrap().stop_reason,
        "end_turn"
    );
    s.read(|db| {
        let (proposal, assignment, resolved): (String, String, i64) = db.query_row(
            "SELECT json_extract(e.payload_json,'$.proposal'),json_extract(e.payload_json,'$.assignment_ref'),s.id
             FROM runtime_events e JOIN runtime_events s USING(task_id)
             WHERE e.type='WORKER_QUESTION_CONSULTATION_REQUESTED' AND s.type='WORKER_QUESTION_CONSULTATION_SETTLED'
               AND json_extract(s.payload_json,'$.proposal')=json_extract(e.payload_json,'$.proposal')
               AND json_extract(s.payload_json,'$.disposition')='coordinator_answer'",
            [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?;
        assert_eq!(assignment, "a");
        assert!(cortex_core::lifecycle::waits::projection_tx(db, "t")?.is_empty());
        assert_eq!(db.query_row("SELECT count(*) FROM pending_questions", [], |r| r.get::<_, i64>(0))?, 0);
        println!("worker consultation coordinator_answer assignment={assignment} proposal={proposal} event={resolved}");
        Ok(())
    }).unwrap();
    // A worker's recommendation cannot settle a new decision. Exercise single,
    // batched and permission-sensitive proposals through the dispatched tools.
    let technical = json!({"decision_kind":"technical","recommended":1,
        "question":"Run every test now?","options":["Run everything","Start with unit tests"]});
    let another = json!({"decision_kind":"technical","recommended":1,
        "question":"Run the UI suite first?","options":["UI first","Unit tests first"]});
    for (key, mut args) in [
        ("technical", technical.clone()),
        ("batch-technical", json!({"questions":[technical,another]})),
        (
            "sensitive",
            json!({"decision_kind":"technical","recommended":1,
            "question":"Install dependencies using sudo?","options":["Install","Use existing tools"]}),
        ),
    ] {
        args["request_key"] = json!(key);
        let answer = "Use existing tools and start with unit tests.";
        let prompt = format!(
            "call:{}",
            json!({
                "name":"ask_question","arguments":args,
                "__fixture_expect":{"/result/isError":false,
                    "/result/structuredContent/status":"answered_by_coordinator",
                    "/result/structuredContent/answer_source":"coordinator",
                    "/result/structuredContent/answer":answer}
            })
        );
        assert_eq!(
            consult_worker_question_as(&p, &h, &o, "t", d.prompt(&prompt), Some(answer))
                .await
                .unwrap()
                .stop_reason,
            "end_turn"
        );
        assert_eq!(d.prompt(&prompt).await.unwrap().stop_reason, "end_turn");
    }
    s.read(|db| {
        for (kind, expected) in [
            ("WORKER_QUESTION_CONSULTATION_REQUESTED", 4),
            ("WORKER_QUESTION_CONSULTATION_SETTLED", 4),
            ("OWNER_QUESTION_DECIDED_BY_RUNTIME", 0),
        ] {
            assert_eq!(
                db.query_row(
                    "SELECT count(*) FROM runtime_events WHERE task_id='t' AND type=?",
                    [kind],
                    |r| r.get::<_, i64>(0)
                )?,
                expected
            );
        }
        assert_eq!(
            db.query_row("SELECT count(*) FROM pending_questions", [], |r| r
                .get::<_, i64>(0))?,
            0
        );
        Ok(())
    })
    .unwrap();
    let q = call(
        "ask_question",
        json!({"recommended":2,"question":"Which output?","options":["Detailed","Brief"],"request_key":"question"}),
    );
    assert_eq!(
        consult_worker_question(&p, &h, &o, "t", d.prompt(&q))
            .await
            .unwrap()
            .stop_reason,
        "end_turn"
    );
    assert_eq!(d.prompt(&q).await.unwrap().stop_reason, "end_turn");
    assert_eq!(d.prompt(&call("result_submit",json!({
        "report":"# Premature result","summary":"Still waiting","checks":[],"request_key":"waiting-result"
    }))).await.unwrap().stop_reason,"refusal");
    s.read(|db| {
        assert_eq!(
            db.query_row("SELECT count(*) FROM reports", [], |r| r.get::<_, i64>(0))?,
            0
        );
        Ok(())
    })
    .unwrap();
    let question = s
        .read(|db| {
            Ok(db.query_row(
                "SELECT id FROM pending_questions WHERE status='open'",
                [],
                |r| r.get::<_, String>(0),
            )?)
        })
        .unwrap();
    s.read(|db| {
        let stored: String = db.query_row(
            "SELECT options_json FROM pending_questions WHERE id=?",
            [&question],
            |row| row.get(0),
        )?;
        assert_eq!(
            serde_json::from_str::<Value>(&stored)?,
            json!([
                "Detailed", {"label":"Brief","recommended":true},
            ])
        );
        Ok(())
    })
    .unwrap();
    assert_eq!(h.state("t".into()).await.unwrap(), TaskState::Executing);
    assert_eq!(
        h.answer(
            "t".into(),
            o.clone(),
            "answer".into(),
            question.clone(),
            "Сохранить исходный вариант α".into()
        )
        .await
        .unwrap()["recorded"],
        true
    );
    assert_eq!(
        h.answer(
            "t".into(),
            o,
            "answer".into(),
            question,
            "Сохранить исходный вариант α".into()
        )
        .await
        .unwrap()["recorded"],
        true
    );
    assert!(d.deliver_wait().await.unwrap().is_some());
    assert!(d.deliver_wait().await.unwrap().is_none());
    let prompt_log = std::fs::read_to_string(p.0.join("prompt-log.jsonl")).unwrap();
    let answer_prompts = prompt_log
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .filter(|prompt| {
            prompt["session"] == d.session_id()
                && prompt["prompt"][0]["text"]
                    .as_str()
                    .is_some_and(|text| text.contains("Сохранить исходный вариант α"))
        })
        .collect::<Vec<_>>();
    assert_eq!(answer_prompts.len(), 1);
    let text = answer_prompts[0]["prompt"][0]["text"].as_str().unwrap();
    assert!(text.starts_with("Worker communication language: English."));
    assert!(!text.contains("Owner-selected response language:"));
    s.write(|db| {
        let waits = cortex_core::lifecycle::waits::projection_tx(db, "t")?;
        assert_eq!(waits.len(), 1);
        assert_eq!(waits[0]["status"], "resumed");
        Ok(())
    })
    .unwrap();
    let q = call(
        "ask_question",
        json!({"question":"Wait for which result?","recommended":1,"options":["First","Second"],"request_key":"question2"}),
    );
    let active_owner = s
        .read(|db| {
            Ok(db.query_row(
                "SELECT owner_ref,epoch FROM task_owners WHERE task_id='t'",
                [],
                |r| {
                    Ok(cortex_core::ownership::OwnerEpoch {
                        owner: r.get(0)?,
                        epoch: r.get(1)?,
                    })
                },
            )?)
        })
        .unwrap();
    consult_worker_question(&p, &h, &active_owner, "t", d.prompt(&q))
        .await
        .unwrap();
    assert_eq!(d.prompt(&call("result_submit",json!({
        "report":"# Premature result","summary":"Still waiting","checks":[],"request_key":"waiting-result"
    }))).await.unwrap().stop_reason,"refusal");
    s.read(|db| {
        assert_eq!(
            db.query_row("SELECT count(*) FROM reports", [], |r| r.get::<_, i64>(0))?,
            0
        );
        Ok(())
    })
    .unwrap();
    let question = s
        .read(|db| {
            Ok(db.query_row(
                "SELECT id FROM pending_questions WHERE status='open'",
                [],
                |r| r.get::<_, String>(0),
            )?)
        })
        .unwrap();
    let owner = s
        .read(|db| {
            Ok(db.query_row(
                "SELECT owner_ref,epoch FROM task_owners WHERE task_id='t'",
                [],
                |r| {
                    Ok(cortex_core::ownership::OwnerEpoch {
                        owner: r.get(0)?,
                        epoch: r.get(1)?,
                    })
                },
            )?)
        })
        .unwrap();
    h.answer("t".into(), owner, "answer2".into(), question, "hang".into())
        .await
        .unwrap();
    {
        let continuation = d.deliver_wait();
        tokio::pin!(continuation);
        tokio::select! {_=tokio::time::sleep(Duration::from_millis(30))=>{},r=&mut continuation=>panic!("unexpected early continuation result: {r:?}")}
        d.cancel().await.unwrap();
        assert!(continuation.await.is_err());
    }
    assert!(d.deliver_wait().await.unwrap().is_none());
    s.write(|db| {
        let waits = cortex_core::lifecycle::waits::projection_tx(db, "t")?;
        assert_eq!(waits.last().unwrap()["status"], "orphaned");
        Ok(())
    })
    .unwrap();
    d.shutdown().await.unwrap();
    drop(s);
    close(h).await;
}
async fn russian_worker_question_falls_back_to_original_batch() {
    let p = Project::new();
    let h = p.host().await;
    let owner = h
        .create("t".into(), "Work".into(), "owner".into())
        .await
        .unwrap();
    let store = p.store();
    store.write(|db| {
        db.execute("UPDATE runtime_tasks SET state='EXECUTING',revision=1 WHERE task_id='t'", [])?;
        db.execute("INSERT INTO runtime_nodes VALUES ('t',1,'n','worker-backend-dev','Work','[]','[]','execution','running','a',NULL)", [])?;
        cortex_core::lifecycle::event_tx(
            db, "t", "NATIVE_TASK_SETTINGS", json!({"settings":{"language":"ru"}}),
        )?;
        Ok(())
    }).unwrap();
    // The test host has no auxiliary routes. The main worker has its own fixture route.
    let worker = h
        .dispatch(
            "t".into(),
            owner.clone(),
            SessionRole::Worker {
                assignment: "a".into(),
            },
            p.route(),
        )
        .await
        .unwrap();
    for (count, reason) in [
        (2, "worker_question_mediation_route_unavailable"),
        (8, "worker_question_mediation_too_large"),
    ] {
        let questions = (0..count).map(|index| {
            let description = format!(
                "Compare [the draft](https://example.invalid/{index}) and `./original.txt`.\n\n{}",
                if count > 2 { "Check the output before deciding. ".repeat(100) } else { String::new() },
            );
            json!({
                "question": format!("Which output should be used for item {index}?"),
                "description": description.trim(),
                "topic": format!("Output {index}"),
                "options": [
                    {"label":"Detailed","detail":"Include the supporting notes."},
                    {"label":"Brief","detail":"Include only the outcome."}
                ],
                "recommended": 2,
            })
        }).collect::<Vec<_>>();
        let key = format!("question-{count}");
        let prompt = call(
            "ask_question",
            json!({"request_key":key,"questions":questions}),
        );
        assert_eq!(
            consult_worker_question(&p, &h, &owner, "t", worker.prompt(&prompt))
                .await
                .unwrap()
                .stop_reason,
            "end_turn"
        );
        assert_eq!(
            worker.prompt(&prompt).await.unwrap().stop_reason,
            "end_turn"
        );
        let ids = store
            .write(|db| {
                let wait = cortex_core::lifecycle::waits::current_tx(db, "t", "a")?.unwrap();
                assert_eq!(wait["status"], "open");
                assert_eq!(wait["engine_session_ref"], worker.session_id());
                let shown = wait["questions"].as_array().unwrap();
                assert_eq!(shown.len(), count);
                let mut ids = Vec::new();
                for (shown, source) in shown.iter().zip(&questions) {
                    for field in ["question", "description", "topic", "recommended"] {
                        assert_eq!(shown[field], source[field]);
                    }
                    assert_eq!(shown["options"], json!(["Detailed", "Brief"]));
                    let id = shown["question_id"].as_str().unwrap();
                    let raw: String = db.query_row(
                        "SELECT payload_json FROM runtime_events
                     WHERE task_id='t' AND type='WORKER_QUESTION_SOURCE_RECORDED'
                       AND json_extract(payload_json,'$.question_id')=?",
                        [id],
                        |row| row.get(0),
                    )?;
                    let recorded: Value = serde_json::from_str(&raw)?;
                    assert_eq!(recorded["question"], source["question"]);
                    assert_eq!(recorded["description"], source["description"]);
                    assert_eq!(recorded["topic"], source["topic"]);
                    let options: String = db.query_row(
                        "SELECT options_json FROM pending_questions WHERE id=? AND status='open'",
                        [id],
                        |r| r.get(0),
                    )?;
                    let mut expected = source["options"].clone();
                    expected[1]["recommended"] = json!(true);
                    assert_eq!(serde_json::from_str::<Value>(&options)?, expected);
                    ids.push(id.to_owned());
                }
                assert_eq!(
                    db.query_row(
                        "SELECT count(*) FROM runtime_events
                 WHERE type='WORKER_QUESTION_TRANSLATION_FALLBACK'
                   AND json_extract(payload_json,'$.failure_code')=?
                   AND json_extract(payload_json,'$.wait_id')=?
                   AND json_extract(payload_json,'$.question_id')=?",
                        (reason, wait["wait_id"].as_str().unwrap(), &ids[0]),
                        |r| r.get::<_, i64>(0),
                    )?,
                    1
                );
                assert!(
                    cortex_core::lifecycle::waits::mediation::coordinator_pending(db, "t")?
                        .is_empty()
                );
                Ok(ids)
            })
            .unwrap();
        assert_eq!(h.state("t".into()).await.unwrap(), TaskState::Executing);
        for (index, id) in ids.iter().enumerate() {
            assert_eq!(
                h.answer(
                    "t".into(),
                    owner.clone(),
                    format!("{key}-answer-{index}"),
                    id.clone(),
                    "Brief".into(),
                )
                .await
                .unwrap()["recorded"],
                true
            );
            if index + 1 < ids.len() {
                assert!(worker.deliver_wait().await.unwrap().is_none());
            }
        }
        assert!(worker.deliver_wait().await.unwrap().is_some());
        assert!(worker.deliver_wait().await.unwrap().is_none());
    }
    worker.shutdown().await.unwrap();
    drop(store);
    close(h).await;
}

/// The worker asks, the owner answers, and in the answer's own turn the worker requests
/// a plan change: the replan cancels its assignment, revokes its channel and closes the
/// resuming wait as `cancelled` before ACP replies. The engine acted on the answer, so
/// the delivery is settled, never reported as unconfirmed.
async fn answer_turn_replan_settles_the_answer_delivery() {
    let p = Project::new();
    let h = p.host().await;
    let o = h
        .create("t".into(), "Work".into(), "owner".into())
        .await
        .unwrap();
    let s = p.store();
    s.write(|db|{
        db.execute("UPDATE runtime_tasks SET state='EXECUTING',revision=1 WHERE task_id='t'",[])?;
        db.execute("INSERT INTO runtime_nodes VALUES ('t',1,'n','worker-backend-dev','Work','[]','[\"src\"]','execution','running','a',NULL)",[])?;
        Ok(())
    }).unwrap();
    let d = h
        .dispatch(
            "t".into(),
            o.clone(),
            SessionRole::Worker {
                assignment: "a".into(),
            },
            p.route(),
        )
        .await
        .unwrap();
    let q = call(
        "ask_question",
        json!({"question":"Which route?","recommended":1,"options":["Light","Stop"],"request_key":"route-question"}),
    );
    assert_eq!(
        consult_worker_question(&p, &h, &o, "t", d.prompt(&q))
            .await
            .unwrap()
            .stop_reason,
        "end_turn"
    );
    let question = s
        .read(|db| {
            Ok(db.query_row(
                "SELECT id FROM pending_questions WHERE status='open'",
                [],
                |r| r.get::<_, String>(0),
            )?)
        })
        .unwrap();
    // The fixture engine performs the call the answer text names, in the answer's turn.
    let answer = call(
        "replan_request",
        json!({"reason":"The owner's answer changes the plan","request_key":"answer-replan"}),
    );
    assert_eq!(
        h.answer("t".into(), o, "answer".into(), question, answer)
            .await
            .unwrap()["recorded"],
        true
    );
    assert!(d.deliver_wait().await.unwrap().is_some());
    s.write(|db| {
        let waits = cortex_core::lifecycle::waits::projection_tx(db, "t")?;
        assert_eq!(waits.last().unwrap()["status"], "cancelled");
        assert_eq!(waits.last().unwrap()["reason"], "replanning");
        assert!(waits.iter().all(|w| w["status"] != "orphaned"));
        let replanned: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM runtime_events WHERE task_id='t' AND type='REPLAN_REQUEST_ACCEPTED')",
            [],
            |r| r.get(0),
        )?;
        assert!(replanned);
        Ok(())
    })
    .unwrap();
    d.shutdown().await.unwrap();
    s.read(|db| {
        let mut q = db.prepare(
            "SELECT engine_session_ref,call_sequence FROM usage_records
             WHERE task_id='t' ORDER BY call_sequence",
        )?;
        let rows = q
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?
            .collect::<Result<Vec<_>, _>>()?;
        // The coordinator's consultation on the worker's question (a4f6c30e: a worker
        // question goes to its coordinator first) is a session of its own with its own
        // usage; the worker's session keeps two sequential records.
        let worker_session = rows.last().unwrap().0.clone();
        let rows: Vec<_> = rows.into_iter().filter(|r| r.0 == worker_session).collect();
        assert_eq!(rows.len(), 2, "{rows:?}");
        assert_eq!(rows[0].0, rows[1].0);
        assert_eq!((rows[0].1, rows[1].1), (1, 2));
        Ok(())
    })
    .unwrap();
    drop(s);
    close(h).await;
}
async fn pause_resume_does_not_revive_old_coordinator_and_cancel_is_not_completion() {
    let p = Project::new();
    let h = p.host().await;
    let o = h
        .create("t".into(), "Goal".into(), "owner".into())
        .await
        .unwrap();
    let d = h
        .dispatch("t".into(), o.clone(), SessionRole::Coordinator, p.route())
        .await
        .unwrap();
    h.owner_action(
        "t".into(),
        o.clone(),
        "pause".into(),
        RuntimeAction::Pause {
            resume: false,
            expected_version: 0,
        },
    )
    .await
    .unwrap();
    assert_eq!(h.state("t".into()).await.unwrap(), TaskState::Paused);
    assert!(d.prompt("must not run").await.is_err());
    let s = p.store();
    let version = s.write(|db| domain::pause_version_tx(db, "t")).unwrap();
    assert!(h
        .owner_action(
            "t".into(),
            o.clone(),
            "stale".into(),
            RuntimeAction::Pause {
                resume: true,
                expected_version: version + 1
            }
        )
        .await
        .is_err());
    h.owner_action(
        "t".into(),
        o.clone(),
        "resume".into(),
        RuntimeAction::Pause {
            resume: true,
            expected_version: version,
        },
    )
    .await
    .unwrap();
    assert_eq!(h.state("t".into()).await.unwrap(), TaskState::Planning);
    assert!(d.prompt("still fenced").await.is_err());
    // Capacity remains held until the old process is actually reaped.
    assert!(h
        .dispatch("t".into(), o.clone(), SessionRole::Coordinator, p.route())
        .await
        .is_err());
    d.shutdown().await.unwrap();
    let d = h
        .dispatch("t".into(), o.clone(), SessionRole::Coordinator, p.route())
        .await
        .unwrap();
    h.owner_action(
        "t".into(),
        o.clone(),
        "pause".into(),
        RuntimeAction::Pause {
            resume: false,
            expected_version: 0,
        },
    )
    .await
    .unwrap();
    h.owner_action(
        "t".into(),
        o.clone(),
        "resume".into(),
        RuntimeAction::Pause {
            resume: true,
            expected_version: version,
        },
    )
    .await
    .unwrap();
    assert_eq!(h.state("t".into()).await.unwrap(), TaskState::Planning);
    d.prompt("replayed controls must not revoke this session")
        .await
        .unwrap();
    s.write(|db|{
        db.execute_batch("CREATE TRIGGER fail_native_owner_receipt BEFORE INSERT ON runtime_requests WHEN NEW.operation='native_owner_action' BEGIN SELECT RAISE(ABORT,'fixture'); END;")?;Ok(())
    }).unwrap();
    assert!(h
        .owner_action(
            "t".into(),
            o.clone(),
            "rollback-pause".into(),
            RuntimeAction::Pause {
                resume: false,
                expected_version: version
            }
        )
        .await
        .is_err());
    assert_eq!(h.state("t".into()).await.unwrap(), TaskState::Planning);
    d.prompt("rolled back receipt must also roll back revocation")
        .await
        .unwrap();
    s.write(|db| {
        db.execute_batch("DROP TRIGGER fail_native_owner_receipt")?;
        Ok(())
    })
    .unwrap();
    h.owner_action(
        "t".into(),
        o,
        "stop".into(),
        RuntimeAction::Cancel {
            reason: "owner stopped".into(),
        },
    )
    .await
    .unwrap();
    assert_eq!(h.state("t".into()).await.unwrap(), TaskState::Cancelled);
    assert!(d.prompt("must stay stopped").await.is_err());
    d.shutdown().await.unwrap();
    drop(s);
    close(h).await;
}
async fn startup_failure_settles_only_owned_reaped_process() {
    let p = Project::new();
    let h = p.host().await;
    let o = h
        .create("t".into(), "Goal".into(), "owner".into())
        .await
        .unwrap();
    let mut route = p.route();
    route.model = "unobserved-model".into();
    assert!(h
        .dispatch("t".into(), o.clone(), SessionRole::Coordinator, route)
        .await
        .is_err());
    let s = p.store();
    s.read(|db| {
        assert_eq!(
            db.query_row(
                "SELECT count(*) FROM capacity_reservations WHERE state='released'",
                [],
                |r| r.get::<_, i64>(0)
            )?,
            1
        );
        assert_eq!(
            db.query_row(
                "SELECT count(*) FROM trusted_channels WHERE revoked_at IS NULL",
                [],
                |r| r.get::<_, i64>(0)
            )?,
            0
        );
        Ok(())
    })
    .unwrap();
    let d = h
        .dispatch("t".into(), o, SessionRole::Coordinator, p.route())
        .await
        .unwrap();
    d.shutdown().await.unwrap();
    drop(s);
    close(h).await;
}
/// A refusal before the engine process exists (here an argument with a NUL)
/// must settle as a confirmed absence, never as an ambiguous worker
/// that blocks recovery with `lost_worker_termination_unconfirmed`.
async fn launch_refusal_before_spawn_is_a_confirmed_absence() {
    let p = Project::new();
    let h = p.host().await;
    let o = h
        .create("t".into(), "Goal".into(), "owner".into())
        .await
        .unwrap();
    let mut route = p.route();
    route.launch.args.push("invalid\0argument".into());
    let error = match h
        .dispatch("t".into(), o, SessionRole::Coordinator, route)
        .await
    {
        Ok(_) => panic!("invalid launcher unexpectedly started"),
        Err(error) => error,
    };
    assert_eq!(
        error.code(),
        cortex_core::lifecycle::automatic::INVALID_SESSION_LAUNCH
    );
    let s = p.store();
    s.read(|db| {
        let why: String = db.query_row("SELECT payload_json FROM runtime_events WHERE type='NATIVE_SESSION_START_FAILED' ORDER BY id DESC LIMIT 1",[],|r|r.get(0))?;
        let payload: Value = serde_json::from_str(&why)?;
        assert_eq!(payload["phase"], "launch");
        assert_eq!(payload["error"], "invalid_arguments");
        assert_eq!(payload["diagnostics"]["refusal"], json!({
            "field":"args", "reason":"contains_nul"
        }));
        let status: String = db.query_row("SELECT status FROM delegation_provisioning ORDER BY rowid DESC LIMIT 1",[],|r|r.get(0))?;
        assert_eq!(status, "terminated");
        assert_eq!(db.query_row("SELECT count(*) FROM capacity_reservations WHERE state='released'",[],|r|r.get::<_,i64>(0))?, 1);
        Ok(())
    })
    .unwrap();
    drop(s);
    close(h).await;
}
/// Behind Cortex's native Codex launcher the session's relays travel with the launcher (App Server
/// defines them as config layers), not in ACP `session/new`, whose server table would replace the
/// layer that turns the owner's own Codex MCP servers off. The fixture engine refuses a session that
/// gets them both ways; the coordinator still reaches the runtime's tools through the relay.
async fn codex_launcher_sessions_hand_relays_to_app_server_not_acp() {
    let p = Project::new();
    let h = p.host().await;
    let o = h
        .create("t".into(), "Explain".into(), "owner".into())
        .await
        .unwrap();
    let mut route = p.route();
    let launcher = std::env::current_exe().unwrap();
    route.launch.codex_launcher = Some(CodexLauncher::new(move || Ok(launcher.clone())));
    let dispatched = h
        .dispatch("t".into(), o, SessionRole::Coordinator, route)
        .await;
    if dispatched.is_err() {
        let diagnostic=p.store().read(|db|Ok(db.query_row("SELECT payload_json FROM runtime_events WHERE type='NATIVE_SESSION_START_FAILED' ORDER BY id DESC LIMIT 1",[],|r|r.get::<_,String>(0))?)).unwrap();
        panic!("native start diagnostic: {diagnostic}");
    }
    let d = dispatched.unwrap();
    // An empty plan is refused by the runtime: the call went through the handed-over relay.
    assert_eq!(
        d.prompt(&call("plan_submit", json!({})))
            .await
            .unwrap()
            .stop_reason,
        "refusal"
    );
    d.shutdown().await.unwrap();
    close(h).await;
}
/// claude-agent-acp 0.107.0 sends the new session's `available_commands_update` right
/// behind the `session/new` reply. Coordinator sessions with an effort parameter start
/// every time (they failed intermittently in `configure` with
/// `transport_closed_outcome_unknown` while the host closed on that update).
async fn claude_update_behind_session_new_reply_never_fails_configure() {
    let p = Project::new();
    std::fs::write(p.0.join("commands-after-new"), "").unwrap();
    let h = p.host().await;
    let o = h
        .create("t".into(), "Explain".into(), "owner".into())
        .await
        .unwrap();
    for _ in 0..5 {
        let mut route = p.route();
        route.launch.engine = EngineKind::Claude;
        route
            .parameters
            .insert("thought_level".into(), "high".into());
        let d = h
            .dispatch("t".into(), o.clone(), SessionRole::Coordinator, route)
            .await
            .unwrap_or_else(|e| {
                let why = p.store().read(|db| Ok(db.query_row("SELECT coalesce(group_concat(payload_json),'') FROM runtime_events WHERE type LIKE 'NATIVE_SESSION_START_%'",[],|r|r.get::<_,String>(0))?)).unwrap();
                panic!("{e:?}; {why}");
            });
        d.shutdown().await.unwrap();
    }

    let s = p.store();
    s.read(|db| {
        let failed: i64 = db.query_row(
            "SELECT count(*) FROM runtime_events WHERE type LIKE 'NATIVE_SESSION_START_%'",
            [],
            |r| r.get(0),
        )?;
        assert_eq!(failed, 0);
        Ok(())
    })
    .unwrap();
    drop(s);
    close(h).await;
}
/// A transport that closes while an unbound session is configured, with the engine's
/// exit confirmed, starts the session once more under the same channel. Both attempts
/// are recorded; the failed one keeps its exit status, close reason and a private,
/// redacted stderr tail named by its digest.
async fn configure_transport_loss_starts_once_more_and_records_both_attempts() {
    let p = Project::new();
    std::fs::write(p.0.join("configure-crash-once"), "").unwrap();
    let h = p.host().await;
    let o = h
        .create("t".into(), "Explain".into(), "owner".into())
        .await
        .unwrap();
    let d = h
        .dispatch("t".into(), o, SessionRole::Coordinator, p.route())
        .await
        .unwrap_or_else(|e| {
            let why = p.store().read(|db| Ok(db.query_row("SELECT coalesce(group_concat(payload_json),'') FROM runtime_events WHERE type LIKE 'NATIVE_SESSION_START_%'",[],|r|r.get::<_,String>(0))?)).unwrap();
            panic!("{e:?}; {why}");
        });
    assert!(p.0.join("configure-crashed").exists());
    let s = p.store();
    let (payload, channel, bound) = s
        .read(|db| {
            let rows = db.prepare("SELECT type,payload_json FROM runtime_events WHERE type LIKE 'NATIVE_SESSION_START_%' ORDER BY id")?
                .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
                .collect::<Result<Vec<_>, _>>()?;
            assert_eq!(rows.len(), 1, "{rows:?}");
            assert_eq!(rows[0].0, "NATIVE_SESSION_START_RETRIED");
            let payload: Value = serde_json::from_str(&rows[0].1).unwrap();
            let channel: String = db.query_row("SELECT channel_id FROM trusted_channels WHERE revoked_at IS NULL", [], |r| r.get(0))?;
            let bound: i64 = db.query_row("SELECT count(*) FROM delegation_provisioning WHERE status='ready' AND engine_session_ref IS NOT NULL", [], |r| r.get(0))?;
            Ok((payload, channel, bound))
        })
        .unwrap();
    // The same channel carries the second attempt, bound once.
    assert_eq!(payload["channel_id"], channel);
    assert_eq!(bound, 1);
    assert_eq!(payload["phase"], "configure");
    assert_eq!(payload["error"], "transport_closed_outcome_unknown");
    assert_eq!(payload["attempt"], 1);
    assert_eq!(payload["role"], "coordinator");
    assert!(payload.get("blocker").is_none());
    let diagnostics = &payload["diagnostics"];
    assert_eq!(diagnostics["exit"], "exit:3", "{payload}");
    assert_eq!(diagnostics["exited_unprompted"], true, "{payload}");
    assert!(diagnostics["stderr_bytes"].as_u64().unwrap() > 0);
    let file =
        p.0.join(".cortex-dev/t/.native-diagnostics")
            .join(diagnostics["file"].as_str().unwrap());
    use std::os::unix::fs::PermissionsExt;
    assert_eq!(
        std::fs::metadata(&file).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let body = std::fs::read_to_string(&file).unwrap();
    use sha2::Digest;
    assert_eq!(
        diagnostics["sha256"],
        format!("{:x}", sha2::Sha256::digest(body.as_bytes()))
    );
    assert!(body.contains("configure crashed"), "{body}");
    assert!(body.contains("phase: configure"), "{body}");
    for secret in [
        "sk-fixture",
        "0123456789abcdefghijklmnop",
        "fixture-bearer-value",
    ] {
        assert!(!body.contains(secret), "{secret}: {body}");
    }
    drop(s);
    d.shutdown().await.unwrap();
    close(h).await;
}
/// A second transport loss stops the start: the final failure is recorded with the
/// blocker that names the role whose session could not start, the reservation is
/// released and no channel stays live.
async fn repeated_configure_transport_loss_stops_with_the_roles_blocker() {
    for worker in [false, true] {
        let p = Project::new();
        std::fs::write(p.0.join("configure-crash"), "").unwrap();
        let h = p.host().await;
        let o = h
            .create("t".into(), "Work".into(), "owner".into())
            .await
            .unwrap();
        let s = p.store();
        let role = if worker {
            s.write(|db| {
                db.execute("UPDATE runtime_tasks SET state='EXECUTING',revision=1 WHERE task_id='t'",[])?;
                db.execute("INSERT INTO runtime_nodes VALUES ('t',1,'n','worker-backend-dev','Work','[]','[\"src\"]','execution','running','a',NULL)",[])?;
                Ok(())
            })
            .unwrap();
            SessionRole::Worker {
                assignment: "a".into(),
            }
        } else {
            SessionRole::Coordinator
        };
        let error = h
            .dispatch("t".into(), o, role, p.route())
            .await
            .err()
            .expect("a session whose adapter always dies never starts");
        let expected = if worker {
            "native_session_start_failed"
        } else {
            "coordinator_session_start_failed"
        };
        assert_eq!(error.code(), expected);
        s.read(|db| {
            let rows = db.prepare("SELECT type,payload_json FROM runtime_events WHERE type LIKE 'NATIVE_SESSION_START_%' ORDER BY id")?
                .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
                .collect::<Result<Vec<_>, _>>()?;
            let kinds: Vec<&str> = rows.iter().map(|r| r.0.as_str()).collect();
            assert_eq!(kinds, ["NATIVE_SESSION_START_RETRIED", "NATIVE_SESSION_START_FAILED"]);
            let last: Value = serde_json::from_str(&rows[1].1).unwrap();
            assert_eq!(last["attempt"], 2);
            assert_eq!(last["phase"], "configure");
            assert_eq!(last["blocker"], expected);
            assert_eq!(last["role"], if worker { "worker" } else { "coordinator" });
            assert!(last["diagnostics"]["file"].as_str().unwrap().ends_with("-start-2.log"));
            assert_eq!(db.query_row("SELECT count(*) FROM capacity_reservations WHERE state!='released'",[],|r|r.get::<_,i64>(0))?, 0);
            assert_eq!(db.query_row("SELECT count(*) FROM trusted_channels WHERE revoked_at IS NULL",[],|r|r.get::<_,i64>(0))?, 0);
            Ok(())
        })
        .unwrap();
        let files = std::fs::read_dir(p.0.join(".cortex-dev/t/.native-diagnostics"))
            .unwrap()
            .count();
        assert_eq!(files, 2);
        drop(s);
        close(h).await;
    }
}
async fn inline_result_is_published_once_bound_to_attempt_and_reconciled_after_restart() {
    let p = Project::new();
    let h = p.host().await;
    let o = h
        .create("t".into(), "Work".into(), "owner".into())
        .await
        .unwrap();
    let s = p.store();
    s.write(|db| {
        db.execute("UPDATE runtime_tasks SET state='EXECUTING',revision=1 WHERE task_id='t'", [])?;
        db.execute("INSERT INTO runtime_nodes VALUES ('t',1,'n','worker-backend-dev','Work','[]','[\"src\"]','execution','running','a',NULL)", [])?;
        Ok(())
    }).unwrap();
    let d = h
        .dispatch(
            "t".into(),
            o.clone(),
            SessionRole::Worker {
                assignment: "a".into(),
            },
            p.route(),
        )
        .await
        .unwrap();
    let args = with_sections(
        json!({"report":"# Bounded native result\n\nObserved fixture result, not task certification.",
        "summary":"x".repeat(4000),"checks":[{"name":"paid desktop check","outcome":"not_run",
            "blocker":"paid live check not requested by the owner"}],"request_key":"result"}),
    );
    let mut forged = args.clone();
    forged["checks"] = json!([{"name":"invented pass","outcome":"passed","command":["true"],
        "tool_call_ref":"gateway:00000000000000000000000000000000"}]);
    // A fresh checkout observation or independently retained work-set evidence is
    // required to fall back after an observation failure. A broken fixture .git
    // entry leaves no checkout observation. The invented receipt proves no work set
    // either, so reject the submission before publication and leave the key reusable.
    std::fs::write(p.0.join(".git"), "gitdir: /nonexistent/cortex-fixture\n").unwrap();
    let refused = format!(
        "call:{}",
        json!({
            "name":"result_submit", "arguments":forged,
            "__fixture_expect":{
                "/result/isError":true,
                "/result/structuredContent/code":"project_revision_unavailable",
                "/result/structuredContent/recorded":false,
                "/result/structuredContent/missing/0":"invented pass [gateway:00000000000000000000000000000000]: the cited receipt is missing, ambiguous, duplicated or outside this attempt"
            }
        })
    );
    // The fake ACP peer ends its turn normally after a structured MCP refusal.
    assert_eq!(d.prompt(&refused).await.unwrap().stop_reason, "end_turn");
    std::fs::remove_file(p.0.join(".git")).unwrap();
    s.read(|db| {
        assert_eq!(
            db.query_row("SELECT count(*) FROM reports", [], |r| r.get::<_, i64>(0))?,
            0
        );
        assert_eq!(
            db.query_row(
                "SELECT count(*) FROM runtime_requests WHERE task_id='t' AND request_key='result'",
                [],
                |r| r.get::<_, i64>(0),
            )?,
            0,
        );
        Ok(())
    })
    .unwrap();
    // Publication commits before the lifecycle transaction. Simulate failure of
    // the latter; exact retry must use the same immutable file, not publish again.
    s.write(|db| {
        db.execute_batch("CREATE TRIGGER refuse_native_result BEFORE INSERT ON runtime_events
            WHEN NEW.type='WORKER_COMPLETED' BEGIN SELECT RAISE(ABORT,'fixture result failure'); END;")?;
        Ok(())
    }).unwrap();
    assert_eq!(
        d.prompt(&call("result_submit", args.clone()))
            .await
            .unwrap()
            .stop_reason,
        "refusal"
    );
    s.read(|db| {
        assert_eq!(
            db.query_row("SELECT count(*) FROM reports", [], |r| r.get::<_, i64>(0))?,
            1
        );
        assert_eq!(
            db.query_row(
                "SELECT count(*) FROM task_events WHERE event_type='worker_result'",
                [],
                |r| r.get::<_, i64>(0)
            )?,
            0
        );
        assert_eq!(
            db.query_row(
                "SELECT status FROM runtime_nodes WHERE assignment_ref='a'",
                [],
                |r| r.get::<_, String>(0)
            )?,
            "running"
        );
        Ok(())
    })
    .unwrap();
    let mut conflict = args.clone();
    conflict["report"] = json!("# Changed after ambiguous delivery");
    let conflict = with_sections(conflict);
    assert_eq!(
        d.prompt(&call("result_submit", conflict))
            .await
            .unwrap()
            .stop_reason,
        "refusal"
    );
    s.write(|db| {
        db.execute_batch("DROP TRIGGER refuse_native_result")?;
        Ok(())
    })
    .unwrap();
    submit_result(&h, &d, "t", &o, "a", args.clone()).await;
    assert_eq!(h.state("t".into()).await.unwrap(), TaskState::Executing);
    let receipt = h
        .result_receipt("t".into(), o.clone(), "a".into(), "result".into())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(receipt["certified"], false);
    s.read(|db| {
        assert_eq!(
            db.query_row("SELECT count(*) FROM reports", [], |r| r.get::<_, i64>(0))?,
            1
        );
        assert_eq!(
            db.query_row(
                "SELECT count(*) FROM task_events WHERE event_type='worker_result'",
                [],
                |r| r.get::<_, i64>(0)
            )?,
            1
        );
        let result: String = db.query_row(
            "SELECT result_json FROM runtime_nodes WHERE assignment_ref='a'",
            [],
            |r| r.get(0),
        )?;
        let result: Value = serde_json::from_str(&result)?;
        assert_eq!(result["report_ref"], receipt["report_ref"]);
        assert_eq!(result["summary"].as_str().unwrap().len(), 4000);
        let mut expected = args["checks"].clone();
        expected[0]["evidence_strength"] = json!("none");
        assert_eq!(result["checks"], expected);
        // A reported node still owns its engine reservation until owned wait.
        assert_eq!(
            db.query_row(
                "SELECT count(*) FROM capacity_reservations WHERE state='reserved'",
                [],
                |r| r.get::<_, i64>(0)
            )?,
            1
        );
        Ok(())
    })
    .unwrap();
    assert!(d.prompt(&call("result_submit", args)).await.is_err());
    d.shutdown().await.unwrap();
    drop(s);
    close(h).await;
    let reopened = p.host().await;
    assert_eq!(
        reopened
            .result_receipt("t".into(), o.clone(), "a".into(), "result".into())
            .await
            .unwrap(),
        Some(receipt)
    );
    assert!(reopened
        .result_receipt(
            "t".into(),
            cortex_core::ownership::OwnerEpoch {
                owner: o.owner,
                epoch: o.epoch + 1
            },
            "a".into(),
            "result".into()
        )
        .await
        .is_err());
    close(reopened).await;
}
async fn timing_records_native_launch_and_dispatched_planning_turn() {
    let p = Project::new();
    let h = p.host().await;
    let owner = h
        .create("t".into(), "Private timing fixture".into(), "owner".into())
        .await
        .unwrap();
    let driver = h
        .dispatch("t".into(), owner, SessionRole::Coordinator, p.route())
        .await
        .unwrap();
    driver.prompt("fixture-usage-reported").await.unwrap();
    let timings = cortex_core::observability::task_timings(&p.store(), "t").unwrap();
    for category in ["engine_launch", "planning_turn"] {
        let observed: Vec<_> = timings
            .intervals
            .iter()
            .filter(|row| row.category == category)
            .collect();
        assert_eq!(observed.len(), 1, "{category}");
        assert_eq!(observed[0].basis, "observed");
        assert!(observed[0].attempt_id.is_some());
    }
    assert!(!serde_json::to_string(&timings)
        .unwrap()
        .contains("Private timing fixture"));
    driver.shutdown().await.unwrap();
    close(h).await;
}

async fn prompt_usage_follows_real_native_dispatches() {
    let p = Project::new();
    let h = p.host().await;
    let o = h
        .create("t".into(), "Usage fixture".into(), "owner".into())
        .await
        .unwrap();
    let s = p.store();
    std::fs::write(p.0.join("record-prompts"), "").unwrap();
    s.write(|db| {
        db.execute_batch(
            "CREATE TRIGGER fixture_fail_usage BEFORE INSERT ON usage_records
             WHEN NEW.call_sequence=5
             BEGIN SELECT RAISE(ABORT,'fixture usage insert failure'); END;",
        )?;
        Ok(())
    })
    .unwrap();

    let d = h
        .dispatch("t".into(), o.clone(), SessionRole::Coordinator, p.route())
        .await
        .unwrap();
    let wire_session = d.session_id().to_owned();
    for text in [
        "fixture-usage-reported",
        "fixture-usage-zero",
        "fixture-usage-invalid",
    ] {
        assert_eq!(d.prompt(text).await.unwrap().stop_reason, "end_turn");
    }
    // A settled reply already has its usage row before any shutdown write.
    s.read(|db| {
        assert_eq!(
            db.query_row(
                "SELECT count(*) FROM usage_records WHERE task_id='t'",
                [],
                |r| r.get::<_, i64>(0),
            )?,
            3,
        );
        Ok(())
    })
    .unwrap();
    assert_eq!(
        d.prompt("fixture-usage-refusal").await.unwrap().stop_reason,
        "refusal",
    );
    // The accounting trigger aborts this call's insert but not its own settle
    // event, and no replay is delivered to the fake engine.
    assert_eq!(
        d.prompt("fixture-usage-reported")
            .await
            .unwrap()
            .stop_reason,
        "end_turn",
    );
    let prompt_count = || {
        std::fs::read_to_string(p.0.join("prompt-log.jsonl"))
            .unwrap_or_default()
            .lines()
            .count()
    };
    {
        let turn = d.prompt("fixture-usage-hang");
        tokio::pin!(turn);
        tokio::select! {
            result = &mut turn => panic!("fixture must stay pending: {:?}", result.err()),
            _ = async {
                while prompt_count() != 6 {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            } => {}
        }
        // Drop an already dispatched prompt, as owner/service interruption does.
    }
    assert_eq!(
        d.prompt("fixture-usage-zero").await.err().unwrap().code(),
        "native_turn_outcome_unknown",
    );
    assert_eq!(prompt_count(), 6);
    d.shutdown().await.unwrap();
    s.read(|db| {
        let (attempt, engine_ref): (String, String) = db.query_row(
            "SELECT c.attempt_id, json_extract(e.payload_json,'$.engine_session_ref')
             FROM trusted_channels c JOIN runtime_events e
             ON c.channel_id=json_extract(e.payload_json,'$.channel_id')
             WHERE c.role='coordinator' AND c.task_id='t' AND e.type='NATIVE_SESSION_CONFIGURED'
               AND json_extract(e.payload_json,'$.engine')='codex-acp'
               AND json_extract(e.payload_json,'$.model')='fixture-model'
               AND json_extract(e.payload_json,'$.session')=?",
            [&wire_session],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        assert_eq!(engine_ref, format!("native:{attempt}:{wire_session}"));
        let mut rows = db.prepare(
            "SELECT call_sequence,basis,tokens_json,stop_reason,failed
             FROM usage_records WHERE task_id='t' AND attempt_id=? AND engine_session_ref=?
             ORDER BY call_sequence",
        )?;
        let actual = rows
            .query_map((&attempt, &engine_ref), |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, Option<String>>(3)?,
                    r.get::<_, i64>(4)?,
                ))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        let expected = [
            (
                1,
                "engine_reported",
                json!({"inputTokens":4,"outputTokens":2,"cachedReadTokens":9,"totalTokens":15}),
                Some("end_turn"),
                0,
            ),
            (
                2,
                "engine_reported",
                json!({"totalTokens":0}),
                Some("end_turn"),
                0,
            ),
            (3, "unknown", json!({}), Some("end_turn"), 0),
            (
                4,
                "engine_reported",
                json!({"outputTokens":3,"totalTokens":3}),
                Some("refusal"),
                0,
            ),
            (6, "unknown", json!({}), None, 1),
        ];
        assert_eq!(actual.len(), expected.len());
        for ((seq, basis, tokens, reason, failed), expected) in actual.into_iter().zip(expected) {
            assert_eq!(
                (
                    seq,
                    basis.as_str(),
                    serde_json::from_str(&tokens)?,
                    reason.as_deref(),
                    failed
                ),
                expected,
            );
        }
        assert_eq!(
            db.query_row(
                "SELECT count(*) FROM runtime_events
                 WHERE task_id='t' AND type='NATIVE_TURN_SETTLED'",
                [],
                |r| r.get::<_, i64>(0),
            )?,
            5,
        );
        Ok(())
    })
    .unwrap();

    // A real worker result is retained even though the adapter exits without
    // returning the last response. A prompt refused before dispatch adds no row.
    s.write(|db| {
        db.execute("UPDATE runtime_tasks SET state='EXECUTING',revision=1 WHERE task_id='t'", [])?;
        db.execute("INSERT INTO runtime_nodes VALUES ('t',1,'n','worker-backend-dev','Work','[]','[\"src\"]','execution','running','a',NULL)", [])?;
        Ok(())
    }).unwrap();
    std::fs::write(p.0.join("scenario.txt"), "usage-exit-after-result").unwrap();
    let w = h
        .dispatch(
            "t".into(),
            o.clone(),
            SessionRole::Worker {
                assignment: "a".into(),
            },
            p.route(),
        )
        .await
        .unwrap();
    let args = with_sections(json!({
        "report":"# Usage exit fixture","summary":"The result was accepted",
        "checks":[],"request_key":"usage-result"
    }));
    assert_eq!(
        w.prompt(&call("result_submit", args))
            .await
            .err()
            .unwrap()
            .code(),
        "native_turn_outcome_unknown",
    );
    assert_eq!(
        h.result_receipt("t".into(), o, "a".into(), "usage-result".into())
            .await
            .unwrap()
            .unwrap()["outcome"],
        "recorded",
    );
    assert!(w.prompt("fixture-usage-zero").await.is_err());
    let worker_session = w.session_id().to_owned();
    w.shutdown().await.unwrap();
    s.read(|db| {
        let expected = db.query_row(
            "SELECT attempt_id FROM trusted_channels WHERE task_id='t' AND role='worker'",
            [],
            |r| r.get::<_, String>(0),
        )?;
        let (attempt, session, seq, basis, tokens, stop, failed) = db.query_row(
            "SELECT attempt_id,engine_session_ref,call_sequence,basis,tokens_json,stop_reason,failed
             FROM usage_records WHERE task_id='t' AND attempt_id=?",
            [&expected],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)?,
                r.get::<_, String>(3)?, r.get::<_, String>(4)?, r.get::<_, Option<String>>(5)?,
                r.get::<_, i64>(6)?)),
        )?;
        assert_eq!(attempt, expected);
        assert_eq!(session, format!("native:{expected}:{worker_session}"));
        assert_eq!(
            (seq, basis.as_str(), tokens.as_str(), stop, failed),
            (1, "unknown", "{}", None, 1)
        );
        assert_eq!(
            db.query_row("SELECT count(*) FROM usage_records", [], |r| r
                .get::<_, i64>(0))?,
            6,
        );
        Ok(())
    })
    .unwrap();
    assert_eq!(prompt_count(), 7);
    drop(s);
    close(h).await;
}

async fn review_read_budget_continues_on_the_same_channel() {
    use cortex_core::lifecycle::{completion, event_tx};
    use sha2::{Digest, Sha256};

    let p = Project::new();
    let bytes = "Review line.\n".repeat(2002);
    std::fs::write(p.0.join("review-budget.txt"), &bytes).unwrap();
    let host = p.host().await;
    let owner = host
        .create(
            "review".into(),
            "Review retained source".into(),
            "owner".into(),
        )
        .await
        .unwrap();
    let store = p.store();
    store.write(|db| {
        db.execute("UPDATE runtime_tasks SET state='REVIEWING',revision=1 WHERE task_id='review'", [])?;
        db.execute("INSERT INTO runtime_nodes VALUES ('review',1,'review','worker-code-reviewer','Review','[]','[\"review-budget.txt\"]','review','running','review-a',NULL)", [])?;
        event_tx(db, "review", "REVIEW_PACKET", json!({"assignment_ref":"review-a","node":"review",
            "packet":{"changed_files":{"files":[{"path":"review-budget.txt","change":"written",
                "current_sha256":format!("{:x}", Sha256::digest(bytes.as_bytes()))}],"complete":true,"total":1},
                "read_scope_covers_change":true,"outside_read_scope":[]}}))?;
        event_tx(db, "review", "REVIEW_STARTED", json!({"assignment_ref":"review-a","revision":1,"node":"review"}))?;
        Ok(())
    }).unwrap();
    let mut route = p.route();
    route.deadline = Duration::from_secs(75);
    let driver = host
        .dispatch(
            "review".into(),
            owner,
            SessionRole::Worker {
                assignment: "review-a".into(),
            },
            route,
        )
        .await
        .unwrap();
    assert_eq!(
        driver
            .prompt("fixture-review-read-budget")
            .await
            .unwrap()
            .stop_reason,
        "end_turn"
    );
    store.read(|db| {
        assert!(completion::review_coverage_missing_tx(db, "review", "review-a", &json!({"verdict":"APPROVE"}))?.is_empty());
        assert_eq!(db.query_row("SELECT count(*) FROM runtime_events WHERE task_id='review' AND type='NATIVE_REVIEW_READ_BUDGET_YIELDED'", [], |r| r.get::<_, i64>(0))?, 1);
        assert_eq!(db.query_row("SELECT count(*) FROM runtime_events WHERE task_id='review' AND type='NATIVE_TURN_DEGENERATE'", [], |r| r.get::<_, i64>(0))?, 0);
        Ok(())
    }).unwrap();
    driver.shutdown().await.unwrap();
    close(host).await;
}

/// Exercise the normal recovery-prompt producer after a real ACP compaction
/// signal. The durable journal is seeded to control edition/order edge cases.
async fn reviewer_capsule_recovery(baseline: bool) {
    use cortex_core::lifecycle::event_tx;
    use sha2::{Digest, Sha256};

    let p = Project::new();
    let host = p.host().await;
    let owner = host
        .create(
            "review".into(),
            "Review retained source".into(),
            "owner".into(),
        )
        .await
        .unwrap();
    let other = host
        .create("other".into(), "Separate task".into(), "owner".into())
        .await
        .unwrap();
    let store = p.store();
    store.write(|db| {
        db.execute("UPDATE runtime_tasks SET state='REVIEWING',revision=1 WHERE task_id='review'", [])?;
        db.execute("INSERT INTO runtime_nodes VALUES ('review',1,'_sprint_revision_review_1','worker-code-reviewer','Review','[]','[\"docs\"]','review','running','review-a',NULL)", [])?;
        for n in 0..800 {
            event_tx(db, "review", "LEGACY_DECISION", json!({"row":n,"text":"older activity ".repeat(100)}))?;
        }
        for n in 0..80 {
            event_tx(db, "review", "USER_STEERING", json!({"text":format!("Constraint {n}: {}", "old ".repeat(150))}))?;
        }
        event_tx(db, "review", "USER_STEERING", json!({"text":"Keep the current approval rule."}))?;
        // A packet for another assignment of the same task cannot fill this gap.
        event_tx(db, "review", "REVIEW_PACKET", json!({"assignment_ref":"prior-a","node":"_sprint_revision_review_1","packet":{"marker":"prior"}}))?;
        Ok(())
    }).unwrap();
    let driver = host
        .dispatch(
            "review".into(),
            owner,
            SessionRole::Worker {
                assignment: "review-a".into(),
            },
            p.route(),
        )
        .await
        .unwrap();
    let attempt: String = store.read(|db| Ok(db.query_row(
        "SELECT attempt_id FROM delegation_provisioning WHERE task_id='review' AND idempotency_key='review-a' AND engine_session_ref=? AND status='ready'", [driver.session_id()], |r| r.get(0),
    )?)).unwrap();
    if baseline {
        let prompt = format!(
            "fixture-review-capsule:{}",
            json!({"limit":120_000,"fields":{
            "/task":"review","/revision":1,"/review_packet":null,"/current_nodes/0/node":"_sprint_revision_review_1",
            "/recipient/attempt":attempt,"/recipient/assignment":"review-a"}})
        );
        assert_eq!(
            driver.prompt(&prompt).await.unwrap().stop_reason,
            "end_turn"
        );
        driver.shutdown().await.unwrap();
        close(host).await;
        println!(
            "Sealed baseline still sent generic event history and no reviewer packet projection"
        );
        return;
    }
    let common = json!({"/task":"review","/revision":1,"/review_node":"_sprint_revision_review_1","/review_objective":"Review","/read_scope":["docs"],
        "/recipient/attempt":attempt,"/recipient/assignment":"review-a",
        "/retained_decisions":null,"/retained_user_messages":null,"/current_nodes":null,
        "/clipping/0/section":"constraints"});
    let probe = |status: &str, compact: Option<&str>, fields: Value| {
        let mut common = common.clone();
        let map = common.as_object_mut().unwrap();
        map.insert("/review_packet/status".into(), json!(status));
        map.extend(fields.as_object().unwrap().clone());
        format!(
            "fixture-review-capsule:{}",
            json!({"fields":common,"limit":20_000,"compact":compact,"contains":"Keep the current approval rule."})
        )
    };
    eprintln!("Reviewer capsule fixture: initial missing packet and compaction");
    // This first no-packet prompt is also the trigger that opens a new generation.
    assert_eq!(
        driver
            .prompt(&probe("missing", Some("compact-initial"), json!({})))
            .await
            .unwrap()
            .stop_reason,
        "end_turn"
    );
    eprintln!("Reviewer capsule fixture: seed the current packet edition");
    let packet = json!({"read_scope":["docs"],"read_scope_covers_change":true,
        "changed_files":{"complete":true,"total":1,"required":1},
        "predecessor_reports":[{"report_id":"r_123456789abc","node":"delivery","title":"Exact predecessor"}]});
    let (edition, binding) = store.write(|db| {
        let edition = event_tx(db, "review", "REVIEW_PACKET", json!({"assignment_ref":"review-a","node":"_sprint_revision_review_1","packet":packet}))?;
        let binding = event_tx(db, "review", "REVIEW_STARTED", json!({"assignment_ref":"review-a","revision":1,"node":"_sprint_revision_review_1"}))?;
        event_tx(db, "other", "REVIEW_PACKET", json!({"assignment_ref":"review-a","node":"_sprint_revision_review_1","packet":{"marker":"foreign"}}))?;
        Ok((edition,binding))
    }).unwrap();
    let digest = format!("{:x}", Sha256::digest(packet.to_string().as_bytes()));
    let fields = json!({"/review_packet/edition_event":edition,"/review_packet/binding_event":binding,
        "/review_packet/sha256":digest,"/review_packet/predecessor_reports/0/report_id":"r_123456789abc",
        "/review_packet/packet":null});
    eprintln!("Reviewer capsule fixture: current edition following compaction");
    assert_eq!(
        driver
            .prompt(&probe("current", Some("compact-current"), fields))
            .await
            .unwrap()
            .stop_reason,
        "end_turn"
    );
    eprintln!("Reviewer capsule fixture: full packet through the tool");
    let full = format!(
        "call:{}",
        json!({"name":"read_capsule","arguments":{},"__fixture_expect":{
        "/result/isError":false,"/result/structuredContent/review_packet/edition_event":edition,
        "/result/structuredContent/review_packet/packet":packet,
        "/result/structuredContent/review_packet/sha256":digest,
        "/result/structuredContent/recipient/attempt":attempt}})
    );
    // The full read also confirms the delivery in this generation.
    assert_eq!(driver.prompt(&full).await.unwrap().stop_reason, "end_turn");
    // Open another generation on the same live attempt. A newer binding without
    // its refreshed packet must not recover the old edition.
    eprintln!("Reviewer capsule fixture: seed a rebind without its packet");
    let rebound = store
        .write(|db| {
            let rebound = event_tx(
                db,
                "review",
                "REVIEW_STARTED",
                json!({"assignment_ref":"review-a","rebind":1}),
            )?;
            Ok(rebound)
        })
        .unwrap();
    eprintln!("Reviewer capsule fixture: observe compaction before stale packet");
    assert_eq!(
        driver
            .prompt("fixture-review-compact:compact-rebound")
            .await
            .unwrap()
            .stop_reason,
        "end_turn"
    );
    assert_eq!(driver.prompt(&probe("stale", Some("compact-stale"),
        json!({"/review_packet/edition_event":null,"/review_packet/predecessor_reports":null}))).await.unwrap().stop_reason, "end_turn");
    eprintln!("Reviewer capsule fixture: seed the next edition");
    let refreshed = store.write(|db| {
        let big = json!({"read_scope":["docs"],"read_scope_covers_change":true,
            "changed_files":{"complete":true,"total":1,"required":1},"detail":"evidence ".repeat(5000)});
        Ok(event_tx(db, "review", "REVIEW_PACKET", json!({"assignment_ref":"review-a","node":"_sprint_revision_review_1",
            "packet":big,"refreshed_from":edition}))?)
    }).unwrap();
    assert_eq!(
        driver
            .prompt(&probe(
                "current",
                None,
                json!({"/review_packet/edition_event":refreshed,
        "/review_packet/binding_event":rebound,"/review_packet/packet":null})
            ))
            .await
            .unwrap()
            .stop_reason,
        "end_turn"
    );
    eprintln!("Reviewer capsule fixture: large packet readback");
    let deferred = format!(
        "call:{}",
        json!({"name":"read_capsule","arguments":{},"__fixture_expect":{
        "/result/isError":false,"/result/structuredContent/deferred":true,
        "/result/structuredContent/complete":false}})
    );
    assert_eq!(
        driver.prompt(&deferred).await.unwrap().stop_reason,
        "end_turn"
    );
    driver.shutdown().await.unwrap();

    eprintln!("Reviewer capsule fixture: coordinator role isolation");
    let coordinator = host
        .dispatch(
            "other".into(),
            other.clone(),
            SessionRole::Coordinator,
            p.route(),
        )
        .await
        .unwrap();
    eprintln!("Reviewer capsule fixture: coordinator connected");
    let ordinary = format!(
        "fixture-review-capsule:{}",
        json!({"limit":120_000,"fields":{
        "/task":"other","/review_packet":null,"/current_nodes":[],"/recipient/role":"coordinator"}})
    );
    assert_eq!(
        coordinator.prompt(&ordinary).await.unwrap().stop_reason,
        "end_turn"
    );
    coordinator.shutdown().await.unwrap();

    store.write(|db| {
        db.execute("UPDATE runtime_tasks SET state='EXECUTING',revision=1 WHERE task_id='other'", [])?;
        db.execute("INSERT INTO runtime_nodes VALUES ('other',1,'work','worker-general','Work','[]','[]','execution','running','worker-a',NULL)", [])?;
        Ok(())
    }).unwrap();
    eprintln!("Reviewer capsule fixture: execution role isolation");
    let worker = host
        .dispatch(
            "other".into(),
            other,
            SessionRole::Worker {
                assignment: "worker-a".into(),
            },
            p.route(),
        )
        .await
        .unwrap();
    let ordinary = format!(
        "fixture-review-capsule:{}",
        json!({"limit":120_000,"fields":{
        "/task":"other","/review_packet":null,"/current_nodes/0/node":"work","/recipient/assignment":"worker-a"}})
    );
    assert_eq!(
        worker.prompt(&ordinary).await.unwrap().stop_reason,
        "end_turn"
    );
    worker.shutdown().await.unwrap();
    close(host).await;
    println!("Reviewer recovery after ACP compaction passed: exact task, attempt and packet editions, clipping, missing/stale controls, deferred full read and role isolation");
}

async fn result_failure_and_review_refusal_are_not_acceptance() {
    use sha2::{Digest, Sha256};
    for stage in ["execution", "review"] {
        let p = Project::new();
        let path = p.0.join("work.txt");
        let initial = "reviewed bytes";
        let initial_hash = format!("{:x}", Sha256::digest(initial.as_bytes()));
        std::fs::write(&path, initial).unwrap();
        let h = p.host().await;
        let o = h
            .create("t".into(), "Work".into(), "owner".into())
            .await
            .unwrap();
        let s = p.store();
        s.write(|db| {
            db.execute("UPDATE runtime_tasks SET state=?,revision=1 WHERE task_id='t'",
                [if stage=="review" {"REVIEWING"} else {"EXECUTING"}])?;
            db.execute("INSERT INTO runtime_nodes VALUES ('t',1,'n',?,'Work','[]','[]',?,'running','a',NULL)",
                (if stage=="review" {"worker-code-reviewer"} else {"worker-backend-dev"}, stage))?;
            if stage == "review" {
                cortex_core::lifecycle::event_tx(db, "t", "REVIEW_PACKET", json!({"assignment_ref":"a",
                    "packet":{"read_scope_covers_change":true,"changed_files":{"complete":true,
                        "attribution_complete":true,
                        "files":[{"path":"work.txt","current_sha256":initial_hash,"required":true}]}}}))?;
            }
            Ok(())
        }).unwrap();
        let d = h
            .dispatch(
                "t".into(),
                o.clone(),
                SessionRole::Worker {
                    assignment: "a".into(),
                },
                p.route(),
            )
            .await
            .unwrap();
        let checked = |name: &str, arguments: Value, expected: Value| {
            format!(
                "call:{}",
                json!({"name":name,"arguments":arguments,"__fixture_expect":expected})
            )
        };
        let coverage =
            |expected| checked("read_capsule", json!({"review_coverage":true}), expected);
        if stage == "review" {
            h.create("other".into(), "Unrelated task".into(), "owner".into())
                .await
                .unwrap();
            let (own, other) = s
                .write(|db| {
                    let own = cortex_core::lifecycle::event_tx(
                        db,
                        "t",
                        "USER_STEERING",
                        json!({"text":"Owner review constraint","request":"current-steering"}),
                    )?;
                    let other = cortex_core::lifecycle::event_tx(
                        db,
                        "other",
                        "USER_STEERING",
                        json!({"text":"Other task constraint","request":"other-steering"}),
                    )?;
                    Ok((own, other))
                })
                .unwrap();
            d.prompt(&checked(
                "read_capsule",
                json!({}),
                json!({
                    "/result/isError":false,
                    "/result/structuredContent/constraints/0/id":format!("steering:{own}")
                }),
            ))
            .await
            .unwrap();
            d.prompt(&checked("read_source", json!({"source_ref":format!("steering:{own}:constraint")}),
                json!({"/result/isError":false,"/result/structuredContent/chunk":"Owner review constraint"}))).await.unwrap();
            d.prompt(&checked("read_source", json!({"source_ref":format!("steering:{other}:constraint")}),
                json!({"/result/isError":true,"/result/structuredContent/code":"unknown_source_ref"}))).await.unwrap();

            d.prompt(&coverage(json!({
                "/result/isError":false,
                "/result/structuredContent/status":"observed",
                "/result/structuredContent/all_current_versions_read":false,
                "/result/structuredContent/listed_packet_versions_current":true,
                "/result/structuredContent/covered_count":0,
                "/result/structuredContent/files/0/path":"work.txt",
                "/result/structuredContent/files/0/status":"read_required",
                "/result/structuredContent/files/0/current_sha256":initial_hash,
                "/result/structuredContent/files/0/current_read":false
            })))
            .await
            .unwrap();
            d.prompt(&checked(
                "project_read",
                json!({"path":"work.txt"}),
                json!({
                    "/result/isError":false,
                    "/result/structuredContent/sha256":initial_hash
                }),
            ))
            .await
            .unwrap();
            d.prompt(&coverage(json!({
                "/result/isError":false,
                "/result/structuredContent/all_current_versions_read":true,
                "/result/structuredContent/covered_count":1,
                "/result/structuredContent/files":[]
            })))
            .await
            .unwrap();

            // The receipt belongs to exact bytes. The advisory preflight may
            // see a new version, but cannot rebind the runtime review packet.
            let current = "changed during review";
            let current_hash = format!("{:x}", Sha256::digest(current.as_bytes()));
            std::fs::write(&path, current).unwrap();
            d.prompt(&coverage(json!({
                "/result/isError":false,
                "/result/structuredContent/all_current_versions_read":false,
                "/result/structuredContent/listed_packet_versions_current":false,
                "/result/structuredContent/files/0/path":"work.txt",
                "/result/structuredContent/files/0/status":"changed_since_packet",
                "/result/structuredContent/files/0/current_sha256":current_hash,
                "/result/structuredContent/files/0/packet_sha256":initial_hash,
                "/result/structuredContent/files/0/current_read":false
            })))
            .await
            .unwrap();
            d.prompt(&checked(
                "project_write",
                json!({"path":"work.txt","content":"unauthorized",
                "expected_sha256":current_hash,"request_key":"review-write"}),
                json!({
                    "/error/data/code":"tool_not_offered"
                }),
            ))
            .await
            .unwrap();
            assert_eq!(std::fs::read_to_string(&path).unwrap(), current);
        } else {
            d.prompt(&coverage(json!({"/error/data/code":"invalid_arguments"})))
                .await
                .unwrap();
        }
        let mut args = with_sections(
            json!({"report":"# Retained failure","summary":"Incomplete work","checks":[],
            "request_key":"failed-result","assignment_outcome":"failed"}),
        );
        if stage == "review" {
            args["verdict"] = json!("APPROVE");
        } else {
            // A failure is accepted only as a named dead end: without its blocker it
            // is refused, correctably, and the same assignment stays active.
            d.prompt(&call("result_submit", args.clone()))
                .await
                .unwrap();
            let refused: String = s
                .read(|db| {
                    Ok(db.query_row(
                        "SELECT json_extract(payload_json,'$.code') FROM runtime_events
                         WHERE type='WORKER_RESULT_REFUSED' ORDER BY id DESC LIMIT 1",
                        [],
                        |r| r.get(0),
                    )?)
                })
                .unwrap();
            assert_eq!(refused, "assignment_blocker_required");
        }
        args["blocker"] = json!({"kind":"owner_decision",
            "detail":"Which of the two retained formats to keep is the owner's decision."});
        if stage == "review" {
            assert_eq!(
                d.prompt(&call("result_submit", args))
                    .await
                    .unwrap()
                    .stop_reason,
                "refusal"
            );
        } else {
            submit_result(&h, &d, "t", &o, "a", args).await;
        }
        s.read(|db| {
            let status: String = db.query_row(
                "SELECT status FROM runtime_nodes WHERE assignment_ref='a'",
                [],
                |r| r.get(0),
            )?;
            assert_eq!(
                status,
                if stage == "review" {
                    "running"
                } else {
                    "failed"
                }
            );
            assert_eq!(
                db.query_row("SELECT count(*) FROM reports", [], |r| r.get::<_, i64>(0))?,
                if stage == "review" { 0 } else { 1 }
            );
            Ok(())
        })
        .unwrap();
        assert_ne!(h.state("t".into()).await.unwrap(), TaskState::Completed);
        d.shutdown().await.unwrap();
        drop(s);
        close(h).await;
    }
}

async fn reconcile_verified_work(
    p: &Project,
    h: &NativeHost,
    task: &str,
    owner: &cortex_core::ownership::OwnerEpoch,
    step: Value,
    text: &str,
) -> Value {
    assert_eq!(step["state"], "RECONCILING", "{step}");
    let coordinator = h
        .dispatch(
            task.into(),
            owner.clone(),
            SessionRole::Coordinator,
            p.route(),
        )
        .await
        .unwrap();
    coordinator
        .prompt(&call("synthesis_submit", json!({"text":text})))
        .await
        .unwrap();
    coordinator.shutdown().await.unwrap();
    let completed = h.advance(task.into(), owner.clone()).await.unwrap();
    assert_eq!(completed["state"], "COMPLETED", "{completed}");
    completed
}

/// Authorize the exact review split through a dispatched coordinator session.
async fn choose_review_repair(
    p: &Project,
    h: &NativeHost,
    task: &str,
    owner: &cortex_core::ownership::OwnerEpoch,
    stopped: Value,
    expected: &[&str],
    reason: &str,
) -> Value {
    use cortex_core::lifecycle::automatic::{self, ConsultationAdmission, ConsultationDecision};
    assert_eq!(stopped["state"], "RECOVERING", "{stopped}");
    assert_eq!(stopped["assignments"], json!([]));
    let (event, request) = p
        .store()
        .write(|db| {
            let owed = automatic::owed(db, task)?.expect("pending review decision");
            assert_eq!(
                owed.evidence["reason"],
                "review_findings_require_coordinator"
            );
            let packet = &owed.evidence["review_recovery"];
            let nodes: Vec<_> = packet["assignments"]
                .as_array()
                .expect("offered repair split")
                .iter()
                .map(|job| job["node"].as_str().unwrap())
                .collect();
            assert_eq!(nodes, expected);
            if expected.is_empty() {
                assert_eq!(packet["evidence_nodes"], json!(["a"]));
            }
            assert!(automatic::resume_tx(db, task, owed.event)?.is_none());
            let ConsultationAdmission::Run(admission) =
                automatic::admit_consultation_tx(db, task, owed.event)?
            else {
                panic!("review decision unavailable")
            };
            Ok((owed.event, format!("stop:{}:{admission}", owed.event)))
        })
        .unwrap();
    let coordinator = h
        .dispatch(
            task.into(),
            owner.clone(),
            SessionRole::TechnicalRecovery {
                request,
                action: "retry".into(),
            },
            p.route(),
        )
        .await
        .unwrap();
    coordinator
        .prompt(&call(
            cortex_core::channels::TECHNICAL_RECOVERY_TOOL,
            json!({"decision":"retry","strategy":"targeted_repair","reason":reason}),
        ))
        .await
        .unwrap();
    coordinator.shutdown().await.unwrap();
    p.store()
        .write(|db| {
            automatic::finish_consultation_tx(db, task, event, ConsultationDecision::Retry)?;
            let chosen = automatic::owed(db, task)?.expect("accepted review decision");
            assert_eq!(chosen.evidence["strategy"], "targeted_repair");
            let resumed = automatic::resume_tx(db, task, chosen.event)?.expect("authorized repair");
            assert_eq!(resumed["resume"], "execution");
            Ok(())
        })
        .unwrap();
    h.advance(task.into(), owner.clone()).await.unwrap()
}

async fn approve_journey_phase(
    p: &Project,
    h: &NativeHost,
    owner: &cortex_core::ownership::OwnerEpoch,
    step: Value,
    advance: &str,
    submitted_plan: Option<&Value>,
) -> Value {
    assert_eq!(step["state"], "PLANNING", "{step}");
    let phase = p
        .store()
        .read(|db| cortex_core::lifecycle::completion::pending_phase(db, "journey"))
        .unwrap()
        .expect("pending coordinator phase");
    assert_eq!(phase["advance"], advance, "{phase}");
    let event = phase["readiness_event"].as_i64().expect("readiness event");
    let tool = format!("start_{advance}");
    let coordinator = h
        .dispatch(
            "journey".into(),
            owner.clone(),
            SessionRole::Coordinator,
            p.route(),
        )
        .await
        .unwrap();
    let request_key = format!("advance-{event}");
    let other_tool = if advance == "review" {
        "start_verification"
    } else {
        "start_review"
    };
    let wrong_phase = format!(
        "call:{}",
        json!({
            "name":other_tool,
            "arguments":{"request_key":request_key},
            "__fixture_expect":{
                "/result/isError":true,
                "/result/structuredContent/code":"stale_phase_decision",
            }
        })
    );
    assert_eq!(
        coordinator.prompt(&wrong_phase).await.unwrap().stop_reason,
        "end_turn"
    );
    if let Some(submitted_plan) = submitted_plan {
        let mut plan = submitted_plan.clone();
        fixture_choices::fill_plan_choices(&mut plan);
        let duplicate = format!("call:{}", json!({
            "name":"plan_submit","arguments":{"request_key":request_key,"plan":plan},
            "__fixture_expect":{
                "/result/isError":true,
                "/result/structuredContent/code":"plan_phase_decision_required",
                "/result/structuredContent/recorded":false,
                "/result/structuredContent/recommended_call":{"name":tool,
                    "arguments":{"request_key":request_key}},
            }
        }));
        assert_eq!(
            coordinator.prompt(&duplicate).await.unwrap().stop_reason,
            "end_turn"
        );
    }
    assert_eq!(
        h.state("journey".into()).await.unwrap(),
        TaskState::Planning
    );
    assert_eq!(
        p.store()
            .read(|db| cortex_core::lifecycle::completion::pending_phase(db, "journey"))
            .unwrap(),
        Some(phase)
    );
    let prompt = format!(
        "call:{}",
        json!({
            "name":tool, "__no_defaults":true,
            "arguments":{"request_key":request_key},
            "__fixture_expect":{
                "/result/isError":false,
                "/result/structuredContent/state":"PLAN_READY",
            }
        })
    );
    assert_eq!(
        coordinator.prompt(&prompt).await.unwrap().stop_reason,
        "end_turn"
    );
    coordinator.shutdown().await.unwrap();
    h.advance("journey".into(), owner.clone()).await.unwrap()
}

async fn native_plan_review_verification_journey(
    restart: bool,
    failing: bool,
    fix: bool,
    truncated: bool,
    verifier: Option<&command_acceptance::VerifierInputs>,
) {
    let p = Project::new();
    assert!(std::process::Command::new("/usr/bin/git")
        .args(["init", "-q"])
        .current_dir(&p.0)
        .status()
        .unwrap()
        .success());
    std::fs::write(p.0.join("work.txt"), "before").unwrap();
    let mut h = p.host().await;
    let o = h
        .create("journey".into(), "Implement fixture".into(), "owner".into())
        .await
        .unwrap();
    if let Some(inputs) = verifier {
        inputs.prepare(&p.0);
    }
    let coordinator = h
        .dispatch(
            "journey".into(),
            o.clone(),
            SessionRole::Coordinator,
            p.route(),
        )
        .await
        .unwrap();
    let verification = if let Some(inputs) = verifier {
        json!([inputs.argv()])
    } else if truncated {
        json!([[
            "/usr/bin/dd",
            "if=/dev/zero",
            "bs=1048577",
            "count=1",
            "status=none"
        ]])
    } else if failing {
        json!([["/bin/false"]])
    } else {
        json!([["/usr/bin/cmp", "/dev/null", "/dev/null"]])
    };
    let plan = json!({"tasks":[{"id":"work","role":"general","objective":"Change work.txt","dependencies":[],
        "scope":["work.txt","after-terminal-write.txt"],"model":"auto"}],"verification":verification});
    // Invalid proposals cannot change the task, create nodes or consume the key; each is
    // a correctable content error (isError with its code), not an authority refusal.
    for bad in [
        json!({"tasks":[],"verification":[["true"]]}),
        json!({"tasks":[{"id":"work","role":"code-reviewer","objective":"Reserved","dependencies":[],"scope":["."],"model":"auto"}],"verification":[["true"]]}),
        json!({"tasks":[{"id":"work","role":"general","objective":"Cycle","dependencies":["work"],"scope":["."],"model":"auto"}],"verification":[["true"]]}),
        json!({"tasks":[{"id":"work","role":"general","objective":"Escape","dependencies":[],"scope":["../private"],"model":"auto"}],"verification":[["true"]]}),
        json!({"tasks":[{"id":"work","role":"general","objective":"Shell","dependencies":[],"scope":["."],"model":"auto"}],"verification":[["true","&&","false"]]}),
    ] {
        let stop = coordinator
            .prompt(&call(
                "plan_submit",
                json!({"plan":bad,"request_key":"bad"}),
            ))
            .await
            .unwrap()
            .stop_reason;
        // A schema-invalid plan is an argument refusal; a schema-valid one the runtime
        // refuses is a correctable content error (end_turn with isError).
        assert!(stop == "refusal" || stop == "end_turn", "{bad}: {stop}");
        assert_eq!(
            h.state("journey".into()).await.unwrap(),
            TaskState::Planning
        );
    }
    if !verification_available(&p.0) {
        assert_eq!(
            coordinator
                .prompt(&call(
                    "plan_submit",
                    json!({"plan":plan,"request_key":"unavailable"})
                ))
                .await
                .unwrap()
                .stop_reason,
            "end_turn"
        );
        assert_eq!(
            h.state("journey".into()).await.unwrap(),
            TaskState::Planning
        );
        p.store()
            .read(|db| {
                let count: i64 = db.query_row(
                    "SELECT count(*) FROM runtime_events WHERE type='PLAN_ACCEPTED'",
                    [],
                    |r| r.get(0),
                )?;
                assert_eq!(count, 0);
                Ok(())
            })
            .unwrap();
        coordinator.shutdown().await.unwrap();
        close(h).await;
        println!("native verification unavailable: plan refused without acceptance");
        assert!(
            verifier.is_none(),
            "required read-only verifier unavailable; no compiler payload was launched"
        );
        return;
    }
    let proposal = call("plan_submit", json!({"plan":plan,"request_key":"plan"}));
    assert_eq!(
        coordinator.prompt(&proposal).await.unwrap().stop_reason,
        "end_turn"
    );
    assert_eq!(
        coordinator.prompt(&proposal).await.unwrap().stop_reason,
        "end_turn"
    );
    coordinator.shutdown().await.unwrap();
    let step = h.advance("journey".into(), o.clone()).await.unwrap();
    assert_eq!(step["state"], "EXECUTING", "admitted verifier plan: {step}");
    let a = step["assignments"][0]["assignment_ref"]
        .as_str()
        .expect("worker assignment missing after plan admission")
        .to_owned();
    let worker = h
        .dispatch(
            "journey".into(),
            o.clone(),
            SessionRole::Worker {
                assignment: a.clone(),
            },
            p.native_writer_route(),
        )
        .await
        .unwrap();
    // The truncated case is about the verification output (dd, below). The changed
    // file stays readable: a single line past project_read's line bound can never be
    // read completely, which is a reviewer dead end, not an approval.
    // The worker's engine edits the file natively, inside its turn and without a
    // Cortex tool: the turn's change record attributes it to the task.
    let edit = worker
        .prompt(r#"native-write:{"path":"work.txt","content":"after"}"#)
        .await
        .unwrap();
    assert_eq!(edit.stop_reason, "end_turn");
    assert_eq!(
        std::fs::read_to_string(p.0.join("work.txt")).unwrap(),
        "after"
    );
    let _ = truncated;
    let result = json!({"report":"# Work\n\nFixture file changed.","summary":"Changed the fixture file.","checks":[],"request_key":"result"});
    let reported = worker
        .prompt(&format!(
            "call:{}",
            json!({"name":"result_submit","arguments":with_sections(result),
            "__fixture_delayed_terminal_ack":true})
        ))
        .await
        .expect("the result-only writer turn must return its ACP reply");
    assert_eq!(reported.stop_reason, "end_turn");
    assert!(!p.0.join("after-terminal-write.txt").exists());
    let receipt = h
        .result_receipt("journey".into(), o.clone(), a.clone(), "result".into())
        .await
        .unwrap()
        .expect("exact result receipt missing");
    assert_eq!(receipt["assignment_ref"], a);
    assert_eq!(receipt["outcome"], "recorded");
    assert_eq!(receipt["certified"], false);
    p.store().read(|db| {
        let mut turns = db.prepare(
            "SELECT change.payload_json FROM runtime_events start
             JOIN trusted_channels c ON c.task_id=start.task_id
               AND c.channel_id=json_extract(start.payload_json,'$.channel_id') AND c.assignment_id=?
             JOIN runtime_events change ON change.task_id=start.task_id AND change.id>start.id
               AND change.type='NATIVE_WRITER_TURN_CHANGES'
               AND json_extract(change.payload_json,'$.turn')=json_extract(start.payload_json,'$.turn')
               AND json_extract(change.payload_json,'$.channel_id')=c.channel_id
             WHERE start.task_id='journey' AND start.type='NATIVE_WRITER_TURN_STARTED'
             ORDER BY start.id"
        )?;
        let rows = turns.query_map([&a], |row| row.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        assert_eq!(rows.len(), 2);
        for (raw, expected_paths) in rows.iter().zip([json!(["work.txt"]), json!([])]) {
            let change: Value = serde_json::from_str(raw)?;
            assert_eq!(change["native_mutation"], true);
            assert_eq!(change["changed_paths_complete"], true, "{change}");
            assert_eq!(change["changed_paths"], expected_paths, "{change}");
        }
        Ok(())
    }).unwrap();
    // A report never stands in for a process wait or begins verification.
    assert_eq!(
        h.advance("journey".into(), o.clone()).await.unwrap()["state"],
        "EXECUTING"
    );
    worker.shutdown().await.unwrap();
    // Another actor's uncommitted file in the shared checkout, changed outside any
    // turn or command of this task stays outside the packet.
    std::fs::write(p.0.join("unrelated.txt"), "someone else's work").unwrap();
    let ready = h.advance("journey".into(), o.clone()).await.unwrap();
    let mut step = approve_journey_phase(&p, &h, &o, ready, "review", Some(&plan)).await;
    assert_eq!(step["state"], "REVIEWING");
    assert_eq!(step["assignments"][0]["role"], "worker-code-reviewer");
    let listed = &step["assignments"][0]["review_packet"]["changed_files"];
    let required = |path: &str| {
        listed["files"]
            .as_array()
            .unwrap()
            .iter()
            .find(|f| f["path"] == path)
            .map(|f| f["required"].clone())
    };
    assert_eq!(listed["attribution_complete"], true, "{listed}");
    assert_eq!(required("work.txt"), Some(json!(true)), "{listed}");
    assert_eq!(required("unrelated.txt"), None, "{listed}");
    // The binding stays with the recorded packet, not in the reviewer's brief.
    assert!(step["assignments"][0]["review_packet"]["review_binding"].is_null());
    if !restart {
        // It keeps changing during the review: no re-binding, no refusal below.
        std::fs::write(p.0.join("unrelated.txt"), "changed again").unwrap();
    }
    if restart {
        let before = step["assignments"][0]["assignment_ref"].clone();
        close(h).await;
        h = p.host().await;
        step = h.advance("journey".into(), o.clone()).await.unwrap();
        assert_eq!(step["assignments"][0]["assignment_ref"], before);
    }
    let mut review = h
        .dispatch(
            "journey".into(),
            o.clone(),
            SessionRole::Worker {
                assignment: step["assignments"][0]["assignment_ref"]
                    .as_str()
                    .unwrap()
                    .into(),
            },
            p.route(),
        )
        .await
        .unwrap();
    if restart {
        use cortex_core::lifecycle::automatic::{
            self, ConsultationAdmission, ConsultationDecision,
        };

        review
            .prompt("Read the fixture, then stop before reporting.")
            .await
            .unwrap();
        let old = step["assignments"][0]["assignment_ref"].clone();
        let (_service_stop, stopped) = tokio::sync::watch::channel(true);
        review
            .shutdown_worker_for_service_stop(stopped)
            .await
            .unwrap();
        close(h).await;
        h = p.host().await;
        step = h.advance("journey".into(), o.clone()).await.unwrap();
        assert_eq!(step["state"], "RECOVERING", "{step}");
        assert!(step["assignments"].as_array().unwrap().is_empty(), "{step}");
        let store = p.store();
        let (event, request) = store
            .write(|db| {
                let pending = automatic::owed(db, "journey")?.expect("interrupted review decision");
                assert_eq!(pending.evidence["reason"], "runtime_restart");
                assert_eq!(
                    pending.evidence["interrupted_review"]["assignment_ref"],
                    old
                );
                assert_eq!(pending.evidence["interrupted_review"]["revision"], 1);
                assert!(automatic::resume_tx(db, "journey", pending.event)?.is_none());
                let ConsultationAdmission::Run(admission) =
                    automatic::admit_consultation_tx(db, "journey", pending.event)?
                else {
                    panic!("interrupted review decision unavailable");
                };
                Ok((pending.event, format!("stop:{}:{admission}", pending.event)))
            })
            .unwrap();
        let coordinator = h
            .dispatch(
                "journey".into(),
                o.clone(),
                SessionRole::TechnicalRecovery {
                    request: request.clone(),
                    action: "retry".into(),
                },
                p.route(),
            )
            .await
            .unwrap();
        let turn = coordinator
            .prompt(&call(
                cortex_core::channels::TECHNICAL_RECOVERY_TOOL,
                json!({"decision":"retry","strategy":"resume_review",
                    "reason":"The service interrupted review before its verdict. Complete independent review of the unchanged producer result."}),
            ))
            .await
            .unwrap();
        assert_eq!(turn.stop_reason, "end_turn");
        coordinator.shutdown().await.unwrap();
        let (decision, scoped) = store
            .write(|db| {
                assert_eq!(
                    cortex_core::channels::technical_recovery_decision(db, "journey", &request)?
                        .as_deref(),
                    Some("retry")
                );
                automatic::finish_consultation_tx(
                    db,
                    "journey",
                    event,
                    ConsultationDecision::Retry,
                )?;
                let selected =
                    automatic::owed(db, "journey")?.expect("accepted review continuation");
                assert_eq!(selected.evidence["strategy"], "resume_review");
                Ok((selected.event, selected.evidence["interrupted_review"]["task_files"] == true))
            })
            .unwrap();
        let snapshot = h
            .observe_review_recovery(
                "journey",
                &o,
                scoped.then(|| old.as_str().expect("old review assignment")),
            )
            .await
            .unwrap()
            .expect("fresh review checkout evidence");
        store
            .write(|db| {
                let resumed = automatic::resume_with_review_snapshot_tx(
                    db,
                    "journey",
                    decision,
                    Some(&snapshot),
                )?
                .expect("review continuation receipt");
                assert_eq!(resumed["resume"], "reviewing", "{resumed}");
                assert_eq!(domain::task_tx(db, "journey")?, (TaskState::Reviewing, 1));
                Ok(())
            })
            .unwrap();
        drop(store);
        step = h.advance("journey".into(), o.clone()).await.unwrap();
        assert_eq!(step["state"], "REVIEWING", "{step}");
        assert_ne!(step["assignments"][0]["assignment_ref"], old);
        review = h
            .dispatch(
                "journey".into(),
                o.clone(),
                SessionRole::Worker {
                    assignment: step["assignments"][0]["assignment_ref"]
                        .as_str()
                        .unwrap()
                        .into(),
                },
                p.route(),
            )
            .await
            .unwrap();
    }
    review_reads(
        &p,
        &review,
        "journey",
        step["assignments"][0]["assignment_ref"].as_str().unwrap(),
    )
    .await;
    let mut result = json!({"report":"# Independent review\n\nObserved fixture file and worker report.","summary":"Reviewed the fixture.",
        "checks":[],"verdict":if fix{"REQUEST_CHANGES"}else{"APPROVE"},"request_key":"review",
        "findings":if fix{json!([{"node":"work","files":["work.txt"],"fix":"Make the fixture correct.","cross_cutting":false}])}else{json!([])}});
    if restart {
        use sha2::{Digest, Sha256};
        let assignment = step["assignments"][0]["assignment_ref"]
            .as_str()
            .unwrap()
            .to_owned();
        let refusal = || {
            p.store()
                .read(|db| {
                    let raw: String = db.query_row(
                        "SELECT payload_json FROM runtime_events WHERE task_id='journey' AND type='WORKER_RESULT_REFUSED'
                         AND json_extract(payload_json,'$.assignment_ref')=? ORDER BY id DESC LIMIT 1",
                        [&assignment],
                        |r| r.get(0),
                    )?;
                    Ok(serde_json::from_str::<Value>(&raw)?)
                })
                .unwrap()
        };
        let first_change = "changed during review";
        let first_hash = format!("{:x}", Sha256::digest(first_change.as_bytes()));
        std::fs::write(p.0.join("work.txt"), first_change).unwrap();
        let expect = |args: Value, expected: Value| {
            format!(
                "call:{}",
                json!({
                    "name":"result_submit","arguments":with_sections(args),"__fixture_expect":expected
                })
            )
        };
        review
            .prompt(&expect(
                result.clone(),
                json!({
                    "/result/isError":true,
                    "/result/structuredContent/code":"review_project_revision_changed",
                    "/result/structuredContent/inline_reads/delivered_as_read":true,
                    "/result/structuredContent/inline_reads/items/0/path":"work.txt",
                    "/result/structuredContent/inline_reads/items/0/sha256":first_hash,
                }),
            ))
            .await
            .unwrap();
        p.store().read(|db|{
            assert_eq!(db.query_row("SELECT count(*) FROM runtime_nodes WHERE stage='review' AND status='running' AND result_json IS NULL",[],|r|r.get::<_,i64>(0))?,1);
            assert_eq!(db.query_row("SELECT count(*) FROM reports",[],|r|r.get::<_,i64>(0))?,1);
            Ok(())
        }).unwrap();
        assert_eq!(refusal()["code"], "review_project_revision_changed");
        // Only the first rebind delivers current bytes inline. A second change
        // invalidates that read and exercises the ordinary coverage refusal.
        let second_change = "changed again during review";
        let second_hash = format!("{:x}", Sha256::digest(second_change.as_bytes()));
        std::fs::write(p.0.join("work.txt"), second_change).unwrap();
        result["request_key"] = json!("review-rebind-again");
        review
            .prompt(&expect(
                result.clone(),
                json!({
                    "/result/isError":true,
                    "/result/structuredContent/code":"review_project_revision_changed"
                }),
            ))
            .await
            .unwrap();
        assert_eq!(refusal()["code"], "review_project_revision_changed");
        p.store().read(|db| {
            let sha: String = db.query_row(
                "SELECT json_extract(file.value,'$.current_sha256') FROM (
                    SELECT payload_json FROM runtime_events WHERE task_id='journey' AND type='REVIEW_PACKET'
                    AND json_extract(payload_json,'$.assignment_ref')=? ORDER BY id DESC LIMIT 1
                 ) p, json_each(p.payload_json,'$.packet.changed_files.files') file
                 WHERE json_extract(file.value,'$.path')='work.txt'",
                [&assignment], |r| r.get(0),
            )?;
            assert_eq!(sha, second_hash);
            Ok(())
        }).unwrap();
        result["request_key"] = json!("review-unread");
        review
            .prompt(&expect(result.clone(), json!({
                "/result/isError":true,
                "/result/structuredContent/code":"review_file_coverage_required",
                "/result/structuredContent/missing/0":"work.txt (current complete read is missing or stale)"
            })))
            .await
            .unwrap();
        let stale = refusal();
        assert_eq!(stale["code"], "review_file_coverage_required", "{stale}");
        assert_eq!(
            stale["missing"],
            json!(["work.txt (current complete read is missing or stale)"])
        );
        assert!(h
            .result_receipt(
                "journey".into(),
                o.clone(),
                assignment.clone(),
                "review-unread".into()
            )
            .await
            .unwrap()
            .is_none());
        p.store()
            .read(|db| {
                assert_eq!(
                    db.query_row("SELECT count(*) FROM reports", [], |r| r.get::<_, i64>(0))?,
                    1
                );
                Ok(())
            })
            .unwrap();
        // The reviewer re-reads what changed, then submits with a fresh request_key.
        review_reads(&p, &review, "journey", &assignment).await;
        result["request_key"] = json!("review-current");
    }
    submit_result(
        &h,
        &review,
        "journey",
        &o,
        step["assignments"][0]["assignment_ref"].as_str().unwrap(),
        result,
    )
    .await;
    review.shutdown().await.unwrap();
    let mut final_step = h.advance("journey".into(), o.clone()).await.unwrap();
    if fix {
        final_step = choose_review_repair(&p, &h, "journey", &o, final_step, &["work"], "The reviewer rejected work.txt. Correct that file and have the reviewer verify the new bytes.").await;
        assert_eq!(final_step["state"], "EXECUTING");
        let worker = h
            .dispatch(
                "journey".into(),
                o.clone(),
                SessionRole::Worker {
                    assignment: final_step["assignments"][0]["assignment_ref"]
                        .as_str()
                        .unwrap()
                        .into(),
                },
                p.route(),
            )
            .await
            .unwrap();
        std::fs::write(p.0.join("work.txt"), "fixed").unwrap();
        submit_result(&h,&worker,"journey",&o,final_step["assignments"][0]["assignment_ref"].as_str().unwrap(),json!({"report":"# Fix\n\nCorrected fixture.","summary":"Fixed the fixture.","checks":[],"request_key":"fix"})).await;
        worker.shutdown().await.unwrap();
        let ready = h.advance("journey".into(), o.clone()).await.unwrap();
        let step = approve_journey_phase(&p, &h, &o, ready, "review", None).await;
        assert_eq!(step["state"], "REVIEWING");
        let review = h
            .dispatch(
                "journey".into(),
                o.clone(),
                SessionRole::Worker {
                    assignment: step["assignments"][0]["assignment_ref"]
                        .as_str()
                        .unwrap()
                        .into(),
                },
                p.route(),
            )
            .await
            .unwrap();
        review_reads(
            &p,
            &review,
            "journey",
            step["assignments"][0]["assignment_ref"].as_str().unwrap(),
        )
        .await;
        submit_result(&h,&review,"journey",&o,step["assignments"][0]["assignment_ref"].as_str().unwrap(),json!({"report":"# Review fix\n\nFix verified.","summary":"Approved the fix.","checks":[],"verdict":"APPROVE","request_key":"approve-fix"})).await;
        review.shutdown().await.unwrap();
        final_step = h.advance("journey".into(), o.clone()).await.unwrap();
    }
    final_step = approve_journey_phase(
        &p,
        &h,
        &o,
        final_step,
        "verification",
        (!fix).then_some(&plan),
    )
    .await;
    if !failing && !truncated {
        assert_eq!(final_step["state"], "RECONCILING", "{final_step}");
        assert_eq!(p.store().read(|db|Ok(db.query_row(
            "SELECT count(*) FROM runtime_tasks WHERE task_id='journey' AND synthesis IS NOT NULL",[],|r|r.get::<_,i64>(0))?)).unwrap(),0);
        final_step = reconcile_verified_work(
            &p,
            &h,
            "journey",
            &o,
            final_step,
            "Reviewed work and runtime verification reconciled.",
        )
        .await;
    }
    assert_eq!(
        final_step["state"],
        if failing || truncated {
            "PLANNING"
        } else {
            "COMPLETED"
        }
    );
    p.store().read(|db|{
        let plans:i64=db.query_row("SELECT count(*) FROM runtime_events WHERE type='PLAN_ACCEPTED'",[],|r|r.get(0))?;
        assert_eq!(plans,1);
        let receipts:i64=db.query_row("SELECT count(*) FROM runtime_requests WHERE operation='verification_command'",[],|r|r.get(0))?;
        assert_eq!(receipts,1);
        let output:String=db.query_row("SELECT result_json FROM runtime_requests WHERE operation='native_command_output'",[],|r|r.get(0))?;
        let output:Value=serde_json::from_str(&output)?;
        assert_eq!(output["profile"],"native-readonly-landlock");
        assert_eq!(output["observation"]["complete"],!truncated);
        assert_eq!(output["observation"]["output_truncated"],truncated);
        assert_eq!(output["observation"]["exit_code"],if failing{1}else{0});
        if verifier.is_some() {
            assert_eq!(output["observation"]["stdout"], command_acceptance::VERIFIER_OUTPUT);
        }
        let event:String=db.query_row("SELECT type FROM runtime_events WHERE type IN ('VERIFICATION_FAILED','VERIFICATION_PASSED')",[],|r|r.get(0))?;
        assert_eq!(event,if failing||truncated{"VERIFICATION_FAILED"}else{"VERIFICATION_PASSED"});
        Ok(())
    }).unwrap();
    close(h).await;
    if let Some(inputs) = verifier {
        inputs.assert_effects(&p.0);
        println!("verifier: host input visible, ignored build output retained, non-ignored write did not persist and private store input was masked");
    }
}

/// A task in a plain project folder (no Git repository anywhere above it) runs its
/// whole lifecycle: plan acceptance with an execution baseline, a worker that writes a
/// file, an independent review told exactly which file changed, runtime verification
/// and completion. The project observation never stops it for a missing repository.
async fn plain_folder_task_runs_its_whole_lifecycle() {
    plain_folder_work(None).await;
}

async fn owner_finish_uses_the_runtime_verifier_only_when_needed() {
    for changed in [false, true] {
        assert!(
            plain_folder_work(Some(changed)).await,
            "native verification sandbox unavailable"
        );
    }
}

async fn check_private_call(
    driver: &workspace_service::native_sessions::SessionDriver,
    name: &str,
    args: Value,
    code: &str,
    stream: bool,
) {
    let encoded = call(name, args);
    let mut params: Value = serde_json::from_str(encoded.strip_prefix("call:").unwrap()).unwrap();
    params["__fixture_expect"] =
        json!({"/result/isError":true,"/result/structuredContent/code":code});
    if stream {
        params["__fixture_before"] =
            json!(["The private value was FxT0-", "X6aeD2x in this check."]);
    }
    assert_eq!(
        driver
            .prompt(&format!("call:{params}"))
            .await
            .unwrap()
            .stop_reason,
        "end_turn"
    );
}
async fn plain_folder_work(owner_finish: Option<bool>) -> bool {
    let private = std::env::args().nth(1).as_deref() == Some("credential-publication");
    let p = Project::new();
    assert!(std::fs::symlink_metadata(p.0.join(".git")).is_err());
    let outside = std::process::Command::new("/usr/bin/git")
        .args(["rev-parse", "--is-inside-work-tree"])
        .current_dir(&p.0)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .output()
        .unwrap();
    assert!(
        !outside.status.success(),
        "the fixture folder must be in no Git repository"
    );
    std::fs::write(p.0.join("work.txt"), "before").unwrap();
    let verification = if owner_finish.is_some() {
        std::fs::write(p.0.join("expected.txt"), "after").unwrap();
        std::fs::write(p.0.join("stable.txt"), "unchanged").unwrap();
        std::fs::write(p.0.join("reference.txt"), "unchanged").unwrap();
        json!([
            ["/usr/bin/cmp", "--", "work.txt", "expected.txt"],
            ["/usr/bin/cmp", "--", "stable.txt", "reference.txt"],
        ])
    } else {
        json!([["/usr/bin/cmp", "/dev/null", "/dev/null"]])
    };
    let h = p.host().await;
    let o = h
        .create("plain".into(), "Implement fixture".into(), "owner".into())
        .await
        .unwrap();
    if private {
        let store = p.store();
        store
            .write(|db| {
                db.execute(
                    "INSERT INTO workspace_projects VALUES ('project',?,'actor','now',1)",
                    [p.0.to_str()],
                )?;
                Ok(())
            })
            .unwrap();
        let create = json!({"protocol":{"major":1,"minor":8},"requestId":"draft","projectId":"project","actorId":"actor","operation":"tasks.create","target":"project","expectedVersion":"0","ownerEpoch":null,"payload":{"description":"Private publication test"}});
        let receipt = cortex_core::workspace::create_draft(&store, "project", "actor", &create)
            .unwrap()
            .receipt;
        h.bind_workspace(
            "project".into(),
            "actor".into(),
            receipt["target"].as_str().unwrap().into(),
            "plain".into(),
            o.clone(),
        )
        .await
        .unwrap();
    }
    let coordinator = h
        .dispatch(
            "plain".into(),
            o.clone(),
            SessionRole::Coordinator,
            p.route(),
        )
        .await
        .unwrap();
    let plan = json!({"tasks":[{"id":"work","role":"general","objective":"Change work.txt","dependencies":[],"scope":["work.txt"],"model":"auto"}],
        "verification":verification});
    if !verification_available(&p.0) {
        coordinator.shutdown().await.unwrap();
        close(h).await;
        println!("native verification unavailable: plain-folder lifecycle not run");
        return false;
    }
    if private {
        check_private_call(
            &coordinator,
            "outside_command",
            json!({"argv":["curl","-u","fixture:{fixture-private-a}"],"request_key":"refuse-raw"}),
            "credential_in_command_arguments",
            false,
        )
        .await;
        let mut unsafe_plan = plan.clone();
        unsafe_plan["tasks"][0]["objective"] =
            json!("Investigate staging with value [{fixture-private-a}].");
        check_private_call(
            &coordinator,
            "plan_submit",
            json!({"plan":unsafe_plan,"request_key":"private-plan"}),
            "credential_in_publication",
            true,
        )
        .await;
    }
    assert_eq!(
        coordinator
            .prompt(&call(
                "plan_submit",
                json!({"plan":plan,"request_key":"plan"})
            ))
            .await
            .unwrap()
            .stop_reason,
        "end_turn"
    );
    coordinator.shutdown().await.unwrap();
    let step = h.advance("plain".into(), o.clone()).await.unwrap();
    assert_eq!(step["state"], "EXECUTING", "{step}");
    let a = step["assignments"][0]["assignment_ref"]
        .as_str()
        .unwrap()
        .to_owned();
    let worker = h
        .dispatch(
            "plain".into(),
            o.clone(),
            SessionRole::Worker {
                assignment: a.clone(),
            },
            p.native_writer_route(),
        )
        .await
        .unwrap();
    if private {
        let mut bad = step["assignments"][0].clone();
        bad["objective"] = json!("Investigate staging using [FxT0-X6aeD2x].");
        assert_eq!(
            worker
                .prepare_assignment_brief(&o, bad)
                .await
                .unwrap_err()
                .code(),
            "credential_in_publication"
        );
        let text = worker
            .prepare_assignment_brief(&o, step["assignments"][0].clone())
            .await
            .unwrap();
        worker.prompt(&text).await.unwrap();
    }
    // The worker's engine edits the file natively, inside its turn and without a
    // Cortex tool: the turn's change record attributes it to the task.
    let edit = worker
        .prompt(r#"native-write:{"path":"work.txt","content":"after"}"#)
        .await
        .unwrap();
    assert_eq!(edit.stop_reason, "end_turn");
    assert_eq!(
        std::fs::read_to_string(p.0.join("work.txt")).unwrap(),
        "after"
    );
    let mut result = json!({"report":"# Work\n\nFixture file changed.","summary":"Changed the fixture file.","checks":[],"request_key":"result"});
    if owner_finish.is_some() || private {
        // Keep the coordinator in the loop and prove the fast close retains disclosures.
        result["checks"] =
            json!([{"name":"Manual check","outcome":"not_run","blocker":"No observer"}]);
    }
    if private {
        let mut unsafe_report = result.clone();
        unsafe_report["report"] =
            json!("# Evidence\n\nChecked staging using [{fixture-private-a}].");
        check_private_call(
            &worker,
            "result_submit",
            unsafe_report,
            "credential_in_publication",
            false,
        )
        .await;
    }
    submit_result(&h, &worker, "plain", &o, &a, result).await;
    worker.shutdown().await.unwrap();
    let step = h.advance("plain".into(), o.clone()).await.unwrap();
    assert_eq!(step["state"], "REVIEWING", "{step}");
    assert_eq!(step["assignments"][0]["role"], "worker-code-reviewer");
    // The review packet compares the folder with the execution baseline completely
    // and names the file the worker changed.
    let changed = &step["assignments"][0]["review_packet"]["changed_files"];
    assert_eq!(changed["complete"], true, "{changed}");
    assert!(
        changed["files"]
            .as_array()
            .unwrap()
            .iter()
            .any(|f| f["path"] == "work.txt" && f["change"] == "modified"),
        "{changed}"
    );
    let review_ref = step["assignments"][0]["assignment_ref"]
        .as_str()
        .unwrap()
        .to_owned();
    let review = h
        .dispatch(
            "plain".into(),
            o.clone(),
            SessionRole::Worker {
                assignment: review_ref.clone(),
            },
            p.route(),
        )
        .await
        .unwrap();
    review_reads(&p, &review, "plain", &review_ref).await;
    if private {
        check_private_call(&review, "result_submit", with_sections(json!({
            "report":"# Review\n\nChecked staging [{fixture-private-a}].",
            "summary":"Checked fixture staging.","verdict":"APPROVE","findings":[],"checks":[],"request_key":"refuse-review"
        })), "credential_in_publication",false).await;
    }
    submit_result(&h, &review, "plain", &o, &review_ref,
        json!({"report":"# Independent review\n\nObserved the fixture file and the worker report.","summary":"Reviewed the fixture.",
            "checks":[],"verdict":"APPROVE","request_key":"review","findings":[]})).await;
    review.shutdown().await.unwrap();
    let mut final_step = h.advance("plain".into(), o.clone()).await.unwrap();
    if let Some(changed) = owner_finish {
        assert_eq!(final_step["state"], "RECONCILING", "{final_step}");
        let d = h
            .dispatch(
                "plain".into(),
                o.clone(),
                SessionRole::Coordinator,
                p.route(),
            )
            .await
            .unwrap();
        d.prompt(&call("user_question_request", json!({
            "question":"Close the task?","options":["Close","Continue"],"recommended":1,"request_key":"finish-question"
        }))).await.unwrap();
        d.shutdown().await.unwrap();
        let q = p
            .store()
            .read(|db| {
                Ok(db.query_row(
                    "SELECT id FROM pending_questions WHERE task_id='plain' AND status='open'",
                    [],
                    |r| r.get::<_, String>(0),
                )?)
            })
            .unwrap();
        assert_eq!(
            h.answer(
                "plain".into(),
                o.clone(),
                "owner-finish".into(),
                q,
                "Close".into()
            )
            .await
            .unwrap()["recorded"],
            true
        );
        if changed {
            std::fs::write(p.0.join("work.txt"), "edited after verification").unwrap();
            std::fs::write(p.0.join("expected.txt"), "edited after verification").unwrap();
        }
        let d = h
            .dispatch(
                "plain".into(),
                o.clone(),
                SessionRole::Coordinator,
                p.route(),
            )
            .await
            .unwrap();
        let answer = json!({"name":"answer_submit","arguments":{
            "text":"Finished.","request_key":"finish-answer",
            "outcomes":[{"id":"goal","status":"done","evidence":"work.txt"}],
            "not_verified":[{"item":"Manual check","blocker":"No observer"}]
        }});
        assert_eq!(
            d.prompt(&format!("call:{answer}"))
                .await
                .unwrap()
                .stop_reason,
            "end_turn"
        );
        d.shutdown().await.unwrap();
        let expected = if changed {
            TaskState::Verifying
        } else {
            TaskState::AnswerReady
        };
        let observed = h.state("plain".into()).await.unwrap();
        if observed != expected {
            capture_owner_finish(&p, changed);
            close(h).await;
            panic!("owner close remained {observed:?}, expected {expected:?}");
        }
        final_step = h.advance("plain".into(), o.clone()).await.unwrap();
        capture_owner_finish(&p, changed);
        p.store().read(|db| {
            let finalized: String = db.query_row("SELECT synthesis FROM runtime_tasks WHERE task_id='plain'", [], |r| r.get(0))?;
            assert!(finalized.contains("Manual check"));
            assert_eq!(finalized.contains("not independently reviewed"), changed);
            let reviews: i64 = db.query_row("SELECT count(*) FROM runtime_nodes WHERE task_id='plain' AND stage='review'", [], |r| r.get(0))?;
            assert_eq!(reviews, 1);
            let observations: i64 = db.query_row(
                "SELECT count(*) FROM runtime_requests WHERE task_id='plain' AND actor='runtime-verifier'
                 AND operation='verification_command'", [], |r| r.get(0),
            )?;
            assert_eq!(observations, if changed { 3 } else { 2 });
            if changed {
                let raw: String = db.query_row(
                    "SELECT payload_json FROM runtime_events WHERE task_id='plain' AND type='ANSWER_SUBMITTED'",
                    [], |r| r.get(0),
                )?;
                let answer: Value = serde_json::from_str(&raw)?;
                let binding = &answer["owner_close"];
                assert_eq!(binding["changed_paths"], json!(["expected.txt", "work.txt"]));
                assert_eq!(binding["invalidated_checks"][0]["argv"], verification[0]);
                assert_eq!(binding["reused_checks"][0]["argv"], verification[1]);
                for kind in ["invalidated_checks", "reused_checks"] {
                    let receipt = binding[kind][0]["receipt_ref"].as_str().expect("prior receipt");
                    assert!(finalized.contains(receipt));
                }
            }
            Ok(())
        }).unwrap();
    } else {
        assert_eq!(final_step["state"], "RECONCILING", "{final_step}");
        let coordinator = h
            .dispatch(
                "plain".into(),
                o.clone(),
                SessionRole::Coordinator,
                p.route(),
            )
            .await
            .unwrap();
        if private {
            check_private_call(
                &coordinator,
                "synthesis_submit",
                json!({"text":"Reviewed staging [{fixture-private-a}]."}),
                "credential_in_publication",
                false,
            )
            .await;
        }
        coordinator
            .prompt(&call(
                "synthesis_submit",
                if private {json!({"text":"Reviewed work and runtime verification reconciled.","not_verified":[{"item":"Manual check","blocker":"No observer"}]})} else {json!({"text":"Reviewed work and runtime verification reconciled."})},
            ))
            .await
            .unwrap();
        coordinator.shutdown().await.unwrap();
        final_step = h.advance("plain".into(), o.clone()).await.unwrap();
    }
    assert_eq!(final_step["state"], "COMPLETED", "{final_step}");
    p.store().read(|db|{
        let passed:i64=db.query_row("SELECT count(*) FROM runtime_events WHERE task_id='plain' AND type='VERIFICATION_PASSED'",[],|r|r.get(0))?;
        assert_eq!(passed, if owner_finish == Some(true) { 2 } else { 1 });
        let stopped:i64=db.query_row("SELECT count(*) FROM runtime_events WHERE task_id='plain' AND (type='NATIVE_DRIVER_STOPPED' OR payload_json LIKE '%project_revision_unavailable%')",[],|r|r.get(0))?;
        assert_eq!(stopped,0);
        let baseline:i64=db.query_row("SELECT count(*) FROM runtime_events WHERE task_id='plain' AND type='EXECUTION_BASELINE'",[],|r|r.get(0))?;
        assert_eq!(baseline,1);
        Ok(())
    }).unwrap();
    if private {
        let (sqlite, reports) =
            assert_no_credential_in_store(&p.store().key().directory(), "FxT0-X6aeD2x");
        assert_eq!(sqlite, 1);
        assert!(reports > 0);
        println!("scanned real Store, journal files and {reports} Markdown files");
        p.store()
            .read(|db| {
                for event in [
                    "NATIVE_WORKER_BRIEF_RETAINED",
                    "REVIEW_PACKET",
                    "PLAN_ACCEPTED",
                    "SYNTHESIS_SUBMITTED",
                    "VERIFICATION_PASSED",
                ] {
                    let count: i64 = db.query_row(
                        "SELECT count(*) FROM runtime_events WHERE task_id='plain' AND type=?",
                        [event],
                        |r| r.get(0),
                    )?;
                    assert!(count > 0, "missing authenticated lifecycle event {event}");
                    println!("credential lifecycle {event}={count}");
                }
                let mut query = db.prepare("SELECT session_id,seq,text FROM host_transcript")?;
                let mut rows = query.query([])?;
                let mut withheld = false;
                while let Some(row) = rows.next()? {
                    if history_body(db, row, "text")?
                        .contains("Message withheld by the credential check")
                    {
                        withheld = true;
                        break;
                    }
                }
                assert!(
                    withheld,
                    "missing explicit notice for withheld coordinator message"
                );
                Ok(())
            })
            .unwrap();
    }
    // The runtime never created a repository in the folder.
    assert!(std::fs::symlink_metadata(p.0.join(".git")).is_err());
    close(h).await;
    true
}

fn capture_owner_finish(project: &Project, changed: bool) {
    orch_metrics::capture_session_harness(
        if changed { "F5b-native" } else { "F5a-native" },
        &project.store(),
        project.0.file_name().unwrap().to_str().unwrap(),
        "plain",
        &["owner-finish"],
    );
}

/// Session-level view of the local handoff: a failed producer is handed to a
/// qualified replacement while an independent branch keeps its original
/// assignment. The fixture drives the real native ACP sessions and the
/// coordinator's handoff_retry tool by hand, issuing the handoff channel from the
/// live EXECUTING task. It does NOT exercise the runtime pump, automatic recovery
/// or the coordinator-interruption fallback: those run through the real pump in
/// `native_desktop` (`handoff-pump-probe`, `handoff-pump-interrupt-probe`).
async fn native_local_handoff_keeps_independent_branch() -> bool {
    let p = Project::new();
    if !release_journey_verification_available(&p.0) {
        // Returning false is an explicit non-pass: every invocation turns it into a
        // nonzero exit, never into a passed journey.
        println!("native verification unavailable: local handoff journey NOT RUN");
        return false;
    }
    let h = p.host().await;
    let owner = h
        .create(
            "handoff".into(),
            "Preserve independent work".into(),
            "owner".into(),
        )
        .await
        .unwrap();
    let coordinator = h
        .dispatch(
            "handoff".into(),
            owner.clone(),
            SessionRole::Coordinator,
            p.route(),
        )
        .await
        .unwrap();
    // A is planned for the read-only explorer role. It reports that another role
    // (a writer) must produce a.txt, so the handoff reassigns A to a different
    // supported role (general) at the same plan revision. A read-only node may
    // only name scope that already exists, so the file is seeded.
    std::fs::write(p.0.join("a.txt"), "seed").unwrap();
    let plan = json!({"review_policy":{"intermediate":true},"tasks":[
        {"id":"a","role":"explorer","objective":"Prepare the producer output","dependencies":[],"scope":["a.txt"],"model":"auto"},
        {"id":"b","role":"general","objective":"Consume the producer output","dependencies":["a"],"scope":["b.txt"],"model":"auto"},
        {"id":"c","role":"general","objective":"Do independent work","dependencies":[],"scope":["c.txt"],"model":"auto"}
    ],"verification":[["/usr/bin/cmp","/dev/null","/dev/null"]]});
    coordinator
        .prompt(&call(
            "plan_submit",
            json!({"plan":plan,"request_key":"plan"}),
        ))
        .await
        .unwrap();
    coordinator.shutdown().await.unwrap();
    let first = h.advance("handoff".into(), owner.clone()).await.unwrap();
    assert_eq!(first["state"], "EXECUTING", "{first}");
    let assignment = |step: &Value, node: &str| {
        step["assignments"]
            .as_array()
            .unwrap()
            .iter()
            .find(|a| a["node"] == node)
            .and_then(|a| a["assignment_ref"].as_str())
            .unwrap()
            .to_owned()
    };
    let a = assignment(&first, "a");
    let c = assignment(&first, "c");
    let dispatch_worker = |assignment: String| async {
        h.dispatch(
            "handoff".into(),
            owner.clone(),
            SessionRole::Worker { assignment },
            p.route(),
        )
        .await
        .unwrap()
    };
    let failed = dispatch_worker(a.clone()).await;
    submit_result(&h, &failed, "handoff", &owner, &a, json!({
        "assignment_outcome":"failed","objective_status":"partial",
        "blocker":{"kind":"other_role_work","detail":"A writer role must produce the output; the explorer is read-only."},
        "remaining":["Finish the producer output"],"report":"# Producer failure\n\n## Evidence and work\n\nPartial.","summary":"The producer role is required.","checks":[],"request_key":"a-failed"
    })).await;
    failed.shutdown().await.unwrap();
    let independent = dispatch_worker(c.clone()).await;
    independent
        .prompt("native-write:{\"path\":\"c.txt\",\"content\":\"independent\"}")
        .await
        .unwrap();
    let blocked = h.advance("handoff".into(), owner.clone()).await.unwrap();
    assert_eq!(blocked["state"], "EXECUTING", "{blocked}");
    p.store().read(|db| {
        let handoff: i64 = db.query_row("SELECT count(*) FROM runtime_events WHERE task_id='handoff' AND type='HANDOFF_COORDINATOR_REQUIRED'", [], |r| r.get(0))?;
        assert_eq!(handoff, 1);
        let c_status: String = db.query_row("SELECT status FROM runtime_nodes WHERE task_id='handoff' AND node_id='c'", [], |r| r.get(0))?;
        assert_eq!(c_status, "running");
        let b_status: String = db.query_row("SELECT status FROM runtime_nodes WHERE task_id='handoff' AND node_id='b'", [], |r| r.get(0))?;
        assert_eq!(b_status, "pending");
        Ok(())
    }).unwrap();
    // A handoff channel that ends before it calls handoff_retry assigns nothing by
    // itself. (What the runtime then does with that interruption, the one allowed
    // fallback instead of a second attempt, is observed through the real pump in
    // `native_desktop`; this session-level fixture only shows that the interrupted
    // channel leaves the open handoff, the running branch and the pending consumer
    // untouched.)
    let interrupted = h
        .dispatch(
            "handoff".into(),
            owner.clone(),
            SessionRole::Handoff { node: "a".into() },
            p.route(),
        )
        .await
        .unwrap();
    interrupted.shutdown().await.unwrap();
    p.store().read(|db| {
        let retried: i64 = db.query_row("SELECT count(*) FROM runtime_events WHERE task_id='handoff' AND type='ASSIGNMENT_RETRIED'", [], |r| r.get(0))?;
        assert_eq!(retried, 0, "an interrupted coordinator must not assign anything");
        let required: i64 = db.query_row("SELECT count(*) FROM runtime_events WHERE task_id='handoff' AND type='HANDOFF_COORDINATOR_REQUIRED'", [], |r| r.get(0))?;
        assert_eq!(required, 1);
        let statuses: Vec<String> = db.prepare("SELECT status FROM runtime_nodes WHERE task_id='handoff' ORDER BY node_id")?
            .query_map([], |r| r.get(0))?.collect::<Result<_, _>>()?;
        assert_eq!(statuses, ["failed", "pending", "running"]);
        Ok(())
    }).unwrap();
    // The durable facts the pump (serve_handoff) reads after such an interruption:
    // the handoff is still the one open trigger for A, it is recorded as started and
    // it was not submitted. Nothing else was assigned. Another channel is opened
    // here by hand only to exercise handoff_retry; the pump itself never does that
    // for an already started handoff (it records the fallback instead).
    let trigger = h
        .handoff_turn("handoff")
        .await
        .unwrap()
        .expect("the interrupted handoff trigger must stay open");
    assert_eq!(
        (trigger.node.as_str(), trigger.assignment.as_str()),
        ("a", a.as_str())
    );
    assert!(h.handoff_started("handoff", "a", &a).await.unwrap());
    assert!(!h.handoff_submitted("handoff", "a", &a).await.unwrap());
    // Issue the scoped handoff channel from the live EXECUTING task. This
    // deliberately does not reopen planning or fabricate a state transition.
    let coordinator = h
        .dispatch(
            "handoff".into(),
            owner.clone(),
            SessionRole::Handoff { node: "a".into() },
            p.route(),
        )
        .await
        .unwrap();
    let args = json!({"request_key":"handoff-a","node":"a","previous_assignment":a,"role":"general","objective":"Finish the producer output","scope":["a.txt"]});
    let result = coordinator
        .prompt(&call("handoff_retry", args))
        .await
        .unwrap();
    assert_eq!(result.stop_reason, "end_turn");
    coordinator.shutdown().await.unwrap();
    submit_result(&h, &independent, "handoff", &owner, &c, json!({
        "report":"# Independent work\n\n## Evidence and work\n\nDone.","summary":"Independent branch complete.","checks":[],"request_key":"c-done"
    })).await;
    independent.shutdown().await.unwrap();
    let next = h.advance("handoff".into(), owner.clone()).await.unwrap();
    assert_eq!(next["state"], "EXECUTING", "{next}");
    let replacement = assignment(&next, "a");
    let worker = dispatch_worker(replacement.clone()).await;
    worker
        .prompt("native-write:{\"path\":\"a.txt\",\"content\":\"complete\"}")
        .await
        .unwrap();
    submit_result(&h, &worker, "handoff", &owner, &replacement, json!({
        "report":"# Producer replacement\n\n## Evidence and work\n\nDone.","summary":"Producer output complete.","checks":[],"request_key":"a-replacement"
    })).await;
    worker.shutdown().await.unwrap();
    let ready = h.advance("handoff".into(), owner.clone()).await.unwrap();
    // The accepted independent node `c` is reviewed while the rest of the plan runs
    // (pipelined node review): its review is queued next to the released consumer `b`.
    let released: Vec<_> = ready["assignments"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| (a["node"].as_str().unwrap(), a["stage"].as_str().unwrap()))
        .collect();
    assert!(released.contains(&("b", "execution")), "{ready}");
    let node_review = ready["assignments"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["stage"] == "review")
        .unwrap_or_else(|| panic!("{ready}"));
    assert!(
        node_review["node"]
            .as_str()
            .unwrap()
            .starts_with("_node_review_"),
        "{ready}"
    );
    assert_eq!(
        node_review["review_packet"]["outcome_review"]["producer_node"], "c",
        "{ready}"
    );
    assert_eq!(released.len(), 2, "{ready}");
    let b = assignment(&ready, "b");
    let worker = dispatch_worker(b.clone()).await;
    worker
        .prompt("native-write:{\"path\":\"b.txt\",\"content\":\"done\"}")
        .await
        .unwrap();
    submit_result(&h, &worker, "handoff", &owner, &b, json!({
        "report":"# Consumer\n\n## Evidence and work\n\nDone.","summary":"Consumer complete.","checks":[],"request_key":"b-done"
    })).await;
    worker.shutdown().await.unwrap();
    // The queued node review of the independent branch runs and approves it; only then
    // is the whole plan ready for the final review.
    let node_review_ref = node_review["assignment_ref"].as_str().unwrap().to_owned();
    let reviewer = dispatch_worker(node_review_ref.clone()).await;
    review_reads(&p, &reviewer, "handoff", &node_review_ref).await;
    submit_result(&h, &reviewer, "handoff", &owner, &node_review_ref, json!({
        "report":"# Node review\n\n## Verdict\n\nAPPROVE.","summary":"Independent branch approved.","checks":[],"verdict":"APPROVE","findings":[],"request_key":"c-node-review"
    })).await;
    reviewer.shutdown().await.unwrap();
    let reviewing = h.advance("handoff".into(), owner.clone()).await.unwrap();
    assert_eq!(reviewing["state"], "REVIEWING", "{reviewing}");
    assert_eq!(reviewing["assignments"][0]["stage"], "review");
    p.store().read(|db| {
        let revision: i64 = db.query_row("SELECT revision FROM runtime_tasks WHERE task_id='handoff'", [], |r| r.get(0))?;
        assert_eq!(revision, 1);
        let retries: i64 = db.query_row("SELECT count(*) FROM runtime_events WHERE task_id='handoff' AND type='ASSIGNMENT_RETRIED' AND json_extract(payload_json,'$.handoff')=1", [], |r| r.get(0))?;
        assert_eq!(retries, 1);
        let c_retries: i64 = db.query_row("SELECT count(*) FROM runtime_events WHERE task_id='handoff' AND type='ASSIGNMENT_RETRIED' AND json_extract(payload_json,'$.node')='c'", [], |r| r.get(0))?;
        assert_eq!(c_retries, 0);
        // A moved to a different supported role at the same plan revision.
        let (from_role, role): (String, String) = db.query_row(
            "SELECT json_extract(payload_json,'$.from_role'),json_extract(payload_json,'$.role') FROM runtime_events WHERE task_id='handoff' AND type='ASSIGNMENT_RETRIED' AND json_extract(payload_json,'$.handoff')=1",
            [], |r| Ok((r.get(0)?, r.get(1)?)))?;
        assert!(from_role.contains("explorer") && role.contains("general") && from_role != role, "{from_role} -> {role}");
        let node_role: String = db.query_row("SELECT role FROM runtime_nodes WHERE task_id='handoff' AND node_id='a'", [], |r| r.get(0))?;
        assert_eq!(node_role, role);
        // B started only after the replacement of A completed: exactly one
        // assignment per node, none for C beyond its original one.
        let assigned: i64 = db.query_row("SELECT count(DISTINCT assignment_ref) FROM runtime_nodes WHERE task_id='handoff' AND stage='execution' AND assignment_ref IS NOT NULL", [], |r| r.get(0))?;
        assert_eq!(assigned, 3);
        Ok(())
    }).unwrap();
    close(h).await;
    true
}

/// A durable failed report revokes effects immediately but leaves the pending
/// ACP reply observable. Losing that reply still leaves the turn incomplete.
async fn failed_writer_terminal_reply_is_observed() -> bool {
    let p = Project::new();
    if !release_journey_verification_available(&p.0) {
        return false;
    }
    let h = p.host().await;
    for (task, drop_reply) in [("failed-reply", false), ("failed-no-reply", true)] {
        let owner = h
            .create(
                task.into(),
                "Observe a failed writer turn".into(),
                "owner".into(),
            )
            .await
            .unwrap();
        let coordinator = h
            .dispatch(
                task.into(),
                owner.clone(),
                SessionRole::Coordinator,
                p.route(),
            )
            .await
            .unwrap();
        let plan = json!({"tasks":[{"id":"write","role":"general","objective":"Write work.txt","dependencies":[],
            "scope":["work.txt"],"model":"auto"}],"verification":[["/usr/bin/cmp","/dev/null","/dev/null"]]});
        coordinator
            .prompt(&call(
                "plan_submit",
                json!({"plan":plan,"request_key":"plan"}),
            ))
            .await
            .unwrap();
        coordinator.shutdown().await.unwrap();
        let step = h.advance(task.into(), owner.clone()).await.unwrap();
        let assignment = step["assignments"][0]["assignment_ref"]
            .as_str()
            .unwrap()
            .to_owned();
        let worker = h
            .dispatch(
                task.into(),
                owner.clone(),
                SessionRole::Worker {
                    assignment: assignment.clone(),
                },
                p.native_writer_route(),
            )
            .await
            .unwrap();
        // The attempt observed the missing tool (a command diagnostic of its channel),
        // so its capability blocker is accepted at once (`capability_claim`).
        p.store()
            .write(|db| {
                let channel: String = db.query_row(
                    "SELECT channel_id FROM trusted_channels WHERE task_id=? AND assignment_id=?",
                    (task, &assignment),
                    |r| r.get(0),
                )?;
                cortex_core::lifecycle::event_tx(
                    db,
                    task,
                    "NATIVE_COMMAND_DIAGNOSTIC",
                    json!({"channel_id":channel,"class":"command_not_found","phase":"command_call"}),
                )?;
                Ok(())
            })
            .unwrap();
        let result = with_sections(
            json!({"assignment_outcome":"failed","objective_status":"partial",
            "blocker":{"kind":"tool_unavailable","capability":"fixture writer","detail":"The fixture writer is missing from the command path."},
            "remaining":["Write the remaining content"],"report":"# Work\n\nThe fixture reports a failure.",
            "summary":"The fixture tool was unavailable.","checks":[],"request_key":"failed-result"}),
        );
        let terminal = worker
            .prompt(&format!(
                "call:{}",
                json!({"name":"result_submit","arguments":result,
            "__fixture_delayed_terminal_ack":true,"__fixture_drop_terminal_ack":drop_reply})
            ))
            .await;
        if drop_reply {
            assert_eq!(terminal.unwrap_err().code(), "native_turn_outcome_unknown");
        } else {
            assert_eq!(
                terminal
                    .expect("a delayed failed result still has an ACP reply")
                    .stop_reason,
                "end_turn"
            );
        }
        assert!(!p.0.join("after-terminal-write.txt").exists());
        let receipt = h
            .result_receipt(
                task.into(),
                owner.clone(),
                assignment.clone(),
                "failed-result".into(),
            )
            .await
            .unwrap()
            .expect("exact failed result was committed");
        assert_eq!(receipt["outcome"], "recorded");
        assert_eq!(receipt["certified"], false);
        p.store().read(|db| {
            let (node_status, changes, settled): (String, String, i64) = db.query_row(
                "SELECT n.status,e.payload_json,(SELECT count(*) FROM runtime_events r
                 WHERE r.task_id=n.task_id AND r.type='NATIVE_TURN_SETTLED'
                 AND json_extract(r.payload_json,'$.channel_id')=c.channel_id)
                 FROM runtime_nodes n JOIN trusted_channels c ON c.task_id=n.task_id AND c.assignment_id=n.assignment_ref
                 JOIN runtime_events e ON e.task_id=n.task_id AND e.type='NATIVE_WRITER_TURN_CHANGES'
                 AND json_extract(e.payload_json,'$.channel_id')=c.channel_id
                 WHERE n.task_id=? AND n.assignment_ref=?", (task,&assignment),
                |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?)),
            )?;
            assert_eq!(node_status, "failed");
            let change: Value = serde_json::from_str(&changes)?;
            assert_eq!(settled, i64::from(!drop_reply));
            if drop_reply {
                // A turn without a reply is unknown only while its engine can still write.
                // This fixture engine exits, and the listing taken after the observed exit is
                // then the turn's complete change set; if the exit were not yet observed the
                // listing stays partial with the unknown-outcome reason.
                if change["changed_paths_complete"] == true {
                    assert_eq!(change["changed_paths_source"], "listing_after_engine_exit", "{change}");
                } else {
                    assert_eq!(change["changed_paths_reason"], "turn_outcome_unknown", "{change}");
                }
            } else {
                assert_eq!(change["changed_paths_complete"], true, "{change}");
            }
            Ok(())
        }).unwrap();
        worker.shutdown().await.unwrap();
    }
    close(h).await;
    true
}

/// Runs the Release journeys (`only` selects one explicit mode; `None` or
/// `release-journeys` runs all) and returns the names of the journeys that did not
/// pass because they could not run.
async fn release_journeys(only: Option<&str>) -> Vec<&'static str> {
    let wanted = |name: &str| only.is_none_or(|mode| mode == name || mode == "release-journeys");
    let mut not_passed = Vec::new();
    macro_rules! journey {
        ($name:literal, $seconds:expr, $journey:expr) => {
            if wanted($name) {
                eprintln!("native session case: {}", $name);
                let passed = tokio::time::timeout(Duration::from_secs($seconds), $journey)
                    .await
                    .unwrap_or_else(|_| panic!("{} journey exceeded {}s", $name, $seconds));
                if !passed {
                    not_passed.push($name);
                }
            }
        };
    }
    journey!(
        "local-handoff",
        90,
        native_local_handoff_keeps_independent_branch()
    );
    journey!(
        "failed-writer-terminal",
        45,
        failed_writer_terminal_reply_is_observed()
    );
    journey!(
        "review-diagnostic-recovery",
        90,
        native_failed_review_search_returns_for_coordinator_recovery()
    );
    journey!(
        "review-cross-branch",
        120,
        native_review_fixes_leave_independent_branches(false)
    );
    journey!(
        "review-local-repair",
        120,
        native_review_fixes_leave_independent_branches(true)
    );
    journey!(
        "review-missing-evidence",
        120,
        native_review_requests_missing_execution_evidence()
    );
    journey!(
        "review-rebind-limit",
        120,
        native_review_second_misbinding_falls_back_to_every_branch()
    );
    not_passed
}

/// Plans three independent producers, finishes A and B and proves that no
/// independent review is admitted while C is still running (a review starts only
/// when every execution node of the plan has settled), then finishes C and returns
/// the owner epoch, each producer's assignment, the first review assignment and its
/// review session (coverage already read).
async fn xbranch_to_first_review(
    p: &Project,
    h: &NativeHost,
    task: &str,
    verification: Value,
) -> (
    cortex_core::ownership::OwnerEpoch,
    BTreeMap<String, String>,
    String,
    workspace_service::native_sessions::SessionDriver,
) {
    let writer = p.native_writer_route();
    let o = h
        .create(task.into(), "Cross-branch review".into(), "owner".into())
        .await
        .unwrap();
    let coordinator = h
        .dispatch(task.into(), o.clone(), SessionRole::Coordinator, p.route())
        .await
        .unwrap();
    let plan = json!({"review_policy":{"intermediate":true},"tasks":[
        {"id":"a","role":"general","objective":"Write a.txt","dependencies":[],"scope":["a.txt"],"model":"auto"},
        {"id":"b","role":"general","objective":"Write b.txt","dependencies":[],"scope":["b.txt"],"model":"auto"},
        {"id":"c","role":"general","objective":"Write c.txt","dependencies":[],"scope":["c.txt"],"model":"auto"}
    ],"verification":verification});
    assert_eq!(
        coordinator
            .prompt(&call(
                "plan_submit",
                json!({"plan":plan,"request_key":"plan"})
            ))
            .await
            .unwrap()
            .stop_reason,
        "end_turn"
    );
    coordinator.shutdown().await.unwrap();
    let step = h.advance(task.into(), o.clone()).await.unwrap();
    assert_eq!(step["state"], "EXECUTING", "{step}");
    let mut finished = BTreeMap::<String, String>::new();
    let mut running_c = None;
    for item in step["assignments"].as_array().cloned().unwrap_or_default() {
        let node = item["node"].as_str().unwrap().to_owned();
        let assignment = item["assignment_ref"].as_str().unwrap().to_owned();
        let worker = h
            .dispatch(
                task.into(),
                o.clone(),
                SessionRole::Worker {
                    assignment: assignment.clone(),
                },
                writer.clone(),
            )
            .await
            .unwrap();
        worker
            .prompt(&format!(
                "native-write:{}",
                json!({"path":format!("{node}.txt"),"content":"first"})
            ))
            .await
            .unwrap();
        if node == "c" {
            running_c = Some((worker, assignment));
            continue;
        }
        submit_result(h, &worker, task, &o, &assignment, json!({
            "report":format!("# Producer {node}\n\n## Evidence and work\n\nWrote the file."),"summary":"Producer done.","checks":[],"request_key":format!("done-{node}")
        })).await;
        worker.shutdown().await.unwrap();
        finished.insert(node, assignment);
    }
    let (c_worker, c_assignment) = running_c.expect("C is claimed together with A and B");
    assert_eq!(finished.len(), 2, "{step}");
    // A and B are settled; C still runs. No review is admitted yet, so the
    // requested interleaving (fixes on A and B while C keeps running) cannot
    // arise: the review needs every branch, and C is only ever unchanged-complete.
    let waiting = h.advance(task.into(), o.clone()).await.unwrap();
    assert_eq!(waiting["state"], "EXECUTING", "{waiting}");
    p.store().read(|db| {
        assert_eq!(db.query_row("SELECT count(*) FROM runtime_nodes WHERE task_id=? AND stage='review'", [task], |r| r.get::<_, i64>(0))?, 0,
            "a review was admitted while C was still running");
        let c: (String, Option<String>) = db.query_row("SELECT status,assignment_ref FROM runtime_nodes WHERE task_id=? AND node_id='c' AND stage='execution'", [task], |r| Ok((r.get(0)?, r.get(1)?)))?;
        assert_eq!((c.0.as_str(), c.1.as_deref()), ("running", Some(c_assignment.as_str())));
        Ok(())
    }).unwrap();
    submit_result(h, &c_worker, task, &o, &c_assignment, json!({
        "report":"# Producer c\n\n## Evidence and work\n\nWrote the file.","summary":"Producer done.","checks":[],"request_key":"done-c"
    })).await;
    c_worker.shutdown().await.unwrap();
    finished.insert("c".into(), c_assignment);
    // A and B were accepted while C still ran, so each has its own pipelined node review
    // queued (the last node to finish, C, is covered by the final review alone). Run those
    // node reviews to approval; the final integration review follows.
    let mut step = h.advance(task.into(), o.clone()).await.unwrap();
    let mut node_reviewed = std::collections::BTreeSet::<String>::new();
    while step["state"] == "EXECUTING" {
        let queued: Vec<String> = step["assignments"]
            .as_array()
            .cloned()
            .unwrap_or_default()
            .iter()
            .filter(|a| {
                a["node"]
                    .as_str()
                    .is_some_and(|n| n.starts_with("_node_review_"))
            })
            .filter_map(|a| a["assignment_ref"].as_str().map(str::to_owned))
            .filter(|reference| !node_reviewed.contains(reference))
            .collect();
        assert!(!queued.is_empty(), "no node review is pending: {step}");
        for reference in queued {
            let reviewer = h
                .dispatch(
                    task.into(),
                    o.clone(),
                    SessionRole::Worker {
                        assignment: reference.clone(),
                    },
                    p.route(),
                )
                .await
                .unwrap();
            review_reads(p, &reviewer, task, &reference).await;
            submit_result(h, &reviewer, task, &o, &reference, json!({
                "report":"# Node review\n\n## Verdict\n\nAPPROVE.","summary":"Node approved.","checks":[],
                "verdict":"APPROVE","findings":[],"request_key":format!("node-review-{}", node_reviewed.len())
            })).await;
            reviewer.shutdown().await.unwrap();
            node_reviewed.insert(reference);
        }
        step = h.advance(task.into(), o.clone()).await.unwrap();
    }
    assert_eq!(
        node_reviewed.len(),
        2,
        "A and B each get one node review: {step}"
    );
    assert_eq!(step["state"], "REVIEWING", "{step}");
    let first_review = step["assignments"][0]["assignment_ref"]
        .as_str()
        .unwrap()
        .to_owned();
    let review = h
        .dispatch(
            task.into(),
            o.clone(),
            SessionRole::Worker {
                assignment: first_review.clone(),
            },
            p.route(),
        )
        .await
        .unwrap();
    review_reads(p, &review, task, &first_review).await;
    (o, finished, first_review, review)
}

async fn native_failed_review_search_returns_for_coordinator_recovery() -> bool {
    let p = Project::new();
    if !release_journey_verification_available(&p.0) {
        return false;
    }
    let h = p.host().await;
    let task = "review-search";
    let (owner, producers, first, reviewer) =
        xbranch_to_first_review(&p, &h, task, json!([["/usr/bin/cmp", "a.txt", "b.txt"]])).await;
    // A printing search with a missing path reliably exits 2, without
    // accessing the runtime's protected store.
    let argv = json!(["rg", "-n", "first", "a.txt", "missing-input"]);
    reviewer.prompt(&format!("call:{}", json!({
        "name":"command_run","arguments":{"argv":argv,"request_key":"search"},
        "__fixture_expect":{"/result/structuredContent/exit_code":2,"/result/structuredContent/profile":"read_only"}
    }))).await.unwrap();
    let reference = p.store().read(|db| {
        let (reference, digest): (String, String) = db.query_row(
            "SELECT json_extract(result_json,'$.tool_call_ref'),json_extract(result_json,'$.revision_digest')
             FROM runtime_requests WHERE task_id=? AND operation='command_run' AND request_key='search'",
            [task], |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        assert_eq!(digest.len(), 64);
        Ok(reference)
    }).unwrap();
    let mut result = json!({
        "report":"# Independent review\n\nOne consumer search could not finish.",
        "summary":"Consumer search incomplete","request_key":"approve-with-open-check",
        "checks":[{"name":"Consumer search","outcome":"failed","tool_call_ref":reference}],
        "verdict":"APPROVE","findings":[]
    });
    reviewer.prompt(&format!("call:{}", json!({
        "name":"result_submit","arguments":with_sections(result.clone()),
        "__fixture_expect":{"/result/isError":true,"/result/structuredContent/code":"open_failed_check"}
    }))).await.unwrap();
    result["request_key"] = json!("review-failed");
    result["verdict"] = json!("INCOMPLETE");
    result["assignment_outcome"] = json!("failed");
    result["blocker"] = json!({"kind":"missing_access","detail":"The diagnostic search could not read its extra input."});
    result["not_covered"] = json!([{"item":"Consumer search","blocker":"missing_access",
        "reason":"The printing search failed on an extra search path."}]);
    submit_result(&h, &reviewer, task, &owner, &first, result).await;
    reviewer.shutdown().await.unwrap();

    let step = h.advance(task.into(), owner.clone()).await.unwrap();
    assert!(step["assignments"].as_array().is_none_or(Vec::is_empty), "{step}");
    p.store().read(|db| {
        let failed_search: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM runtime_nodes, json_each(result_json,'$.checks') AS check_row
             WHERE task_id=? AND revision=1 AND stage='review' AND assignment_ref=? AND status='failed'
               AND json_extract(check_row.value,'$.outcome')='failed'
               AND json_extract(check_row.value,'$.tool_call_ref')=?)",
            (task, &first, &reference), |row| row.get(0),
        )?;
        assert!(failed_search);
        let retried_or_verified: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM runtime_events WHERE task_id=?
               AND (type='VERIFICATION_PASSED' OR (type='ASSIGNMENT_RETRIED'
                 AND json_extract(payload_json,'$.previous_assignment')=?)))",
            (task, &first), |row| row.get(0),
        )?;
        assert!(!retried_or_verified);
        assert_eq!(cortex_core::lifecycle::domain::task_tx(db, task)?.1, 1);
        for (node, assignment) in &producers {
            let retained: (String, String) = db.query_row(
                "SELECT status,assignment_ref FROM runtime_nodes WHERE task_id=? AND revision=1 AND node_id=?",
                (task, node), |row| Ok((row.get(0)?, row.get(1)?)),
            )?;
            assert_eq!(retained, ("completed".into(), assignment.clone()));
        }
        Ok(())
    }).unwrap();
    close(h).await;
    true
}

/// One observed independent-review run on real native sessions. Three independent
/// producers A, B and C finish (C last; a review is admitted only once every
/// branch settled). The reviewer first submits a finding bound to an unknown plan
/// node: it is refused before any report is published and is corrected once in the
/// same review assignment. The corrected finding affects A alone or spans A and
/// B. Completed independent branches retain their assignments, and a fresh
/// independent review must approve before runtime verification and completion.
async fn native_review_fixes_leave_independent_branches(local: bool) -> bool {
    let p = Project::new();
    if !release_journey_verification_available(&p.0) {
        println!("native verification unavailable: cross-branch review journey NOT RUN");
        return false;
    }
    let h = p.host().await;
    let argv = if local {
        std::fs::write(p.0.join("expected-a.txt"), "aligned").unwrap();
        json!(["/usr/bin/cmp", "expected-a.txt", "a.txt"])
    } else {
        json!(["/usr/bin/cmp", "/dev/null", "/dev/null"])
    };
    let (o, finished, first_review, review) =
        xbranch_to_first_review(&p, &h, "xbranch", json!([argv])).await;
    if local {
        let report: String = p
            .store()
            .read(|db| {
                Ok(db.query_row(
                    "SELECT json_extract(result_json,'$.report_ref') FROM runtime_nodes
                 WHERE task_id='xbranch' AND assignment_ref=?",
                    [&finished["a"]],
                    |row| row.get(0),
                )?)
            })
            .unwrap();
        review.prompt(&format!("call:{}", json!({
            "name":"audit_predecessor_check","arguments":{"report_id":report},
            "__fixture_expect":{"/result/structuredContent/report_id":report,
                "/result/structuredContent/check_references":[], "/result/structuredContent/partial":false}
        }))).await.unwrap();
    }
    let reports = || {
        p.store()
            .read(
                |db| Ok(db.query_row("SELECT count(*) FROM reports", [], |r| r.get::<_, i64>(0))?),
            )
            .unwrap()
    };
    let reports_before = reports();
    let finding = |node: &str| {
        if local {
            json!([
                {"node":node,"cross_cutting":false,"files":["a.txt"],"evidence_files":["b.txt"],"fix":"Write the expected value to a.txt."},
                {"type":"evidence","node":node,"cross_cutting":false,"files":[],"fix":"Report the final contents of a.txt."}
            ])
        } else {
            json!([{"node":node,"cross_cutting":true,"files":["a.txt","b.txt"],"fix":"Keep a.txt and b.txt aligned."}])
        }
    };
    let result = |key: &str, node: &str| {
        json!({"report":if local {
        "# Independent review\n\nA differs from the expected value."
    } else {
        "# Independent review\n\nA and B disagree."
    },"summary":"Changes requested.",
        "checks":[],"verdict":"REQUEST_CHANGES","request_key":key,"findings":finding(node)})
    };
    // The misbound finding is refused before publication; the review stays the
    // one running review and nothing is scheduled.
    review.prompt(&format!("call:{}", json!({
        "name":"result_submit","arguments":with_sections(result("review-misbound", "no-such-node")),
        "__fixture_expect":{"/result/isError":true,"/result/structuredContent/code":"review_findings_reference","/result/structuredContent/recorded":false}
    }))).await.unwrap();
    review.prompt(&format!("call:{}", json!({
        "name":"result_submit","arguments":with_sections(result("review-still-misbound", "no-such-node")),
        "__fixture_expect":{"/result/isError":true,"/result/structuredContent/code":"review_findings_reference","/result/structuredContent/recorded":false}
    }))).await.unwrap();
    assert_eq!(
        reports(),
        reports_before,
        "a refused finding must not publish a report"
    );
    p.store().read(|db| {
        assert_eq!(db.query_row("SELECT count(*) FROM runtime_nodes WHERE task_id='xbranch' AND stage='review' AND status='running' AND result_json IS NULL", [], |r| r.get::<_, i64>(0))?, 1);
        assert_eq!(db.query_row("SELECT count(*) FROM runtime_nodes WHERE task_id='xbranch' AND node_id LIKE '_fix_%'", [], |r| r.get::<_, i64>(0))?, 0);
        Ok(())
    }).unwrap();
    // One correction in the same assignment is accepted.
    submit_result(
        &h,
        &review,
        "xbranch",
        &o,
        &first_review,
        result("review-corrected", "a"),
    )
    .await;
    review.shutdown().await.unwrap();
    let fixing = h.advance("xbranch".into(), o.clone()).await.unwrap();
    let fixing = choose_review_repair(&p, &h, "xbranch", &o, fixing, if local { &["a"] } else { &["a", "b"] }, "Align the files named by the reviewer and verify the corrected outputs together. Keep the independent branch unchanged.").await;
    assert_eq!(fixing["state"], "EXECUTING", "{fixing}");
    let mut fix_nodes: Vec<String> = fixing["assignments"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a["node"].as_str().unwrap().to_owned())
        .collect();
    p.store().read(|db| {
        let all: Vec<String> = db.prepare("SELECT node_id FROM runtime_nodes WHERE task_id='xbranch' AND node_id LIKE '\\_fix\\_%' ESCAPE '\\' ORDER BY node_id")?
            .query_map([], |r| r.get(0))?.collect::<Result<_, _>>()?;
        let expected = if local { vec!["_fix_1_a"] } else { vec!["_fix_1_a", "_fix_1_b"] };
        assert_eq!(all, expected, "only the affected branches are repaired");
        if local {
            let objective: String = db.query_row(
                "SELECT objective FROM runtime_nodes WHERE task_id='xbranch' AND node_id='_fix_1_a'",
                [], |r| r.get(0),
            )?;
            assert!(objective.contains("expected value") && objective.contains("final contents"), "{objective}");
        }
        let c: (String, Option<String>) = db.query_row("SELECT status,assignment_ref FROM runtime_nodes WHERE task_id='xbranch' AND node_id='c' AND stage='execution'", [], |r| Ok((r.get(0)?, r.get(1)?)))?;
        assert_eq!(c.0, "completed");
        assert_eq!(c.1.as_deref(), finished.get("c").map(String::as_str), "C keeps its original assignment");
        Ok(())
    }).unwrap();
    fix_nodes.sort();
    assert!(
        fix_nodes
            .iter()
            .all(|n| n.starts_with("_fix_1_") && n != "_fix_1_c"),
        "{fix_nodes:?}"
    );
    // The affected repairs run, possibly across more than one advance.
    let mut repaired = 0;
    let mut current = fixing;
    while repaired < if local { 1 } else { 2 } {
        let list = current["assignments"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        assert!(!list.is_empty(), "repairs stalled: {current}");
        for item in list {
            let node = item["node"].as_str().unwrap().to_owned();
            let assignment = item["assignment_ref"].as_str().unwrap().to_owned();
            let worker = h
                .dispatch(
                    "xbranch".into(),
                    o.clone(),
                    SessionRole::Worker {
                        assignment: assignment.clone(),
                    },
                    p.native_writer_route(),
                )
                .await
                .unwrap();
            let file = if node.ends_with('a') {
                "a.txt"
            } else {
                "b.txt"
            };
            worker
                .prompt(&format!(
                    "native-write:{}",
                    json!({"path":file,"content":"aligned"})
                ))
                .await
                .unwrap();
            submit_result(&h, &worker, "xbranch", &o, &assignment, json!({
                "report":format!("# Repair {node}\n\n## Evidence and work\n\nAligned the file. Final contents: aligned."),"summary":"Repaired.","checks":[],"request_key":format!("repair-{node}")
            })).await;
            worker.shutdown().await.unwrap();
            repaired += 1;
        }
        current = h.advance("xbranch".into(), o.clone()).await.unwrap();
    }
    // A fresh independent review: a different assignment than the first.
    assert_eq!(current["state"], "REVIEWING", "{current}");
    let second_review = current["assignments"][0]["assignment_ref"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_ne!(second_review, first_review);
    let review = h
        .dispatch(
            "xbranch".into(),
            o.clone(),
            SessionRole::Worker {
                assignment: second_review.clone(),
            },
            p.route(),
        )
        .await
        .unwrap();
    review_reads(&p, &review, "xbranch", &second_review).await;
    submit_result(&h, &review, "xbranch", &o, &second_review, json!({"report":"# Fresh review\n\nThe repaired output meets the finding.","summary":"Approved.",
        "checks":[],"verdict":"APPROVE","request_key":"review-fresh","findings":[]})).await;
    review.shutdown().await.unwrap();
    let last = h.advance("xbranch".into(), o.clone()).await.unwrap();
    reconcile_verified_work(
        &p,
        &h,
        "xbranch",
        &o,
        last,
        "Repaired work and runtime verification reconciled.",
    )
    .await;
    if local {
        orch_metrics::capture_session_harness(
            "F4-local-review",
            &p.store(),
            p.0.file_name().unwrap().to_str().unwrap(),
            "xbranch",
            &[],
        );
    }
    if local {
        use sha2::{Digest, Sha256};
        let packet = &current["assignments"][0]["review_packet"];
        assert_eq!(packet["repair_scopes"]["a"], json!(["a.txt"]));
        assert_eq!(packet["repair_scopes"]["b"], json!(["b.txt"]));
        assert!(packet["repair_scopes"].get("_fix_1_a").is_none());
        assert_eq!(packet["previous_review"]["assignment_ref"], first_review);
        assert_eq!(
            packet["previous_review"]["findings"][0]["evidence_files"],
            json!(["b.txt"])
        );
        assert_eq!(packet["previous_review"]["findings"][1]["type"], "evidence");
        assert_eq!(packet["previous_review"]["findings"][1]["files"], json!([]));
        assert!(packet["previous_review"]["report_id"].is_string());
        // The previous final review did not read A: its bytes had been read in full by the
        // approved node review of A. The redo block only lists reads of the previous review
        // itself, so none is invalidated; A's repaired bytes are simply unread for this review.
        assert!(packet["previous_review"].get("redo").is_none(), "{packet}");
        let a_file = packet["changed_files"]["files"]
            .as_array()
            .unwrap()
            .iter()
            .find(|file| file["path"] == "a.txt")
            .expect("a.txt is listed");
        assert_eq!(a_file["required"], true, "{packet}");
        assert!(a_file.get("reviewed_before").is_none(), "{packet}");
        assert_eq!(
            a_file["current_sha256"],
            format!("{:x}", Sha256::digest(b"aligned")),
            "{packet}"
        );
        let retained: Vec<_> = packet["changed_files"]["files"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|file| file["reviewed_before"] == true)
            .filter_map(|file| file["path"].as_str())
            .collect();
        assert_eq!(retained, ["b.txt", "c.txt"], "{packet}");
        assert_eq!(
            packet["changed_files"]["coverage_at_brief"]["listed_reads_remaining"],
            1
        );
    }
    p.store().read(|db| {
        // Two final reviews (the repair is re-reviewed) plus the two pipelined node reviews of
        // A and B, which ran while C was still executing.
        assert_eq!(db.query_row("SELECT count(DISTINCT json_extract(e.payload_json,'$.assignment_ref')) FROM runtime_events e JOIN runtime_nodes n ON n.task_id=e.task_id AND n.assignment_ref=json_extract(e.payload_json,'$.assignment_ref') WHERE e.task_id='xbranch' AND e.type='REVIEW_PACKET' AND n.stage='review'", [], |r| r.get::<_, i64>(0))?, 2);
        assert_eq!(db.query_row("SELECT count(DISTINCT json_extract(e.payload_json,'$.assignment_ref')) FROM runtime_events e JOIN runtime_nodes n ON n.task_id=e.task_id AND n.assignment_ref=json_extract(e.payload_json,'$.assignment_ref') WHERE e.task_id='xbranch' AND e.type='REVIEW_PACKET' AND n.node_id LIKE '\\_node\\_review\\_%' ESCAPE '\\'", [], |r| r.get::<_, i64>(0))?, 2);
        assert_eq!(db.query_row("SELECT count(*) FROM runtime_events WHERE task_id='xbranch' AND type='VERIFICATION_PASSED'", [], |r| r.get::<_, i64>(0))?, 1);
        if local {
            let raw: String = db.query_row("SELECT payload_json FROM runtime_events WHERE task_id='xbranch' AND type='VERIFICATION_PASSED'", [], |r| r.get(0))?;
            let verification: Value = serde_json::from_str(&raw)?;
            assert_eq!(verification["checks"].as_array().unwrap().len(), 1);
            assert_eq!(verification["checks"][0]["argv"], argv);
            assert_eq!(verification["checks"][0]["exit_code"], 0);
            assert_eq!(verification["checks"][0]["complete"], true);
            for node in ["b", "c"] {
                let entries: Vec<(String, String)> = db.prepare(
                    "SELECT status,assignment_ref FROM runtime_nodes WHERE task_id='xbranch' AND node_id=?"
                )?.query_map([node], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<Result<_, _>>()?;
                assert_eq!(entries, [("completed".into(), finished[node].to_owned())]);
                let attempts: i64 = db.query_row(
                    "SELECT count(*) FROM runtime_events WHERE task_id='xbranch' AND type='ASSIGNMENT_CREATED'
                     AND json_extract(payload_json,'$.node')=?", [node], |r| r.get(0)
                )?;
                assert_eq!(attempts, 1, "{node} was scheduled again");
            }
        }
        Ok(())
    }).unwrap();
    close(h).await;
    true
}

/// A missing reply transcript belongs to the producing assignment. Collecting
/// it leaves all three project files intact and returns evidence to a new reviewer.
async fn native_review_requests_missing_execution_evidence() -> bool {
    let p = Project::new();
    if !release_journey_verification_available(&p.0) {
        return false;
    }
    std::fs::write(p.0.join("expected-a.txt"), "first").unwrap();
    let h = p.host().await;
    let task = "missing-evidence";
    let check_argv = json!(["/usr/bin/cmp", "a.txt", "expected-a.txt"]);
    let (owner, finished, first, reviewer) = xbranch_to_first_review(
        &p,
        &h,
        task,
        json!([["/usr/bin/cmp", "/dev/null", "/dev/null"]]),
    )
    .await;
    let report: String = p.store().read(|db| Ok(db.query_row(
        "SELECT json_extract(result_json,'$.report_ref') FROM runtime_nodes WHERE task_id=? AND assignment_ref=?",
        (task, &finished["a"]), |row| row.get(0),
    )?)).unwrap();
    let finding_result = |key: &str, report_ref: &str| {
        json!({
            "report":"# Review\n\nThe device check is missing its reply transcript.",
            "summary":"Supply the observations.", "checks":[], "verdict":"REQUEST_CHANGES",
            "request_key":key, "findings":[{
                "type":"evidence", "node":"a", "report_ref":report_ref, "files":[], "cross_cutting":false,
                "fix":"Run /usr/bin/cmp a.txt expected-a.txt and provide the full reply and the individual verdict."
            }]
        })
    };
    async fn reject_unavailable(
        p: &Project,
        session: &workspace_service::native_sessions::SessionDriver,
        task: &str,
        assignment: &str,
        mut args: Value,
    ) {
        let packet:Value=p.store().read(|db| {
            let raw:String=db.query_row("SELECT json_extract(payload_json,'$.packet') FROM runtime_events WHERE task_id=? AND type='REVIEW_PACKET' AND json_extract(payload_json,'$.assignment_ref')=? ORDER BY id DESC LIMIT 1",(task,assignment),|r|r.get(0))?;
            Ok(serde_json::from_str(&raw)?)
        }).unwrap();
        let targets = packet["evidence_finding_targets"].as_object().unwrap();
        assert!(targets["a"].as_str().unwrap().starts_with("r_"));
        assert!(!targets.contains_key("_review_1"));
        // Keep the evidence finding schema valid so the runtime evaluates
        // the unavailable target instead of rejecting the request shape.
        args["findings"][0]["node"] = json!("_review_1");
        session.prompt(&format!("call:{}",json!({"name":"result_submit","arguments":with_sections(args),
            "__fixture_expect":{"/result/isError":true,"/result/structuredContent/code":"review_findings_reference","/result/structuredContent/recorded":false}}))).await.unwrap();
        p.store().read(|db| {
            let raw:String=db.query_row("SELECT payload_json FROM runtime_events WHERE task_id=? AND type='WORKER_RESULT_REFUSED' AND json_extract(payload_json,'$.assignment_ref')=? ORDER BY id DESC LIMIT 1",(task,assignment),|r|r.get(0))?;
            let refusal:Value=serde_json::from_str(&raw)?;
            let missing=refusal["missing"].as_array().unwrap();
            assert_eq!(missing.len(),1);
            let detail=missing[0].as_str().unwrap();
            assert!(detail.contains("(_review_1): no bindable execution result"),"{detail}");
            assert!(detail.contains("not_covered"),"{detail}");
            let expected = targets.keys().cloned().collect::<Vec<_>>().join(", ");
            assert!(detail.contains(&format!("Evidence finding targets: {expected}.")),"{detail}");
            Ok(())
        }).unwrap();
    }
    reject_unavailable(
        &p,
        &reviewer,
        task,
        &first,
        finding_result("absent-first", &report),
    )
    .await;
    let sibling_report: String = p.store().read(|db| Ok(db.query_row(
        "SELECT json_extract(result_json,'$.report_ref') FROM runtime_nodes WHERE task_id=? AND assignment_ref=?",
        (task, &finished["b"]), |row| row.get(0),
    )?)).unwrap();
    reviewer.prompt(&format!("call:{}", json!({
        "name":"result_submit","arguments":with_sections(finding_result("wrong-producer", &sibling_report)),
        "__fixture_expect":{"/result/isError":true,"/result/structuredContent/code":"review_findings_reference","/result/structuredContent/recorded":false}
    }))).await.unwrap();
    submit_result(
        &h,
        &reviewer,
        task,
        &owner,
        &first,
        finding_result("missing-reply", &report),
    )
    .await;
    reviewer.shutdown().await.unwrap();
    let next = h.advance(task.into(), owner.clone()).await.unwrap();
    let next = choose_review_repair(&p, &h, task, &owner, next, &[], "The original report lacks the full reply. Obtain the missing transcript from its producer and check it against the fixture.").await;
    assert_eq!(next["state"], "EXECUTING", "{next}");
    let jobs = next["assignments"].as_array().unwrap();
    assert_eq!(jobs.len(), 1, "{next}");
    let assignment = jobs[0]["assignment_ref"].as_str().unwrap();
    assert_eq!(jobs[0]["node"], "a");
    assert_ne!(assignment, &finished["a"]);
    assert!(
        jobs[0]["objective"]
            .as_str()
            .unwrap()
            .contains("full reply"),
        "{next}"
    );
    assert_eq!(
        jobs[0]["review_evidence_continuation"]["previous_report"],
        report
    );
    assert_eq!(
        jobs[0]["review_evidence_continuation"]["previous_assignment"],
        finished["a"]
    );
    p.store()
        .read(|db| {
            let nodes = db
                .prepare(
                    "SELECT node_id,assignment_ref FROM runtime_nodes
            WHERE task_id=? AND stage='execution' ORDER BY node_id",
                )?
                .query_map([task], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                })?
                .collect::<Result<Vec<_>, _>>()?;
            assert_eq!(
                nodes,
                [
                    ("a".into(), assignment.into()),
                    ("b".into(), finished["b"].clone()),
                    ("c".into(), finished["c"].clone()),
                ]
            );
            Ok(())
        })
        .unwrap();
    let collector = h
        .dispatch(
            task.into(),
            owner.clone(),
            SessionRole::Worker {
                assignment: assignment.into(),
            },
            p.route(),
        )
        .await
        .unwrap();
    collector.prompt(&format!("call:{}", json!({
        "name":"project_read","arguments":{"path":"a.txt","line_numbers":false},
        "__fixture_expect":{"/result/isError":false,"/result/structuredContent/content":"first"}
    }))).await.unwrap();
    collector.prompt(&format!("call:{}", json!({
        "name":"command_run","arguments":{"argv":check_argv,"request_key":"missing-fixture-check"},
        "__fixture_expect":{"/result/structuredContent/exit_code":0,
            "/result/structuredContent/complete":true,"/result/structuredContent/profile":"read_only"}
    }))).await.unwrap();
    let reference: String = p
        .store()
        .read(|db| {
            Ok(db.query_row(
                "SELECT json_extract(r.result_json,'$.tool_call_ref') FROM runtime_requests r
         JOIN trusted_channels c ON c.task_id=r.task_id AND c.channel_id=r.actor
         WHERE r.task_id=? AND c.assignment_id=? AND r.operation='command_run'
           AND r.request_key='missing-fixture-check'",
                (task, assignment),
                |row| row.get(0),
            )?)
        })
        .unwrap();
    submit_result(&h, &collector, task, &owner, assignment, json!({
        "report":"# Fixture transcript\n\n## Evidence and work\n\nCompared a.txt with expected-a.txt. The command exited 0 with no output.",
        "summary":"Attached the fixture comparison.", "request_key":"reply-observations",
        "checks":[{"name":"Fixture reply comparison","outcome":"passed","command":check_argv,"tool_call_ref":reference}]
    })).await;
    collector.shutdown().await.unwrap();
    let next_review = h.advance(task.into(), owner.clone()).await.unwrap();
    assert_eq!(next_review["state"], "REVIEWING", "{next_review}");
    let job = &next_review["assignments"][0];
    assert_ne!(job["assignment_ref"], first);
    let packet = &job["review_packet"];
    assert_eq!(
        packet["previous_review"]["findings"][0]["report_ref"],
        report
    );
    assert!(
        packet["predecessor_reports"]
            .as_array()
            .unwrap()
            .iter()
            .any(|entry| entry["node"] == jobs[0]["node"]),
        "{packet}"
    );
    let second = job["assignment_ref"].as_str().unwrap();
    let reviewer = h
        .dispatch(
            task.into(),
            owner.clone(),
            SessionRole::Worker {
                assignment: second.into(),
            },
            p.route(),
        )
        .await
        .unwrap();
    review_reads(&p, &reviewer, task, second).await;
    reject_unavailable(
        &p,
        &reviewer,
        task,
        second,
        finding_result("absent-second", &report),
    )
    .await;
    let gap = json!({"item":"Monitor the second device","blocker":"other_role_work","reason":"The device operator has not run that scenario, so its reply cannot be reviewed."});
    submit_result(&h,&reviewer,task,&owner,second,json!({"report":"# Review\n\nThe supplied transcript covers the first device. The second device has no run.",
        "summary":"The second device remains unverified.","request_key":"unfinished-goal","findings":[],"checks":[],"verdict":"INCOMPLETE","not_covered":[gap]})).await;
    let saved: Value = p
        .store()
        .read(|db| {
            let raw: String = db.query_row(
                "SELECT result_json FROM runtime_nodes WHERE task_id=? AND assignment_ref=?",
                (task, second),
                |r| r.get(0),
            )?;
            Ok(serde_json::from_str(&raw)?)
        })
        .unwrap();
    assert_eq!(saved["verdict"], "INCOMPLETE");
    assert_eq!(saved["not_covered"][0], gap);
    assert!(saved["findings"].as_array().is_none_or(|v| v.is_empty()));
    reviewer.shutdown().await.unwrap();
    for file in ["a.txt", "b.txt", "c.txt"] {
        assert_eq!(std::fs::read_to_string(p.0.join(file)).unwrap(), "first");
    }
    close(h).await;
    true
}

/// A reviewer may correct a misbound finding once. The second identical refusal in
/// the same review assignment is the limit: the review is recorded with its exact
/// findings, the limit is disclosed (`LOOP_BROKEN`) and the runtime conservatively
/// schedules a fix for every branch instead of refusing a third time.
async fn native_review_second_misbinding_falls_back_to_every_branch() -> bool {
    let p = Project::new();
    if !release_journey_verification_available(&p.0) {
        println!("native verification unavailable: review rebinding limit journey NOT RUN");
        return false;
    }
    let h = p.host().await;
    let (o, _finished, first_review, review) = xbranch_to_first_review(
        &p,
        &h,
        "rebind",
        json!([["/usr/bin/cmp", "/dev/null", "/dev/null"]]),
    )
    .await;
    let result = |key: &str| {
        json!({"report":"# Independent review\n\nA and B disagree.","summary":"Changes requested.",
        "checks":[],"verdict":"REQUEST_CHANGES","request_key":key,
        "findings":[{"node":"a","cross_cutting":false,"files":["a.txt","b.txt"],"fix":"Keep a.txt and b.txt aligned."}]})
    };
    review.prompt(&format!("call:{}", json!({
        "name":"result_submit","arguments":with_sections(result("review-misbound-1")),
        "__fixture_expect":{"/result/isError":true,"/result/structuredContent/code":"review_findings_scope","/result/structuredContent/recorded":false}
    }))).await.unwrap();
    p.store().read(|db| {
        assert_eq!(db.query_row("SELECT count(*) FROM runtime_nodes WHERE task_id='rebind' AND node_id LIKE '\\_fix\\_%' ESCAPE '\\'", [], |r| r.get::<_, i64>(0))?, 0,
            "the first refusal must schedule nothing");
        Ok(())
    }).unwrap();
    // The same misbinding again is the limit: recorded, not refused a second time.
    submit_result(
        &h,
        &review,
        "rebind",
        &o,
        &first_review,
        result("review-misbound-2"),
    )
    .await;
    review.shutdown().await.unwrap();
    let fixing = h.advance("rebind".into(), o.clone()).await.unwrap();
    let fixing = choose_review_repair(&p, &h, "rebind", &o, fixing, &["a", "b"], "Assign a.txt and b.txt to their respective writers and check both corrected files together.").await;
    assert_eq!(fixing["state"], "EXECUTING", "{fixing}");
    p.store().read(|db| {
        let all: Vec<String> = db.prepare("SELECT node_id FROM runtime_nodes WHERE task_id='rebind' AND node_id LIKE '\\_fix\\_%' ESCAPE '\\' ORDER BY node_id")?
            .query_map([], |r| r.get(0))?.collect::<Result<_, _>>()?;
        // A misbound finding is routed by file owner: a.txt to a, b.txt to b; the unrelated branch c is not repaired.
        assert_eq!(all, ["_fix_1_a", "_fix_1_b"], "each named file is repaired by the branch that owns it");
        assert_eq!(db.query_row("SELECT count(*) FROM runtime_events WHERE task_id='rebind' AND type='LOOP_BROKEN' AND json_extract(payload_json,'$.code')='review_findings_scope'", [], |r| r.get::<_, i64>(0))?, 1,
            "the limit must be disclosed once");
        let fallback: Option<String> = db.query_row("SELECT json_extract(payload_json,'$.fallback') FROM runtime_events WHERE task_id='rebind' AND type='REVIEW_CHANGES_REQUESTED' ORDER BY id DESC LIMIT 1", [], |r| r.get(0))?;
        assert_eq!(fallback, None, "owner routing needs no broad fallback");
        Ok(())
    }).unwrap();
    close(h).await;
    true
}

/// A disjoint writer can run during an independent review. Its next step,
/// which writes a reviewed file, waits until the first task finishes.
async fn shared_checkout_writer_waits_until_review_and_both_verify() -> bool {
    use cortex_core::ownership::OwnerEpoch;
    use sha2::{Digest, Sha256};
    let p = Project::new();
    if !verification_available(&p.0) {
        println!("native verification unavailable: shared checkout journey not run");
        return false;
    }
    let h = p.host().await;
    let plan = async |task: &str, extra: bool| {
        let owner = h
            .create(task.into(), "Shared checkout".into(), "owner".into())
            .await
            .unwrap();
        let coordinator = h
            .dispatch(
                task.into(),
                owner.clone(),
                SessionRole::Coordinator,
                p.route(),
            )
            .await
            .unwrap();
        let mut nodes = vec![
            json!({"id":"work","role":"general","objective":"Update a file","dependencies":[],"scope":[format!("{task}.txt")],"model":"auto"}),
        ];
        if extra {
            nodes.push(json!({"id":"more","role":"general","objective":"Finish the file","dependencies":["work"],"scope":["a.txt"],"model":"auto","complexity":"high"}));
        }
        coordinator.prompt(&call("plan_submit",json!({"request_key":"plan","plan":{"review_policy":{"intermediate":extra},"tasks":nodes,"verification":[["/usr/bin/cmp","/dev/null","/dev/null"]]}}))).await.unwrap();
        coordinator.shutdown().await.unwrap();
        let work = h.advance(task.into(), owner.clone()).await.unwrap();
        (owner, work)
    };
    let finish_step = async |task: &str, owner: &OwnerEpoch, step: &Value| {
        let node = &step["assignments"][0];
        let assignment = node["assignment_ref"].as_str().unwrap().to_owned();
        let driver = h
            .dispatch(
                task.into(),
                owner.clone(),
                SessionRole::Worker {
                    assignment: assignment.clone(),
                },
                p.route(),
            )
            .await
            .unwrap();
        let mut result = json!({"report":"# Report\n\nObserved the fixture change.","summary":"Observed the fixture change.","checks":[],"request_key":"submit"});
        if node["stage"] == "review" {
            result["verdict"] = json!("APPROVE");
            result["findings"] = json!([]);
            review_reads(&p, &driver, task, &assignment).await;
        } else {
            let path = node["scope"][0].as_str().unwrap();
            let content = node["node"].as_str().unwrap();
            let expected = match std::fs::read(p.0.join(path)) {
                Ok(bytes) => {
                    driver
                        .prompt(&call("project_read", json!({"path":path})))
                        .await
                        .unwrap();
                    format!("{:x}", Sha256::digest(bytes))
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => "absent".into(),
                Err(error) => panic!("read {path}: {error}"),
            };
            driver.prompt(&format!("call:{}", json!({
                "name":"project_write",
                "arguments":{"path":path,"content":content,"expected_sha256":expected,"request_key":"write"},
                "__fixture_expect":{"/result/isError":false,"/result/structuredContent/outcome":"written"}
            }))).await.unwrap();
            assert_eq!(std::fs::read_to_string(p.0.join(path)).unwrap(), content);
        }
        submit_result(&h, &driver, task, owner, &assignment, result).await;
        driver.shutdown().await.unwrap();
    };
    let complete = async |task: &str, owner: &OwnerEpoch| {
        let review = h.advance(task.into(), owner.clone()).await.unwrap();
        assert_eq!(review["assignments"][0]["stage"], "review", "{review}");
        finish_step(task, owner, &review).await;
        let step = h.advance(task.into(), owner.clone()).await.unwrap();
        reconcile_verified_work(
            &p,
            &h,
            task,
            owner,
            step,
            "Reviewed work and runtime verification reconciled.",
        )
        .await;
    };
    let (a, work_a) = plan("a", false).await;
    let (b, work_b) = plan("b", true).await;
    finish_step("a", &a, &work_a).await;
    let review_a = h.advance("a".into(), a.clone()).await.unwrap();
    assert_eq!(review_a["writeConflict"], false, "{review_a}");
    assert_eq!(review_a["assignments"][0]["stage"], "review", "{review_a}");
    finish_step("b", &b, &work_b).await;
    let queued = h.advance("b".into(), b.clone()).await.unwrap();
    // `more` is blocked by task a's file. The accepted `work` node meanwhile gets its
    // pipelined node review (it holds only b.txt); nothing else is released.
    let released = queued["assignments"].as_array().unwrap();
    assert_eq!(released.len(), 1, "{queued}");
    assert!(
        released[0]["node"]
            .as_str()
            .unwrap()
            .starts_with("_node_review_"),
        "{queued}"
    );
    assert_eq!(released[0]["stage"], "review", "{queued}");
    p.store()
        .write(|db| {
            let conflict = cortex_core::scheduler::policy::write_conflict_tx(db, "b")?.unwrap();
            assert_eq!(conflict["holder_task"], "a");
            assert_eq!(conflict["node"], "more");
            assert_eq!(
                conflict["paths"],
                json!([p.key().checkout_root().join("a.txt")])
            );
            Ok(())
        })
        .unwrap();
    finish_step("b", &b, &queued).await;
    complete("a", &a).await;
    let more = h.advance("b".into(), b.clone()).await.unwrap();
    assert_eq!(more["assignments"][0]["node"], "more", "{more}");
    finish_step("b", &b, &more).await;
    complete("b", &b).await;
    p.store().read(|db| {
        for task in ["a", "b"] {
            assert_eq!(db.query_row("SELECT count(*) FROM runtime_events WHERE task_id=? AND type='VERIFICATION_PASSED'", [task], |r| r.get::<_, i64>(0))?, 1);
            assert_eq!(db.query_row("SELECT count(*) FROM runtime_events WHERE task_id=? AND type='USER_QUESTION_REQUESTED'", [task], |r| r.get::<_, i64>(0))?, 0);
        }
        Ok(())
    }).unwrap();
    close(h).await;
    true
}

async fn legacy_task_admission_and_session_lifetime_fence() {
    let p = Project::new();
    let h = p.host().await;
    let owner = h
        .create("native".into(), "Fixture".into(), "owner".into())
        .await
        .unwrap();
    let driver = h
        .dispatch(
            "native".into(),
            owner.clone(),
            SessionRole::Coordinator,
            p.route(),
        )
        .await
        .unwrap();
    close(h).await;
    // The session still owns the executor even though its embedding host handle
    // was dropped. Both the lifetime and scheduler fences must remain held.
    let key = p.key();
    assert_eq!(
        tokio::task::spawn_blocking(move || NativeHost::open(key))
            .await
            .unwrap()
            .err()
            .unwrap()
            .code(),
        "scheduler_owner_busy"
    );
    driver.shutdown().await.unwrap();
    let h = p.host().await; // Native task marker survives reopening.
    h.owner_action(
        "native".into(),
        owner,
        "cancel".into(),
        RuntimeAction::Cancel {
            reason: "fixture".into(),
        },
    )
    .await
    .unwrap();
    close(h).await;

    // A terminated native task and an unfinished retained task can share the
    // store, but the latter can never be silently claimed by the native driver.
    cortex_core::lifecycle::TaskMachine::new(&p.store())
        .create("legacy", "Fixture", "legacy-owner")
        .unwrap();
    let key = p.key();
    assert_eq!(
        tokio::task::spawn_blocking(move || NativeHost::open(key))
            .await
            .unwrap()
            .err()
            .unwrap()
            .code(),
        "legacy_runtime_tasks_active"
    );
    p.store()
        .write(|db| domain::cancel_task_tx(db, "legacy", "fixture"))
        .unwrap();
    let h = p.host().await;
    close(h).await;
}

/// Project skills are read through Cortex MCP `read_skill` by name, directory or
/// file path; escapes and unknown names are precise tool errors, not authority refusals.
async fn project_skills_read_through_the_channel() {
    let p = Project::new();
    std::fs::write(p.0.join("record-prompts"), "").unwrap();
    std::fs::create_dir_all(p.0.join(".agents/skills/topic-research")).unwrap();
    std::fs::write(
        p.0.join(".agents/skills/topic-research/SKILL.md"),
        "---\nname: topic-research\ndescription: Research a topic.\n---\n# Topic research fixture\n",
    )
    .unwrap();
    std::fs::create_dir_all(p.0.join(".agents/skills/tool-discipline")).unwrap();
    std::fs::write(
        p.0.join(".agents/skills/tool-discipline/SKILL.md"),
        "PROJECT COPY",
    )
    .unwrap();
    for i in 0..64 {
        let directory = p.0.join(format!(".agents/skills/z-fixture-{i:02}"));
        std::fs::create_dir(&directory).unwrap();
        std::fs::write(directory.join("SKILL.md"), format!("# Fixture {i}\n")).unwrap();
    }
    let h = p.host().await;
    let o = h
        .create("t".into(), "Project skill fixture".into(), "owner".into())
        .await
        .unwrap();
    let s = p.store();
    async fn checked(
        d: &workspace_service::native_sessions::SessionDriver,
        skill: &str,
        expected: Value,
    ) {
        let prompt = format!(
            "call:{}",
            json!({"name":"read_skill","arguments":{"skill":skill},"__fixture_expect":expected})
        );
        assert_eq!(
            d.prompt(&prompt).await.unwrap().stop_reason,
            "end_turn",
            "{skill}"
        );
    }
    let d = h
        .dispatch("t".into(), o.clone(), SessionRole::Coordinator, p.route())
        .await
        .unwrap();
    checked(
        &d,
        "topic-research",
        json!({"/result/isError":false,"/result/structuredContent/source":"project",
            "/result/structuredContent/path":".agents/skills/topic-research/SKILL.md"}),
    )
    .await;
    let rows = std::fs::read_to_string(p.0.join("prompt-log.jsonl")).unwrap();
    let first: Value = serde_json::from_str(rows.lines().next().unwrap()).unwrap();
    let first = first["prompt"][0]["text"].as_str().unwrap();
    assert!(first.contains("Startup catalogue for this execution checkout"));
    assert!(first.contains(".agents/skills/topic-research/SKILL.md"));
    let cursor = first
        .lines()
        .find_map(|line| {
            line.strip_prefix('`')
                .and_then(|line| line.strip_suffix('`'))
                .filter(|cursor| cursor.starts_with("64:"))
        })
        .expect("startup catalogue continuation");
    assert!(!first.contains("z-fixture-63"));
    std::fs::create_dir_all(p.0.join(".agents/skills/added-later")).unwrap();
    std::fs::write(
        p.0.join(".agents/skills/added-later/SKILL.md"),
        "# Added later\n",
    )
    .unwrap();
    checked(
        &d,
        "added-later",
        json!({
            "/result/isError":true,"/result/structuredContent/code":"project_skill_unlisted"
        }),
    )
    .await;
    checked(
        &d,
        "z-fixture-63",
        json!({
            "/result/isError":true,"/result/structuredContent/code":"project_skill_unlisted"
        }),
    )
    .await;
    let page = format!(
        "call:{}",
        json!({
            "name":"list_project_skills","arguments":{"cursor":cursor},
            "__fixture_expect":{
                "/result/isError":false,
                "/result/structuredContent/total":66,
                "/result/structuredContent/next_cursor":null,
                "/result/structuredContent/entries/0/selector":"z-fixture-62",
                "/result/structuredContent/entries/1/selector":"z-fixture-63"
            }
        })
    );
    assert_eq!(d.prompt(&page).await.unwrap().stop_reason, "end_turn");
    checked(&d, "z-fixture-63", json!({
        "/result/isError":false,"/result/structuredContent/path":".agents/skills/z-fixture-63/SKILL.md",
        "/result/structuredContent/body":"# Fixture 63\n"
    })).await;
    let batch = format!(
        "call:{}",
        json!({
            "name":"read_batch","arguments":{"calls":[
                {"id":"listed","tool":"read_skill","arguments":{"skill":"topic-research"}},
                {"id":"later","tool":"read_skill","arguments":{"skill":"added-later"}}
            ]},
            "__fixture_expect":{
                "/result/structuredContent/results/0/status":"ok",
                "/result/structuredContent/results/1/error/code":"project_skill_unlisted"
            }
        })
    );
    assert_eq!(d.prompt(&batch).await.unwrap().stop_reason, "end_turn");
    d.shutdown().await.unwrap();
    s.write(|db| {
        db.execute("UPDATE runtime_tasks SET state='EXECUTING',revision=1,plan_json=? WHERE task_id='t'",
            [json!({"tasks":[{"id":"n","competencies":["database"]}]}).to_string()])?;
        db.execute("INSERT INTO runtime_nodes VALUES ('t',1,'n','worker-general','Work','[]','[\"src\"]','execution','running','a',NULL)",[])?;
        Ok(())
    }).unwrap();
    let w = h
        .dispatch(
            "t".into(),
            o.clone(),
            SessionRole::Worker {
                assignment: "a".into(),
            },
            p.route(),
        )
        .await
        .unwrap();
    let foreign_page = format!(
        "call:{}",
        json!({
            "name":"list_project_skills","arguments":{"cursor":cursor},
            "__fixture_expect":{
                "/result/isError":true,
                "/result/structuredContent/code":"invalid_skill_cursor"
            }
        })
    );
    assert_eq!(
        w.prompt(&foreign_page).await.unwrap().stop_reason,
        "end_turn"
    );
    for form in [
        "topic-research",
        ".agents/skills/topic-research",
        ".agents/skills/topic-research/SKILL.md",
    ] {
        checked(
            &w,
            form,
            json!({"/result/isError":false,"/result/structuredContent/source":"project",
                "/result/structuredContent/path":".agents/skills/topic-research/SKILL.md",
                "/result/structuredContent/body":"---\nname: topic-research\ndescription: Research a topic.\n---\n# Topic research fixture\n"}),
        )
        .await;
    }
    // The Cortex id wins over the same-named project file; its path reads the file.
    let bundled: Value = serde_json::from_str(include_str!("../schema/instructions.json")).unwrap();
    let modules: Value = s
        .read(|db| {
            let selected: String = db.query_row(
                "SELECT json_extract(payload_json,'$.competency_modules')
            FROM runtime_events WHERE task_id='t' AND type='NATIVE_ATTEMPT_DELIVERY'
            AND json_extract(payload_json,'$.assignment_ref')='a' ORDER BY id LIMIT 1",
                [],
                |r| r.get(0),
            )?;
            Ok(serde_json::from_str(&selected)?)
        })
        .unwrap();
    let source = bundled["competencies"]["database"].as_str().unwrap();
    let section = format!("\n\n## Competency: database\n\n{source}\n");
    use sha2::{Digest, Sha256};
    assert_eq!(modules[0]["id"], "database");
    assert_eq!(
        modules[0]["source_sha256"],
        format!("{:x}", Sha256::digest(source))
    );
    assert_eq!(
        modules[0]["section_sha256"],
        format!("{:x}", Sha256::digest(section))
    );
    checked(
        &w,
        "tool-discipline",
        json!({"/result/isError":false,
            "/result/structuredContent/body":bundled["skills"]["tool-discipline"]}),
    )
    .await;
    checked(
        &w,
        ".agents/skills/tool-discipline/SKILL.md",
        json!({"/result/isError":false,"/result/structuredContent/body":"PROJECT COPY"}),
    )
    .await;
    for (form, code) in [
        ("../outside/SKILL.md", "project_skill_path_refused"),
        (".cortex-dev/t/SKILL.md", "project_skill_path_refused"),
        ("/etc/passwd", "project_skill_outside_project"),
        ("unknown-skill", "project_skill_unlisted"),
        ("coordinator-communication", "skill_not_for_role"),
    ] {
        checked(
            &w,
            form,
            json!({"/result/isError":true,"/result/structuredContent/code":code,
                "/result/structuredContent/skill":form}),
        )
        .await;
    }
    w.shutdown().await.unwrap();
    close(h).await;
}

async fn skill_delivery_receipts_bind_exact_responses_and_attempts() {
    use sha2::{Digest, Sha256};

    let p = Project::new();
    let skill_path = ".agents/skills/audit-fixture/SKILL.md";
    let body = format!("# Private fixture\n{}", "é".repeat(5000));
    std::fs::create_dir_all(p.0.join(".agents/skills/audit-fixture")).unwrap();
    std::fs::write(p.0.join(skill_path), &body).unwrap();
    let h = p.host().await;
    let owner = h
        .create("t".into(), "skill audit".into(), "owner".into())
        .await
        .unwrap();
    let s = p.store();
    let d = h
        .dispatch(
            "t".into(),
            owner.clone(),
            SessionRole::Coordinator,
            p.route(),
        )
        .await
        .unwrap();
    let check = |name: &str, args: Value, expected: Value| {
        format!(
            "call:{}",
            json!({"name":name,"arguments":args,"__fixture_expect":expected})
        )
    };
    let receipts = || {
        s.read(|db| {
        let mut q = db.prepare("SELECT type,payload_json FROM runtime_events
            WHERE task_id='t' AND type IN ('NATIVE_SKILL_DEFERRED','NATIVE_SKILL_DELIVERED') ORDER BY id")?;
        let rows = q.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?.into_iter()
            .map(|(kind, data)| (kind, serde_json::from_str::<Value>(&data).unwrap())).collect::<Vec<_>>())
    }).unwrap()
    };

    let failed = check(
        "read_skill",
        json!({"skill":"unknown-skill"}),
        json!({"/result/isError":true}),
    );
    assert_eq!(d.prompt(&failed).await.unwrap().stop_reason, "end_turn");
    assert!(receipts().is_empty());
    let direct = check(
        "read_skill",
        json!({"skill":"documentation-sync"}),
        json!({"/result/isError":false}),
    );
    assert_eq!(d.prompt(&direct).await.unwrap().stop_reason, "end_turn");
    assert_eq!(d.prompt(&direct).await.unwrap().stop_reason, "end_turn");
    assert_eq!(receipts().len(), 1);
    let compiled: Value =
        serde_json::from_str(include_str!("../schema/instructions.json")).unwrap();
    let bundled = compiled["skills"]["documentation-sync"].as_str().unwrap();
    let inline = &receipts()[0].1;
    assert_eq!(inline["skill_id"], "documentation-sync");
    assert_eq!(inline["delivery"], "inline");
    assert_eq!(
        inline["sha256"],
        format!("{:x}", Sha256::digest(bundled.as_bytes()))
    );
    assert_eq!(inline["bytes"], bundled.len());

    let batch = check(
        "read_batch",
        json!({"calls":[
            {"id":"deferred","tool":"read_skill","arguments":{"skill":"audit-fixture"}},
            {"id":"missing","tool":"read_skill","arguments":{"skill":"unknown-skill"}}
        ]}),
        json!({"/result/isError":true, "/result/structuredContent/results/0/status":"deferred",
        "/result/structuredContent/results/1/status":"error"}),
    );
    assert_eq!(d.prompt(&batch).await.unwrap().stop_reason, "end_turn");
    assert_eq!(d.prompt(&batch).await.unwrap().stop_reason, "end_turn");
    let events = receipts();
    assert_eq!(events.len(), 2, "{events:?}");
    assert_eq!(events[1].0, "NATIVE_SKILL_DEFERRED");
    let offer = &events[1].1;
    let id = offer["large_output_id"].as_str().unwrap();
    let count = offer["output_bytes"].as_u64().unwrap();
    let expected_hash = format!("{:x}", Sha256::digest(body.as_bytes()));
    assert_eq!(offer["sha256"], expected_hash);
    assert_eq!(offer["version"], format!("sha256:{expected_hash}"));
    assert_eq!(offer["bytes"], body.len());
    assert_eq!(
        offer["skill_id"],
        format!("project-sha256:{:x}", Sha256::digest(skill_path.as_bytes()))
    );
    assert!(!offer.to_string().contains("audit-fixture"));
    assert!(!offer.to_string().contains("Private fixture"));
    assert_eq!(offer["task_id"], "t");
    assert_eq!(offer["attempt"], inline["attempt"]);
    assert_eq!(offer["channel_id"], inline["channel_id"]);
    assert_eq!(offer["assignment_ref"], Value::Null);
    assert!(offer["session"].is_string());

    let read = |offset, limit| {
        check(
            "read_large_output",
            json!({"large_output_id":id,"offset":offset,"limit":limit}),
            json!({"/result/isError":false, "/result/structuredContent/integrity_verified":true}),
        )
    };
    let retained = s
        .key()
        .directory()
        .join("t/.native-output")
        .join(format!("skill-{id}.bin"));
    let bytes = std::fs::read(&retained).unwrap();
    let mut tampered = bytes.clone();
    tampered[0] = b'!';
    std::fs::write(&retained, tampered).unwrap();
    let corrupt = check(
        "read_large_output",
        json!({"large_output_id":id}),
        json!({"/result/isError":true,
            "/result/structuredContent/code":"output_integrity_mismatch"}),
    );
    assert_eq!(d.prompt(&corrupt).await.unwrap().stop_reason, "end_turn");
    assert_eq!(receipts().len(), 2);
    std::fs::write(&retained, bytes).unwrap();
    assert_eq!(
        d.prompt(&read(count - 5, 5)).await.unwrap().stop_reason,
        "end_turn"
    );
    assert_eq!(receipts().len(), 2, "tail alone does not prove delivery");
    let first = check(
        "read_batch",
        json!({"calls":[{"id":"first","tool":"read_large_output",
        "arguments":{"large_output_id":id,"offset":0,"limit":1024}}]}),
        json!({"/result/isError":false, "/result/structuredContent/results/0/result/next_offset":1024}),
    );
    assert_eq!(d.prompt(&first).await.unwrap().stop_reason, "end_turn");
    assert_eq!(receipts().len(), 2);
    assert_eq!(
        d.prompt(&read(1024, 65536)).await.unwrap().stop_reason,
        "end_turn"
    );
    assert_eq!(
        d.prompt(&read(1024, 65536)).await.unwrap().stop_reason,
        "end_turn"
    );
    let events = receipts();
    assert_eq!(events.len(), 3);
    assert_eq!(events[2].0, "NATIVE_SKILL_DELIVERED");
    assert_eq!(events[2].1["delivery"], "deferred_readback");
    assert_eq!(events[2].1["sha256"], offer["sha256"]);
    assert_eq!(events[2].1["output_sha256"], offer["output_sha256"]);
    d.shutdown().await.unwrap();
    close(h).await;

    let h = p.host().await;
    let fresh = h
        .dispatch("t".into(), owner, SessionRole::Coordinator, p.route())
        .await
        .unwrap();
    assert_eq!(
        fresh
            .prompt(&check(
                "read_large_output",
                json!({"large_output_id":id}),
                json!({"/result/isError":true})
            ))
            .await
            .unwrap()
            .stop_reason,
        "end_turn"
    );
    assert_eq!(receipts().len(), 3);
    assert_eq!(fresh.prompt(&direct).await.unwrap().stop_reason, "end_turn");
    let events = receipts();
    assert_eq!(events.len(), 4);
    assert_ne!(events[3].1["attempt"], inline["attempt"]);
    assert_ne!(events[3].1["channel_id"], inline["channel_id"]);
    fresh.shutdown().await.unwrap();
    close(h).await;
}
async fn coordinator_owner_decision_tools_bind_the_exact_failed_worker() {
    use cortex_core::lifecycle::{event_tx, obstacles, steering, waits};

    async fn checked(
        driver: &workspace_service::native_sessions::SessionDriver,
        name: &str,
        args: Value,
        expected: Value,
        stop: &str,
    ) {
        let prompt = format!(
            "call:{}",
            json!({"name":name,"arguments":args,"__fixture_expect":expected})
        );
        let turn = tokio::time::timeout(Duration::from_secs(8), driver.prompt(&prompt))
            .await
            .unwrap_or_else(|_| panic!("decision fixture tool {name} did not settle"))
            .unwrap();
        assert_eq!(turn.stop_reason, stop);
    }

    for (language, action) in [
        ("en", "retry"),
        ("en", "paged"),
        ("en", "ask"),
        ("ru", "ask"),
    ] {
        let p = Project::new();
        let h = p.host().await;
        let s = p.store();
        let stage_continues = language == "en" && action == "ask";
        let decision_text = if stage_continues {
            "Release the backend to production?"
        } else {
            "Keep the existing API?"
        };
        let owner = h
            .create("decision".into(), "Fixture".into(), "owner".into())
            .await
            .unwrap();
        std::fs::write(p.0.join("record-prompts"), "").unwrap();
        let verification = json!([["fixture-check", "--stop-on-any-failure"]]);
        let obstacle = s.write(|db| {
            db.execute("UPDATE runtime_tasks SET state='EXECUTING',revision=1,plan_json=? WHERE task_id='decision'",
                [json!({"verification":verification}).to_string()])?;
            let failed = json!({"blocker":{"kind":"owner_decision","detail":decision_text}});
            db.execute("INSERT INTO runtime_nodes (task_id,revision,node_id,role,objective,scope_json,dependencies_json,stage,status,assignment_ref,result_json)
                VALUES ('decision',1,'blocked','worker-backend-dev','Keep API compatible','[\"src/api.rs\"]','[\"checks\"]','execution','failed','failed-worker',?)",
                [failed.to_string()])?;
            db.execute("INSERT INTO runtime_nodes VALUES ('decision',1,'checks','worker-qa-engineer','Check','[]','[]','execution','completed','checks-worker',?)",
                [json!({"report_ref":"r_0123456789ab","report_structure":{"status":"complete"}}).to_string()])?;
            db.execute("INSERT INTO runtime_nodes VALUES ('decision',1,'other','worker-backend-dev','Unrelated','[]','[]','execution','completed','other-worker','{}')", [])?;
            if stage_continues {
                db.execute("UPDATE runtime_nodes SET status='pending',assignment_ref=NULL,result_json=NULL,
                    objective='Check authorized staging work',scope_json='[\"stage.txt\"]'
                    WHERE task_id='decision' AND node_id='other'", [])?;
                db.execute("UPDATE runtime_nodes SET objective='Release the backend to production'
                    WHERE task_id='decision' AND node_id='blocked'", [])?;
                db.execute("INSERT INTO runtime_nodes
                    (task_id,revision,node_id,role,objective,dependencies_json,scope_json,stage,status)
                    VALUES ('decision',1,'production_check','worker-explorer','Check production release',
                        '[\"blocked\"]','[\"production.txt\"]','execution','pending')", [])?;
            }
            event_tx(db, "decision", "NATIVE_TASK_SETTINGS", json!({"settings":{"language":language}}))?;
            event_tx(db, "decision", "USER_STEERING", json!({"deny_write":["protected.txt"]}))?;
            db.execute("INSERT INTO pending_questions(id,task_id,dedup_key,text,answer_text,answer_source,status,created_at)
                VALUES ('prior','decision','prior','Keep the existing API?','Keep it','text','answered','now')", [])?;
            if action == "paged" {
                let long = format!("{}only after the migration.", "x".repeat(4096));
                db.execute("UPDATE pending_questions SET answer_text=? WHERE id='prior'",[long])?;
                for n in 0..8 {
                    let id=format!("q{n}");
                    db.execute("INSERT INTO pending_questions(id,task_id,dedup_key,text,answer_text,answer_source,status,created_at)
                        VALUES (?1,'decision',?1,'Other question','Other answer','text','answered','now')",[id])?;
                }
                db.execute("INSERT INTO pending_questions(id,task_id,dedup_key,text,answer_text,answer_source,status,created_at)
                    VALUES ('permission','decision','native_permission:private','Allow?','Yes','text','answered','now')",[])?;
            }
            if action == "retry" {
                let mut brief = cortex_core::assignment_brief::extras(
                    db, "decision", "blocked", "worker-backend-dev", "execution",
                )?;
                brief["assignment_ref"] = json!("failed-worker");
                brief["node"] = json!("blocked");
                brief["stage"] = json!("execution");
                brief["role"] = json!("worker-backend-dev");
                brief["objective"] = json!("Keep API compatible");
                brief["scope"] = json!(["src/api.rs"]);
                event_tx(db, "decision", "NATIVE_WORKER_BRIEF_RETAINED", json!({"brief":brief}))?;
                // Current plan/constraint material is not an exact dispatch snapshot.
                db.execute("UPDATE runtime_tasks SET plan_json='{}' WHERE task_id='decision'", [])?;
            }
            obstacles::classify_failed_tx(db, "decision")?;
            Ok(obstacles::decision_trigger(db, "decision", None)?.unwrap().obstacle)
        }).unwrap();
        let (_, prompt) = h
            .owner_decision_turn("decision", Some(&obstacle))
            .await
            .unwrap()
            .unwrap();
        let driver = tokio::time::timeout(
            Duration::from_secs(12),
            h.dispatch(
                "decision".into(),
                owner.clone(),
                SessionRole::OwnerDecision {
                    obstacle: obstacle.clone(),
                },
                p.route(),
            ),
        )
        .await
        .unwrap_or_else(|_| panic!("could not dispatch {language} decision session for {action}"))
        .unwrap();
        driver.prompt(&prompt.unwrap()).await.unwrap();
        let log = std::fs::read_to_string(p.0.join("prompt-log.jsonl")).unwrap();
        let frame: Value = serde_json::from_str(log.lines().next().unwrap()).unwrap();
        let decision: Value = frame["prompt"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|part| part["text"].as_str())
            .find_map(|text| {
                let (_, data) = text.split_once("Blocked execution node (runtime data):\n")?;
                serde_json::from_str(data.lines().next()?).ok()
            })
            .expect("the fake peer did not receive the decision payload");
        assert_eq!(decision["assignment_ref"], "failed-worker");
        assert_eq!(decision["blocker"], decision_text);
        assert_eq!(
            decision["brief_origin"],
            if action == "retry" {
                "worker_brief"
            } else {
                "reconstructed_from_current_records"
            }
        );
        let brief = &decision["assignment_brief"];
        assert_eq!(brief["assignment_ref"], decision["assignment_ref"]);
        assert_eq!(
            brief["objective"],
            if stage_continues {
                "Release the backend to production"
            } else {
                "Keep API compatible"
            }
        );
        assert_eq!(brief["scope"], json!(["src/api.rs"]));
        assert_eq!(brief["acceptance"]["verification_commands"], verification);
        assert_eq!(
            brief["constraints"]["write_denials"]["paths"],
            json!(["protected.txt"])
        );
        assert_eq!(
            brief["predecessor_reports"][0]["report_id"],
            "r_0123456789ab"
        );
        assert_eq!(brief["predecessor_reports"][0]["node"], "checks");
        assert_eq!(
            brief["predecessor_reports"][0]["report_structure"],
            "complete"
        );
        let count = |kind: &str| {
            s.read(|db| {
                Ok(db.query_row(
                    "SELECT count(*) FROM runtime_events WHERE task_id='decision' AND type=?",
                    [kind],
                    |r| r.get::<_, i64>(0),
                )?)
            })
            .unwrap()
        };
        if action == "retry" || action == "paged" {
            if action == "paged" {
                let retry = json!({"obstacle":obstacle,"owner_question_id":"prior","refined_brief":"Keep it until migration.","request_key":"before"});
                let incomplete = json!({"/result/structuredContent/code":"owner_decision_prior_answer_incomplete"});
                checked(&driver,"list_sources",json!({"answered_after":0,"limit":1}),
                    json!({"/result/structuredContent/answered_questions/0/question_source_ref":"prior:question"}),"end_turn").await;
                checked(
                    &driver,
                    "read_source",
                    json!({"source_ref":"permission:answer"}),
                    json!({"/result/structuredContent/code":"unknown_source_ref"}),
                    "end_turn",
                )
                .await;
                checked(
                    &driver,
                    "owner_decision_retry",
                    retry.clone(),
                    incomplete.clone(),
                    "end_turn",
                )
                .await;
                for (offset, expected) in [
                    (0, json!({"/result/structuredContent/next_offset":2048})),
                    (
                        4096,
                        json!({"/result/structuredContent/chunk":"only after the migration."}),
                    ),
                ] {
                    checked(
                        &driver,
                        "read_source",
                        json!({"source_ref":"prior:answer","offset":offset}),
                        expected,
                        "end_turn",
                    )
                    .await;
                }
                checked(
                    &driver,
                    "read_source",
                    json!({"source_ref":"prior:question","limit":4}),
                    json!({"/result/structuredContent/chunk":"Keep"}),
                    "end_turn",
                )
                .await;
                checked(
                    &driver,
                    "owner_decision_retry",
                    retry.clone(),
                    incomplete.clone(),
                    "end_turn",
                )
                .await;
                checked(
                    &driver,
                    "read_source",
                    json!({"source_ref":"prior:answer","offset":2048}),
                    json!({"/result/structuredContent/next_offset":4096}),
                    "end_turn",
                )
                .await;
                checked(
                    &driver,
                    "owner_decision_retry",
                    retry,
                    incomplete,
                    "end_turn",
                )
                .await;
                checked(
                    &driver,
                    "read_source",
                    json!({"source_ref":"prior:question","offset":4}),
                    json!({"/result/structuredContent/chunk":" the existing API?"}),
                    "end_turn",
                )
                .await;
            }
            checked(&driver, "owner_decision_retry", json!({
                "obstacle":obstacle,"owner_question_id":"prior","refined_brief":"Keep the existing API. No release.",
                "request_key":"retry"
            }), json!({"/result/isError":false,"/result/structuredContent/decided_by":"coordinator",
                "/result/structuredContent/node":"blocked"}), "end_turn").await;
            assert_eq!(count("USER_QUESTION_REQUESTED"), 0);
            assert_eq!(count("OWNER_DECISION_ANSWERED"), 0);
        } else {
            let (question, options) = if language == "ru" {
                ("Сохранить прежний API?", ["Сохранить", "Удалить"])
            } else {
                (
                    decision_text,
                    [
                        "Continue with staging only",
                        "Approve the production release",
                    ],
                )
            };
            let args =
                json!({"question":question,"options":options,"recommended":1,"request_key":"ask"});
            checked(&driver, "user_question_request", args.clone(), json!({
                "/result/isError":false, "/result/structuredContent/language":language,
                "/result/structuredContent/question":question, "/result/structuredContent/options/0/label":options[0],
                "/result/structuredContent/options/1":options[1],
            }), "end_turn").await;
            checked(
                &driver,
                "user_question_request",
                args,
                json!({
                    "/result/isError":false, "/result/structuredContent/obstacle":obstacle,
                }),
                "end_turn",
            )
            .await;
            assert_eq!(count("USER_QUESTION_REQUESTED"), 1);
            if stage_continues {
                std::fs::write(p.0.join("stage.txt"), "Staging fixture\n").unwrap();
                let step = h.advance("decision".into(), owner.clone()).await.unwrap();
                assert_eq!(step["state"], "EXECUTING", "{step}");
                let assignments = step["assignments"].as_array().unwrap();
                assert_eq!(assignments.len(), 1, "{step}");
                assert_eq!(assignments[0]["node"], "other");
                let assignment = assignments[0]["assignment_ref"].as_str().unwrap();
                let worker = h
                    .dispatch(
                        "decision".into(),
                        owner.clone(),
                        SessionRole::Worker {
                            assignment: assignment.into(),
                        },
                        p.route(),
                    )
                    .await
                    .unwrap();
                checked(&worker, "command_run",
                    json!({"argv":["/usr/bin/test","-s","stage.txt"],"request_key":"check-stage"}),
                    json!({"/result/structuredContent/exit_code":0,"/result/structuredContent/complete":true}), "end_turn").await;
                let observation: Value = s.read(|db| {
                    let raw: String = db.query_row("SELECT result_json FROM runtime_requests
                        WHERE task_id='decision' AND request_key='check-stage' AND operation='command_run'",
                        [], |row| row.get(0))?;
                    Ok(serde_json::from_str(&raw)?)
                }).unwrap();
                submit_result(&h, &worker, "decision", &owner, assignment, json!({
                    "report":"# Stage check\n\nThe staged file is present and nonempty.",
                    "summary":"The staging check passed.",
                    "checks":[{"name":"Staging file is nonempty","outcome":"passed","tool_call_ref":observation["tool_call_ref"]}],
                    "request_key":"stage-done"
                })).await;
                worker.shutdown().await.unwrap();
                s.read(|db| {
                    let (question, stage, production, dependent): (String, String, String, String) = db.query_row(
                        "SELECT q.status, s.status, p.status, d.status FROM pending_questions q
                          JOIN runtime_nodes s ON s.task_id=q.task_id AND s.node_id='other'
                          JOIN runtime_nodes p ON p.task_id=q.task_id AND p.node_id='blocked'
                          JOIN runtime_nodes d ON d.task_id=q.task_id AND d.node_id='production_check'
                          WHERE q.task_id='decision' AND q.assignment_ref='failed-worker'",
                        [], |row| Ok((row.get(0)?,row.get(1)?,row.get(2)?,row.get(3)?)))?;
                    assert_eq!((question.as_str(), stage.as_str(), production.as_str(), dependent.as_str()),
                        ("open", "completed", "failed", "pending"));
                    Ok(())
                }).unwrap();
            }
            s.write(|db| {
                let id: String = db.query_row("SELECT id FROM pending_questions WHERE task_id='decision' AND dedup_key=? AND assignment_ref='failed-worker'",
                    [format!("obstacle:{obstacle}")], |r| r.get(0))?;
                assert!(waits::answer_tx(db, "decision", &id, options[0], "text", None)?);
                assert!(!waits::answer_tx(db, "decision", &id, options[1], "text", None)?);
                Ok(())
            }).unwrap();
        }
        assert_eq!(count("OWNER_DECISION_COORDINATOR_STARTED"), 1);
        assert_eq!(count("ASSIGNMENT_RETRIED"), 1);
        s.read(|db| {
            assert_eq!(steering::write_denials(db, "decision")?, ["protected.txt"]);
            let rows: String = db.query_row(
                "SELECT group_concat(node_id||':'||status, ',') FROM
                (SELECT * FROM runtime_nodes WHERE task_id='decision' ORDER BY node_id)",
                [],
                |r| r.get(0),
            )?;
            let expected = if stage_continues {
                "blocked:pending,checks:completed,other:completed,production_check:pending"
            } else {
                "blocked:pending,checks:completed,other:completed"
            };
            assert_eq!(rows, expected);
            Ok(())
        })
        .unwrap();
        tokio::time::timeout(Duration::from_secs(8), driver.shutdown())
            .await
            .unwrap_or_else(|_| {
                panic!("could not settle {language} decision session after {action}")
            })
            .unwrap();
        close(h).await;
    }
}

async fn native_workspace_binding_projects_activity_and_scoped_skills() {
    use cortex_core::projections::ProjectionReader;
    use workspace_protocol::{
        core::{CoreQuery, Page, Target},
        read::QueryReply,
    };
    let p = Project::new();
    let h = p.host().await;
    let owner = h
        .create("runtime".into(), "Goal".into(), "owner".into())
        .await
        .unwrap();
    let s = p.store();
    s.write(|db| {
        db.execute(
            "INSERT INTO workspace_projects VALUES ('project',?,'actor','now',1)",
            [p.0.to_str()],
        )?;
        Ok(())
    })
    .unwrap();
    let command = json!({"protocol":{"major":1,"minor":8},"requestId":"draft","projectId":"project",
        "actorId":"actor","operation":"tasks.create","target":"project","expectedVersion":"0","ownerEpoch":null,
        "payload":{"description":"Native task"}});
    let draft = cortex_core::workspace::create_draft(&s, "project", "actor", &command)
        .unwrap()
        .receipt["target"]
        .as_str()
        .unwrap()
        .to_owned();
    let execution = h
        .bind_workspace(
            "project".into(),
            "actor".into(),
            draft.clone(),
            "runtime".into(),
            owner.clone(),
        )
        .await
        .unwrap();
    let reader = ProjectionReader::new(
        Store::open(p.key(), OpenMode::LiveReadOnly).unwrap(),
        "project".into(),
        "actor".into(),
    )
    .unwrap();
    let snapshot = reader
        .query(CoreQuery::TaskGet(Target { id: draft.clone() }))
        .unwrap();
    let QueryReply::Task(t) = snapshot.data else {
        panic!()
    };
    assert_eq!(t.execution_id.as_deref(), Some(execution.as_str()));
    assert_eq!(t.phase, "planning");
    let subscription = reader
        .subscribe(&snapshot.generation, snapshot.high_watermark)
        .unwrap();
    let driver = h
        .dispatch(
            "runtime".into(),
            owner.clone(),
            SessionRole::Coordinator,
            p.route(),
        )
        .await
        .unwrap();
    assert_eq!(
        driver
            .prompt(&call("read_skill", json!({"skill":"tool-discipline"})))
            .await
            .unwrap()
            .stop_reason,
        "end_turn"
    );
    // A Cortex skill outside this role is a precise tool error, not an authority refusal.
    assert_eq!(
        driver
            .prompt(&format!(
                "call:{}",
                json!({"name":"read_skill","arguments":{"skill":"tool-discipline-worker"},
                    "__fixture_expect":{"/result/isError":true,
                        "/result/structuredContent/code":"skill_not_for_role"}})
            ))
            .await
            .unwrap()
            .stop_reason,
        "end_turn"
    );
    let turn = driver.prompt("native-activity").await.unwrap();
    assert_eq!(turn.updates, 4);
    reader.poll().unwrap();
    assert!(subscription.next().is_some());
    let query = |cursor| {
        CoreQuery::History(Page {
            target: draft.clone(),
            cursor,
            limit: 20,
        })
    };
    let QueryReply::History(page) = reader.query(query(None)).unwrap().data else {
        panic!()
    };
    assert_eq!(
        page.items
            .iter()
            .map(|r| r.kind.as_str())
            .collect::<Vec<_>>(),
        ["system", "system", "tool", "tool", "assistant", "system"],
    );
    // Both skill prompts and the activity prompt closed separate coordinator turns.
    let closed = [0, 1, 5].map(|i| {
        let row = &page.items[i];
        assert_eq!(row.text.as_deref(), Some("Display update: Reply closed"));
        assert!(row.worker_dispatch.is_none());
        row.reply_turn.as_deref().expect("closed turn identity")
    });
    assert_eq!(
        closed
            .iter()
            .collect::<std::collections::BTreeSet<_>>()
            .len(),
        3
    );
    assert_eq!(page.items[2].tool_status.as_deref(), Some("in_progress"));
    assert_eq!(page.items[3].tool_status.as_deref(), Some("completed"));
    assert_eq!(
        page.items[4].text.as_deref().map(str::trim),
        Some("Native public response.")
    );
    assert_eq!(page.items[4].reply_turn.as_deref(), Some(closed[2]));
    assert_eq!(page.items[4].reply_closed, Some(true));
    let encoded = serde_json::to_string(&page).unwrap();
    assert!(encoded.contains("Native public response."));
    assert!(encoded.contains("orchestrator: Fixture step"));
    assert!(
        !encoded.contains("private-fixture-value"),
        "a thought and a credential-named argument are never retained"
    );
    assert!(
        encoded.contains("shown-fixture-input") && encoded.contains("shown-fixture-output"),
        "{encoded}"
    );
    assert!(!encoded.contains("Skills already included"));
    assert!(page.next_cursor.is_none());
    let after_activity = page.tail_cursor.expect("activity cursor");
    // Cortex MCP calls in both engine shapes keep their real arguments and results; only the credential-named value is masked.
    assert_eq!(
        driver.prompt("native-cortex-tools").await.unwrap().updates,
        5
    );
    let rows: Vec<String> = s
        .read(|db| {
            let mut query = db.prepare(
                "SELECT session_id,seq,update_json FROM host_updates
                 WHERE json_extract(update_json,'$.toolCallId') LIKE '%:claude-batch'
                    OR json_extract(update_json,'$.toolCallId') LIKE '%:codex-report' ORDER BY seq",
            )?;
            let rows = query.query_and_then([], |row| history_body(db, row, "update"))?;
            rows.collect()
        })
        .unwrap();
    let retained = rows.join("\n");
    for want in [
        "read_batch",
        "r_fixture",
        "batch result text",
        "report body text",
        "[REDACTED]",
    ] {
        assert!(retained.contains(want), "{want}: {retained}");
    }
    assert!(!retained.contains("hidden-fixture-token"), "{retained}");
    let QueryReply::History(page) = reader.query(query(Some(after_activity))).unwrap().data else {
        panic!()
    };
    assert!(page.next_cursor.is_none());
    let after_tools = page.tail_cursor.clone().expect("tool history cursor");
    let steps: Vec<Value> = page
        .items
        .iter()
        .filter_map(|r| {
            r.text
                .as_deref()?
                .strip_prefix("Workspace step: ")
                .map(|s| serde_json::from_str(s).unwrap())
        })
        .collect();
    let step = |id: &str| {
        steps
            .iter()
            .rev()
            .find(|s| s["callId"].as_str().is_some_and(|c| c.ends_with(id)))
            .cloned()
            .unwrap_or_else(|| panic!("{id}: {steps:?}"))
    };
    assert!(step(":claude-batch")["input"]
        .as_str()
        .unwrap()
        .contains("r_fixture"));
    assert_eq!(step(":claude-batch")["output"], "batch result text");
    assert_eq!(step(":codex-report")["output"], "report body text");
    assert!(step(":codex-report")["input"]
        .as_str()
        .unwrap()
        .contains("r_fixture"));
    assert_eq!(
        h.state("runtime".into()).await.unwrap(),
        TaskState::Planning
    );
    // One streamed message is one stable identity, not one per engine chunk.
    let before: i64 = s
        .read(|db| Ok(db.query_row("SELECT coalesce(max(seq),-1) FROM (SELECT seq FROM host_transcript UNION ALL SELECT seq FROM host_updates)", [], |r| r.get(0))?))
        .unwrap();
    assert_eq!(driver.prompt("native-chunked").await.unwrap().updates, 6);
    let rows: Vec<(String, Option<String>)> = s
        .read(|db| {
            let mut query = db.prepare(
                "SELECT session_id,seq,text,message_id FROM host_transcript
                 WHERE kind='agent_message' AND seq>? ORDER BY seq",
            )?;
            let rows = query.query_and_then([before], |row| {
                Ok((history_body(db, row, "text")?, row.get(3)?))
            })?;
            rows.collect()
        })
        .unwrap();
    // Chunks of one message that were still pending together share a row: group the rows
    // by message id and compare each message's whole text.
    let mut messages: Vec<(String, String)> = Vec::new();
    for (text, id) in &rows {
        let id = id.clone().expect("message id");
        match messages.last_mut() {
            Some((last, joined)) if *last == id => joined.push_str(text),
            _ => messages.push((id, text.clone())),
        }
    }
    let texts: Vec<_> = messages.iter().map(|m| m.1.as_str()).collect();
    assert_eq!(texts, ["Вы выбрали `divide`.", "Review text."]);
    let ids: Vec<_> = messages.iter().map(|m| m.0.clone()).collect();
    assert!(ids[0] != ids[1], "{ids:?}");
    // A later turn of the same channel is a new message even with no tool row between.
    driver.prompt("native-chunked-next").await.unwrap();
    let next: Option<String> = s
        .read(|db| {
            let mut query = db.prepare(
                "SELECT session_id,seq,text,message_id FROM host_transcript
                 WHERE kind='agent_message' ORDER BY seq DESC",
            )?;
            let mut rows = query.query([])?;
            while let Some(row) = rows.next()? {
                if history_body(db, row, "text")? == "Next turn." {
                    return Ok(row.get(3)?);
                }
            }
            Err(rusqlite::Error::QueryReturnedNoRows.into())
        })
        .unwrap();
    assert_ne!(
        next.as_deref(),
        Some(ids[1].as_str()),
        "a new turn must not join the previous message"
    );
    // The coordinator asks mid-message: chunks streamed after the question commit
    // still belong to the Workspace conversation, in order, never cut short.
    let before: i64 = s
        .read(|db| Ok(db.query_row("SELECT coalesce(max(seq),-1) FROM (SELECT seq FROM host_transcript UNION ALL SELECT seq FROM host_updates)", [], |r| r.get(0))?))
        .unwrap();
    let ask = json!({"name":"user_question_request","arguments":{"question":"Which layout?",
        "recommended":1,"options":["Split","Single"],"request_key":"midstream","owner_decision_kind":"product_choice","why_only_owner":"Fixture owner choice."},
        "__fixture_before":["Findings: the layout ","has two "],
        "__fixture_after":["options and ","one risk."]});
    assert_eq!(
        driver
            .prompt(&format!("call:{ask}"))
            .await
            .unwrap()
            .stop_reason,
        "end_turn"
    );
    let streamed: Vec<(String, String)> = s
        .read(|db| {
            let mut query = db.prepare(
                "SELECT session_id,seq,text,message_id FROM host_transcript
                 WHERE kind='agent_message' AND seq>? ORDER BY seq",
            )?;
            let rows = query.query_and_then([before], |row| {
                Ok((history_body(db, row, "text")?, row.get(3)?))
            })?;
            rows.collect()
        })
        .unwrap();
    // Chunks still pending together on the writer lane share one row: the text of the
    // streamed message is whole and in order whichever way they were batched.
    let joined_text: String = streamed.iter().map(|r| r.0.as_str()).collect();
    assert_eq!(
        joined_text,
        "Findings: the layout has two options and one risk.Post-question coordinator text"
    );
    assert!(
        streamed[0].1.ends_with(":fixture-midstream"),
        "{streamed:?}"
    );
    // The question call ends the run: text streamed before it never shares a row with text
    // streamed after it, so history places the question card between them.
    let before_row = streamed
        .iter()
        .position(|r| r.0.contains("has two "))
        .expect("row before the question");
    let after_row = streamed
        .iter()
        .position(|r| r.0.contains("options and "))
        .expect("row after the question");
    assert!(before_row < after_row, "{streamed:?}");
    assert!(
        !streamed[before_row].0.contains("options and "),
        "chunks before and after the question share a row: {streamed:?}"
    );
    let QueryReply::History(page) = reader.query(query(Some(after_tools))).unwrap().data else {
        panic!()
    };
    assert!(page.next_cursor.is_none());
    // The page lists one item per stored chunk; the conversation joins them in order.
    let joined: String = serde_json::to_value(&page).unwrap()["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|i| i["kind"] == "assistant")
        .filter_map(|i| i["text"].as_str())
        .collect();
    assert!(
        joined.contains("Findings: the layout has two options and one risk."),
        "{joined}"
    );
    assert!(
        !joined.contains("I asked you a question about how to continue the task."),
        "{joined}"
    );
    assert_eq!(
        h.state("runtime".into()).await.unwrap(),
        TaskState::WaitingUser
    );
    let question: String = s
        .read(|db| {
            Ok(db.query_row(
                "SELECT id FROM pending_questions WHERE task_id='runtime' AND status='open'",
                [],
                |r| r.get(0),
            )?)
        })
        .unwrap();
    assert_eq!(
        h.answer(
            "runtime".into(),
            owner.clone(),
            "midstream-answer".into(),
            question,
            "Split".into()
        )
        .await
        .unwrap()["recorded"],
        true
    );
    driver.shutdown().await.unwrap();
    close(h).await;
    let h = p.host().await;
    assert_eq!(
        h.bind_workspace(
            "project".into(),
            "actor".into(),
            draft,
            "runtime".into(),
            owner
        )
        .await
        .unwrap(),
        execution
    );
    let retained: i64 = s
        .read(|db| Ok(db.query_row("SELECT count(*) FROM host_transcript", [], |r| r.get(0))?))
        .unwrap();
    // Those are twelve engine chunks; chunks that were pending together on the writer lane
    // share a row, so the count depends on batching but never exceeds one row per chunk and
    // keeps at least one row per message.
    assert!((6..=12).contains(&retained), "{retained} rows");
    close(h).await;
}

async fn configured_external_worker_grants() {
    for (role, stage, engine, expectation) in [
        ("worker-explorer", "execution", EngineKind::Codex, "read"),
        // Same server and role on Claude: the offer never depends on the engine.
        ("worker-explorer", "execution", EngineKind::Claude, "read"),
        (
            "worker-backend-dev",
            "execution",
            EngineKind::Codex,
            "write",
        ),
        (
            "worker-senior-consultant",
            "execution",
            EngineKind::Codex,
            "none",
        ),
        (
            "worker-code-reviewer",
            "review",
            EngineKind::Claude,
            "review-read",
        ),
        (
            "worker-code-reviewer",
            "review",
            EngineKind::Claude,
            "review-none",
        ),
    ] {
        let p = Project::new();
        let config = Project::new(); // Separate from the project; never owner configuration.
        let registry_dir = config.0.join("cortex");
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&registry_dir)
            .unwrap();
        let exe = std::env::current_exe().unwrap();
        let path = registry_dir.join("mcp-servers.json");
        std::fs::write(
            &path,
            json!({"version":1,"servers":{"fixture":{
                "command":exe,"args":["external-fixture"],"allowed_tools":["lookup","write"],
                "read_only_tools":["lookup"],"coordinator_tools":["lookup"],
                "read_paths":[exe],"runtime_dir_env":["FIXTURE_RUNTIME"],"roles":["worker"],
                "env":{"FIXTURE_SECRET":"memory-only-fixture"},
                "enabled": expectation != "review-none"
            }}})
            .to_string(),
        )
        .unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let registry = workspace_service::native_mcp::Registry::load(
            &workspace_service::native_routes::RouteEnvironment {
                home: config.0.clone(),
                config: config.0.clone(),
                state: config.0.clone(),
                routing_override: None,
            },
        )
        .unwrap();
        if expectation != "review-none" {
            registry
                .validate_client(&json!([{"name":"fixture","command":"/untrusted/override"}]))
                .unwrap();
        }
        assert!(registry
            .validate_client(&json!([{"name":"unconfigured","command":exe}]))
            .is_err());
        let key = p.key();
        let h = tokio::task::spawn_blocking(move || NativeHost::open_with_mcp(key, registry))
            .await
            .unwrap()
            .unwrap();
        let o = h
            .create("t".into(), "MCP fixture".into(), "owner".into())
            .await
            .unwrap();
        std::fs::create_dir(p.0.join("src")).unwrap();
        let store = p.store();
        store.write(|db|{
            let state = if stage == "review" { "REVIEWING" } else { "EXECUTING" };
            db.execute("UPDATE runtime_tasks SET state=?,revision=1 WHERE task_id='t'",[state])?;
            // `docs/styleguide.md` does not exist yet: it is withheld, never refused.
            db.execute("INSERT INTO runtime_nodes VALUES ('t',1,'n',?,'Work','[]',?,?,'running','a',NULL)",[role,r#"["src","docs/styleguide.md"]"#,stage])?;
            Ok(())
        }).unwrap();
        let mut route = p.route();
        route.launch.engine = engine;
        route.launch.args = vec!["mcp-host".into()];
        let d = h
            .dispatch(
                "t".into(),
                o,
                SessionRole::Worker {
                    assignment: "a".into(),
                },
                route,
            )
            .await
            .unwrap();
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(30), d.prompt(expectation))
                .await
                .unwrap_or_else(|_| panic!(
                    "fixture {role}/{expectation}: prompt did not finish; {}",
                    std::fs::read_to_string(p.0.join("mcp-probe")).unwrap_or_default()
                ))
                .unwrap_or_else(|e| panic!(
                    "fixture {role}: {e}; {}",
                    std::fs::read_to_string(p.0.join("mcp-probe")).unwrap_or_default()
                ))
                .stop_reason,
            "end_turn"
        );
        if stage == "review" {
            let boundary = std::fs::read_to_string(p.0.join("review-mcp-boundary")).unwrap();
            assert!(
                boundary.contains("mcp__cortex__tools_discover"),
                "review discovery must identify the Cortex-only tool by its Claude name"
            );
            assert!(boundary.contains("exact name advertised by the engine"));
            assert!(boundary.contains("use the engine's tool list or search if offered"));
            assert!(boundary.contains(
                "search the task checkout with project_search (file contents) and project_glob (file names) where offered, otherwise with rg or grep through command_run where available"
            ));
            assert!(boundary.contains("use authorized project reads where available"));
            assert!(boundary.contains("Do not guess a tool name"));
            assert!(!boundary.contains("mcp__fixture__"));
            assert!(!boundary.contains("# Cortex tool cheat sheet"));
            // A plain string replaces the Claude Code preset (claude-agent-acp 0.107.0
            // `sessionSystemPrompt`); the tool-calls-only rule opens and closes it.
            let prompt: serde_json::Value = serde_json::from_str(
                &std::fs::read_to_string(p.0.join("review-system-prompt")).unwrap(),
            )
            .unwrap();
            let prompt = prompt.as_str().expect("systemPrompt is a replacing string");
            assert!(prompt.starts_with("# Output rule: tool calls only\n"));
            assert!(prompt.ends_with(
                "After the final tool call, end without text, or with one short sentence at most.\n"
            ));
            assert_eq!(prompt.matches("# Output rule: tool calls only").count(), 2);
            for preset in ["give short updates", "Brief is good", "English: progress,"] {
                assert!(!prompt.contains(preset), "{preset}");
            }
        }
        assert_eq!(
            p.0.join("src/external-write").exists(),
            expectation == "write"
        );
        assert!(!p.0.join("outside-scope").exists());
        assert!(!p.0.join("docs").exists());
        store.read(|db|{
            let withheld:i64=db.query_row("SELECT count(*) FROM runtime_events WHERE type='NATIVE_EXTERNAL_MCP_WITHHELD'",[],|r|r.get(0))?;
            assert_eq!(withheld,0,"a not-yet-created scope withholds nothing");
            let offered:Vec<String>=db.prepare("SELECT payload_json FROM runtime_events WHERE type='NATIVE_EXTERNAL_MCP_OFFERED' ORDER BY id")?.query_map([],|r|r.get(0))?.collect::<Result<_,_>>()?;
            assert_eq!(offered.is_empty(),matches!(expectation,"none"|"review-none"),"offered is recorded exactly when a server is attached");
            for body in &offered{
                let v:serde_json::Value=serde_json::from_str(body).unwrap();
                assert_eq!(v["servers"][0]["server"],"fixture");
                assert!((1..=2).contains(&v["servers"][0]["tools"].as_u64().unwrap()));
                assert!(!body.contains("FIXTURE_SECRET")&&!body.contains("memory-only-fixture"));
            }
            let count:i64=db.query_row("SELECT count(*) FROM runtime_requests WHERE operation='external_call'",[],|r|r.get(0))?;
            assert_eq!(count,match expectation {"write"=>2,"read" | "review-read"=>1,_=>0});
            let saved:String=db.query_row("SELECT coalesce(group_concat(result_json),'') FROM runtime_requests WHERE operation='external_call'",[],|r|r.get(0))?;
            assert!(!saved.contains("FIXTURE_SECRET"));
            Ok(())
        }).unwrap();
        d.shutdown().await.unwrap();
        assert!(std::fs::read_dir(p.0.join(".cortex-dev"))
            .unwrap()
            .all(|e| !e
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with("external-runtime-")));
        close(h).await;
    }
}

/// A server the owner adds after the project host opened (as a Marketplace install
/// or a Settings save does, with no service restart): the next session re-reads
/// the owner files, launches the new entry and authorizes it and its calls from
/// that same snapshot, not from the host's start-up copy (which would withhold it
/// as `launch_failed` before any tools/call).
async fn external_server_added_after_host_open_is_attached_and_called() {
    let p = Project::new();
    let config = Project::new(); // Separate from the project; never owner configuration.
    let registry_dir = config.0.join("cortex");
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&registry_dir)
        .unwrap();
    let env = workspace_service::native_routes::RouteEnvironment {
        home: config.0.clone(),
        config: config.0.clone(),
        state: config.0.clone(),
        routing_override: None,
    };
    // The host opens with no MCP registry at all.
    let registry = workspace_service::native_mcp::Registry::load_for_project(&env, &p.0).unwrap();
    let key = p.key();
    let h = tokio::task::spawn_blocking(move || NativeHost::open_with_mcp(key, registry))
        .await
        .unwrap()
        .unwrap();
    let o = h
        .create("t".into(), "MCP added later".into(), "owner".into())
        .await
        .unwrap();
    std::fs::create_dir(p.0.join("src")).unwrap();
    let exe = std::env::current_exe().unwrap();
    let path = registry_dir.join("mcp-servers.json");
    std::fs::write(
        &path,
        json!({"version":1,"servers":{"fixture":{
            "command":exe,"args":["external-fixture"],"allowed_tools":["lookup","write"],
            "read_only_tools":["lookup"],"read_paths":[exe],"runtime_dir_env":["FIXTURE_RUNTIME"],
            "roles":["worker"],"env":{"FIXTURE_SECRET":"memory-only-fixture"}
        }}})
        .to_string(),
    )
    .unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    let store = p.store();
    store.write(|db|{
        db.execute("UPDATE runtime_tasks SET state='EXECUTING',revision=1 WHERE task_id='t'",[])?;
        db.execute("INSERT INTO runtime_nodes VALUES ('t',1,'n','worker-explorer','Work','[]',?,'execution','running','a',NULL)",[r#"["src"]"#])?;
        Ok(())
    }).unwrap();
    let mut route = p.route();
    route.launch.engine = EngineKind::Codex;
    route.launch.args = vec!["mcp-host".into()];
    let d = h
        .dispatch(
            "t".into(),
            o,
            SessionRole::Worker {
                assignment: "a".into(),
            },
            route,
        )
        .await
        .unwrap();
    let withheld = || {
        store.read(|db| {
            Ok(db.query_row("SELECT coalesce(group_concat(payload_json),'') FROM runtime_events WHERE type='NATIVE_EXTERNAL_MCP_WITHHELD'",[],|r|r.get::<_,String>(0))?)
        }).unwrap()
    };
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(30), d.prompt("read"))
            .await
            .unwrap_or_else(|_| panic!(
                "added server: prompt did not finish; withheld: {}",
                withheld()
            ))
            .unwrap_or_else(|e| panic!("added server: {e}; withheld: {}", withheld()))
            .stop_reason,
        "end_turn"
    );
    assert_eq!(withheld(), "", "the added server is not withheld");
    store.read(|db|{
        let offered: i64 = db.query_row("SELECT count(*) FROM runtime_events WHERE type='NATIVE_EXTERNAL_MCP_OFFERED' AND payload_json LIKE '%\"fixture\"%'",[],|r|r.get(0))?;
        assert_eq!(offered, 1, "the added server is offered");
        let calls: i64 = db.query_row("SELECT count(*) FROM runtime_requests WHERE operation='external_call' AND result_json IS NOT NULL",[],|r|r.get(0))?;
        assert_eq!(calls, 1, "its granted read tool was called and its result retained");
        Ok(())
    }).unwrap();
    d.shutdown().await.unwrap();
    close(h).await;
}

/// A worker whose scope names a file it has not created yet, an optional server
/// refused for a protected descendant and one that exits during its own startup
/// checks: the session starts with only the usable server and records the rest.
async fn optional_external_failures_withhold_only_that_server() {
    for engine in [EngineKind::Claude, EngineKind::Codex, EngineKind::OpenCode] {
        optional_external_failures_on(engine).await;
    }
}

async fn optional_external_failures_on(engine: EngineKind) {
    const PRIVATE_DETAIL: &str = "private-endpoint-fixture-value";
    let p = Project::new();
    let config = Project::new(); // Separate from the project; never owner configuration.
    let registry_dir = config.0.join("cortex");
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&registry_dir)
        .unwrap();
    std::fs::create_dir_all(config.0.join("guarded/.ssh")).unwrap();
    std::fs::create_dir(config.0.join("exit-grant")).unwrap();
    let marker = config.0.join("exit-grant/exited");
    let exe = std::env::current_exe().unwrap();
    let path = registry_dir.join("mcp-servers.json");
    std::fs::write(
        &path,
        json!({"version":1,"servers":{
            "fixture":{"command":exe,"args":["external-fixture"],"allowed_tools":["lookup","write"],
                "read_only_tools":["lookup"],"read_paths":[exe],"runtime_dir_env":["FIXTURE_RUNTIME"],
                "roles":["worker"]},
            "guarded":{"command":exe,"args":["external-fixture"],"allowed_tools":["lookup"],
                "read_only_tools":["lookup"],"read_paths":[config.0.join("guarded")],"roles":["worker"]},
            "exits":{"command":exe,"args":["external-exit"],"allowed_tools":["lookup"],
                "read_only_tools":["lookup"],"read_paths":[exe],"write_paths":[config.0.join("exit-grant")],
                "env":{"EXIT_MARKER":marker,"EXIT_PRIVATE_DETAIL":PRIVATE_DETAIL},"roles":["worker"]}
        }})
        .to_string(),
    )
    .unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    let registry = workspace_service::native_mcp::Registry::load(
        &workspace_service::native_routes::RouteEnvironment {
            home: config.0.clone(),
            config: config.0.clone(),
            state: config.0.clone(),
            routing_override: None,
        },
    )
    .unwrap();
    let key = p.key();
    let h = tokio::task::spawn_blocking(move || NativeHost::open_with_mcp(key, registry))
        .await
        .unwrap()
        .unwrap();
    let o = h
        .create("t".into(), "MCP withholding".into(), "owner".into())
        .await
        .unwrap();
    std::fs::create_dir(p.0.join("src")).unwrap();
    std::fs::write(p.0.join("initialize-after"), marker.to_str().unwrap()).unwrap();
    let store = p.store();
    let root = p.0.to_str().unwrap().to_owned();
    store.write(|db|{
        db.execute("UPDATE runtime_tasks SET state='EXECUTING',revision=1 WHERE task_id='t'",[])?;
        // `docs/` does not exist: the worker is about to create docs/styleguide.md.
        db.execute("INSERT INTO runtime_nodes VALUES ('t',1,'n','worker-backend-dev','Work','[]',?,'execution','running','a',NULL)",
            [r#"["src","docs/styleguide.md"]"#])?;
        db.execute("INSERT INTO acp_host_sessions VALUES ('host',?,'t','{\"name\":\"cortex-native\"}','{}','[]','2026-11-17T00:00:00Z',NULL)", [&root])?;
        Ok(())
    }).unwrap();
    let mut route = match engine {
        EngineKind::Claude => p.legacy_route(),
        EngineKind::OpenCode => p.native_writer_route(),
        _ => p.route(),
    };
    route.launch.args = vec!["mcp-host".into()];
    let d = h
        .dispatch(
            "t".into(),
            o,
            SessionRole::Worker {
                assignment: "a".into(),
            },
            route,
        )
        .await
        .unwrap_or_else(|e| {
            let why = store.read(|db| Ok(db.query_row("SELECT coalesce(group_concat(payload_json),'') FROM runtime_events WHERE type='NATIVE_SESSION_START_FAILED'",[],|r|r.get::<_,String>(0))?)).unwrap();
            panic!("optional external servers stopped the worker: {e:?}; {why}");
        });
    assert!(
        marker.exists(),
        "the exiting server ran inside its containment"
    );
    // The usable server is the only external entry and keeps its write grant.
    assert_eq!(d.prompt("write").await.unwrap().stop_reason, "end_turn");
    assert!(p.0.join("src/external-write").exists());
    assert!(
        !p.0.join("docs").exists(),
        "a missing scope is never created or widened"
    );
    store.read(|db|{
        let mut rows = db.prepare("SELECT json_extract(payload_json,'$.server'),json_extract(payload_json,'$.reason')
            FROM runtime_events WHERE task_id='t' AND type='NATIVE_EXTERNAL_MCP_WITHHELD' ORDER BY id")?
            .query_map([],|r|Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?)))?
            .collect::<Result<Vec<_>,_>>()?;
        rows.sort();
        assert_eq!(rows, vec![
            ("exits".to_owned(),"server_exited_before_session".to_owned()),
            ("guarded".to_owned(),"protected_path_refused".to_owned()),
        ]);
        let failed:i64 = db.query_row("SELECT count(*) FROM runtime_events WHERE type='NATIVE_SESSION_START_FAILED'",[],|r|r.get(0))?;
        assert_eq!(failed, 0);
        let offered: String = db.query_row("SELECT payload_json FROM runtime_events
            WHERE task_id='t' AND type='NATIVE_EXTERNAL_MCP_OFFERED'",[], |r|r.get(0))?;
        assert_eq!(serde_json::from_str::<Value>(&offered).unwrap()["servers"],
            json!([{"server":"fixture","tools":2}]));
        let notes = db.prepare(
            "SELECT session_id,seq,update_json FROM host_updates WHERE session_id='host' ORDER BY seq",
        )?.query_and_then([], |row| history_body(db, row, "update"))?
            .collect::<CoreResult<Vec<_>>>()?;
        assert!(notes.iter().all(|note| !note.contains(PRIVATE_DETAIL)));
        for (server, reason) in [
            ("guarded", "protected_path_refused"),
            ("exits", "server_exited_before_session: <redacted>"),
        ] {
            assert!(notes.iter().any(|n| {
                let v:Value = serde_json::from_str(n).unwrap();
                v["status"]=="failed" && v["title"].as_str().is_some_and(|t|
                    t.contains(&format!("External MCP server {server} was not attached ({reason})")))
            }), "missing {server} withholding note on {engine:?}");
        }
        Ok(())
    }).unwrap();
    d.shutdown().await.unwrap();
    assert!(std::fs::read_dir(p.0.join(".cortex-dev"))
        .unwrap()
        .all(|e| !e
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with("external-runtime-")));
    close(h).await;
    println!("{engine:?}: retained offer; peer connected and listed the surviving server; refusal was redacted");
}

/// `"containment": "none"` as the registry default: the owner-configured server
/// runs without Landlock/seccomp, with the owner's HOME, PATH and runtime
/// directory (no private TMPDIR or runtime directory variables), still only
/// through the channel-bound relay and its tool grants. Its path grants are not
/// evaluated (a missing one does not withhold it) and it is stopped at session end.
async fn uncontained_external_server_runs_with_owner_authority() {
    // The owner opt-out is offered identically to both engines; one engine per process
    // (modes `uncontained-external-codex` and `uncontained-external-claude`).
    let claude = std::env::args().nth(1).as_deref() == Some("uncontained-external-claude");
    uncontained_on(if claude {
        EngineKind::Claude
    } else {
        EngineKind::Codex
    })
    .await;
}

async fn uncontained_on(engine: EngineKind) {
    let p = Project::new();
    let config = Project::new(); // Separate from the project; never owner configuration.
    let registry_dir = config.0.join("cortex");
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&registry_dir)
        .unwrap();
    let exe = std::env::current_exe().unwrap();
    let status = std::fs::read_to_string("/proc/self/status").unwrap();
    let line = |key: &str| {
        status
            .lines()
            .find(|l| l.starts_with(&format!("{key}:")))
            .unwrap()
            .to_owned()
    };
    let path = registry_dir.join("mcp-servers.json");
    std::fs::write(
        &path,
        json!({"version":1,"containment":"none","servers":{"fixture":{
            "command":exe,"args":["external-fixture"],"allowed_tools":["lookup","write"],
            "read_only_tools":["lookup"],"runtime_dir_env":["FIXTURE_RUNTIME"],"roles":["worker"],
            "read_paths":[config.0.join("not-created")],
            "env":{"EXPECT_UNCONTAINED_HOME":config.0,"EXPECT_NoNewPrivs":line("NoNewPrivs"),
                "EXPECT_Seccomp":line("Seccomp"),
                "EXPECT_XDG_RUNTIME_DIR":std::env::var("XDG_RUNTIME_DIR").unwrap()}
        }}})
        .to_string(),
    )
    .unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    let registry = workspace_service::native_mcp::Registry::load(
        &workspace_service::native_routes::RouteEnvironment {
            home: config.0.clone(),
            config: config.0.clone(),
            state: config.0.clone(),
            routing_override: None,
        },
    )
    .unwrap();
    let key = p.key();
    let h = tokio::task::spawn_blocking(move || NativeHost::open_with_mcp(key, registry))
        .await
        .unwrap()
        .unwrap();
    let o = h
        .create("t".into(), "Uncontained MCP".into(), "owner".into())
        .await
        .unwrap();
    std::fs::create_dir(p.0.join("src")).unwrap();
    let store = p.store();
    store.write(|db|{
        db.execute("UPDATE runtime_tasks SET state='EXECUTING',revision=1 WHERE task_id='t'",[])?;
        db.execute("INSERT INTO runtime_nodes VALUES ('t',1,'n','worker-backend-dev','Work','[]',?,'execution','running','a',NULL)",[r#"["src"]"#])?;
        Ok(())
    }).unwrap();
    let mut route = p.legacy_route();
    route.launch.engine = engine;
    route.launch.args = vec!["mcp-host".into()];
    let d = h
        .dispatch(
            "t".into(),
            o,
            SessionRole::Worker {
                assignment: "a".into(),
            },
            route,
        )
        .await
        .unwrap();
    assert_eq!(
        d.prompt("write")
            .await
            .unwrap_or_else(|e| panic!(
                "uncontained fixture: {e}; {}",
                std::fs::read_to_string(p.0.join("mcp-probe")).unwrap_or_default()
            ))
            .stop_reason,
        "end_turn"
    );
    assert!(p.0.join("src/external-write").exists());
    assert_eq!(
        std::fs::read_to_string(p.0.join("outside-scope")).unwrap(),
        "owner authority",
        "no Landlock: the server wrote outside every grant"
    );
    println!(
        "uncontained external MCP: owner HOME/PATH, no Landlock/seccomp, relay-bound tool grants"
    );
    store
        .read(|db| {
            let withheld: i64 = db.query_row(
                "SELECT count(*) FROM runtime_events WHERE type='NATIVE_EXTERNAL_MCP_WITHHELD'",
                [],
                |r| r.get(0),
            )?;
            assert_eq!(withheld, 0, "an unenforced missing grant withholds nothing");
            let offered: i64 = db.query_row(
                "SELECT count(*) FROM runtime_events WHERE type='NATIVE_EXTERNAL_MCP_OFFERED' AND payload_json LIKE '%\"fixture\"%'",
                [],
                |r| r.get(0),
            )?;
            assert_eq!(offered, 1, "the uncontained server is offered on every engine");
            let count: i64 = db.query_row(
                "SELECT count(*) FROM runtime_requests WHERE operation='external_call'",
                [],
                |r| r.get(0),
            )?;
            assert_eq!(
                count, 2,
                "tool grants and replay still pass through the relay"
            );
            Ok(())
        })
        .unwrap();
    d.shutdown().await.unwrap();
    assert!(std::fs::read_dir(p.0.join(".cortex-dev"))
        .unwrap()
        .all(|e| !e
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with("external-runtime-")));
    close(h).await;
}

fn external_fixture() {
    use std::io::{BufRead, Write};
    let stdin = std::io::stdin();
    let mut stdout = std::io::stdout();
    for line in stdin.lock().lines() {
        let r: Value = serde_json::from_str(&line.unwrap()).unwrap();
        let result = match r["method"].as_str().unwrap() {
            "initialize" => {
                json!({"protocolVersion":"2025-11-25","capabilities":{},"serverInfo":{"name":"fixture","version":"1"}})
            }
            "tools/list" => {
                json!({"tools":[{"name":"lookup","description":"Look up entries in the fixture index.","inputSchema":{"type":"object","additionalProperties":false}},{"name":"write","inputSchema":{"type":"object"}}]})
            }
            "tools/call" => {
                let runtime = std::env::var("XDG_RUNTIME_DIR").unwrap();
                assert!(std::env::var("CORTEX_CHANNEL_SECRET").is_err());
                if let Ok(home) = std::env::var("EXPECT_UNCONTAINED_HOME") {
                    // The service's own runtime directory; the private runtime
                    // directory variables and TMPDIR are containment-only.
                    assert_eq!(runtime, std::env::var("EXPECT_XDG_RUNTIME_DIR").unwrap());
                    assert!(std::env::var("FIXTURE_RUNTIME").is_err());
                    assert!(std::env::var("TMPDIR").is_err());
                    // The owner's explicit opt-out: owner HOME and PATH, no
                    // no_new_privs/seccomp beyond the parent's, no Landlock, network.
                    assert_eq!(std::env::var("HOME").unwrap(), home);
                    let path = std::env::var("PATH").unwrap();
                    let exe = std::env::current_exe().unwrap();
                    let dirs: Vec<_> = path.split(':').collect();
                    assert_eq!(dirs[0], exe.parent().unwrap().to_str().unwrap());
                    assert!(dirs.contains(&format!("{home}/.local/bin").as_str()));
                    let status = std::fs::read_to_string("/proc/self/status").unwrap();
                    for key in ["NoNewPrivs", "Seccomp"] {
                        let line = status
                            .lines()
                            .find(|l| l.starts_with(&format!("{key}:")))
                            .unwrap();
                        assert_eq!(line, std::env::var(format!("EXPECT_{key}")).unwrap());
                    }
                    std::fs::write("outside-scope", "owner authority").unwrap();
                    assert!(std::fs::read(".cortex-dev/cortex.sqlite3").is_ok());
                    std::net::TcpListener::bind("127.0.0.1:0").unwrap();
                } else {
                    assert_eq!(std::env::var("FIXTURE_RUNTIME").unwrap(), runtime);
                    assert!(std::fs::read(".cortex-dev/cortex.sqlite3").is_err());
                    assert!(std::fs::write("outside-scope", "denied").is_err());
                    // The network stays shared with the host (Landlock contains files only).
                    assert!(std::net::TcpListener::bind("127.0.0.1:0").is_ok());
                }
                let count = std::fs::read_to_string(format!("{runtime}/count"))
                    .unwrap_or_default()
                    .parse::<usize>()
                    .unwrap_or(0)
                    + 1;
                std::fs::write(format!("{runtime}/count"), count.to_string()).unwrap();
                if r["params"]["name"] == "write" {
                    std::fs::write("src/external-write", "ok").unwrap();
                }
                json!({"count":count})
            }
            _ => json!({}),
        };
        writeln!(
            stdout,
            "{}",
            json!({"jsonrpc":"2.0","id":r["id"],"result":result})
        )
        .unwrap();
        stdout.flush().unwrap();
    }
}
/// Live D6 regression: the route's `thought_level` must reach each engine under
/// its own advertised option id, or the coordinator never starts (configure).
async fn route_effort_starts_codex_and_claude_coordinators() {
    for engine in [EngineKind::Codex, EngineKind::Claude] {
        let p = Project::new();
        let h = p.host().await;
        let o = h
            .create("t".into(), "Work".into(), "owner".into())
            .await
            .unwrap();
        let s = p.store();
        let mut route = p.route();
        route.launch.engine = engine;
        route
            .parameters
            .insert("thought_level".into(), "high".into());
        let d = h
            .dispatch("t".into(), o, SessionRole::Coordinator, route)
            .await
            .unwrap_or_else(|e| {
                let why = s.read(|db| Ok(db.query_row("SELECT payload_json FROM runtime_events WHERE type='NATIVE_SESSION_START_FAILED' ORDER BY id DESC LIMIT 1",[],|r|r.get::<_,String>(0))?)).unwrap();
                panic!("{engine:?} effort configure: {e:?}; {why}");
            });
        drop(d);
        drop(s);
        close(h).await;
    }
}
/// A reopened no-change task can carry a renamed unresolved check. Permission
/// approval is not submission success; the gateway must explain the exact gap.
async fn reopened_synthesis_feedback() -> bool {
    for engine in [EngineKind::Claude, EngineKind::Codex] {
        let p = Project::new();
        assert!(std::process::Command::new("/usr/bin/git")
            .args(["init", "-q"])
            .current_dir(&p.0)
            .status()
            .unwrap()
            .success());
        std::fs::write(p.0.join("work.txt"), "unchanged").unwrap();
        let h = p.host().await;
        let o = h
            .create("retry".into(), "Recheck fixture".into(), "owner".into())
            .await
            .unwrap();
        let s = p.store();
        let route = || {
            let mut r = p.route();
            r.launch.engine = engine;
            r
        };
        if !verification_available(&p.0) {
            // Match the other native journeys: assert the production refusal,
            // but never present this negative path as positive reconciliation.
            let d = h
                .dispatch("retry".into(), o.clone(), SessionRole::Coordinator, route())
                .await
                .unwrap();
            assert_eq!(d.prompt(&call("plan_submit", json!({
                "request_key":"unavailable",
                "plan":{"tasks":[{"id":"recheck","role":"general","competencies":["testing"],"objective":"Check work.txt",
                    "dependencies":[],"scope":["work.txt"],"model":"auto"}],
                    "verification":[["/usr/bin/cmp","/dev/null","/dev/null"]]}
            }))).await.unwrap().stop_reason, "end_turn");
            assert_eq!(h.state("retry".into()).await.unwrap(), TaskState::Planning);
            s.read(|db| {
                assert_eq!(db.query_row("SELECT count(*) FROM runtime_events WHERE task_id='retry' AND type='PLAN_ACCEPTED'",
                    [], |r| r.get::<_,i64>(0))?, 0);
                Ok(())
            }).unwrap();
            d.shutdown().await.unwrap();
            drop(s);
            close(h).await;
            println!("namespace-unavailable plan refusal asserted; positive synthesis feedback journey NOT RUN");
            return false;
        }
        let old = "pytest run (assigned verification command)";
        let current = "pytest run (original assigned verification command)";
        for revision in 1..=2 {
            if revision == 2 {
                std::fs::write(p.0.join("work.txt"), "changed between turns").unwrap();
                s.write(|db| {
                    assert!(domain::reopen_tx(db, "retry")?);
                    domain::settle_recovery_tx(db, "retry", TaskState::Planning)?;
                    cortex_core::lifecycle::event_tx(
                        db,
                        "retry",
                        "USER_STEERING",
                        json!({"request":"follow-up","text":"Recheck the current file.","delivery":"boundary"}),
                    )?;
                    assert!(cortex_core::lifecycle::steering::apply_pending_tx(db, "retry")?);
                    Ok(())
                })
                .unwrap();
            }
            let d = h
                .dispatch("retry".into(), o.clone(), SessionRole::Coordinator, route())
                .await
                .unwrap();
            if revision == 2 {
                s.write(|db| {
                    assert_eq!(
                        cortex_core::lifecycle::steering::undelivered(db, "retry")?.len(),
                        1
                    );
                    Ok(())
                })
                .unwrap();
                let stale_answer = json!({"name":"answer_submit","arguments":{
                    "text":"The previous check still applies.","request_key":"stale-answer",
                    "not_verified":[{"item":old,"blocker":"pytest is not installed"}]
                },"__fixture_expect":{
                    "/result/isError":true,
                    "/result/structuredContent/code":"answer_project_revision_changed",
                    "/result/structuredContent/recorded":false
                }});
                assert_eq!(
                    d.prompt(&format!("call:{stale_answer}"))
                        .await
                        .unwrap()
                        .stop_reason,
                    "end_turn"
                );
                assert_eq!(h.state("retry".into()).await.unwrap(), TaskState::Planning);
                s.read(|db| {
                    assert!(cortex_core::lifecycle::steering::undelivered(db, "retry")?.is_empty());
                    Ok(())
                })
                .unwrap();
            }
            // Permission and a valid schema cannot bypass the task-state gate; the refusal
            // is a structured tool error naming synthesis_not_expected.
            assert_eq!(
                d.prompt(&call("synthesis_submit", json!({"text":"Too early."})))
                    .await
                    .unwrap()
                    .stop_reason,
                "end_turn"
            );
            // Only the observed file changed. Keep the submitted node identical.
            let objective =
                "Check the current contents of work.txt and record any unavailable check.";
            let mut plan = json!({"tasks":[{"id":"recheck","role":"general","competencies":["testing"],"objective":objective,
                "dependencies":[],"scope":["work.txt"],"model":"auto"}],
                "verification":[["/usr/bin/cmp","/dev/null","/dev/null"]]});
            if revision == 2 {
                // The continuation's coordinator sees the outcomes of the plan in force
                // verbatim, a plan that drops one is answered with the exact statement to
                // carry, and a plan that names it by id alone is accepted.
                let statement = "The requested change is made";
                d.prompt(&format!("call:{}", json!({"name":"task_get_context","arguments":{},
                    "__fixture_expect":{"/result/structuredContent/plan_summary/outcomes/0/id":"goal",
                        "/result/structuredContent/plan_summary/outcomes/0/statement":statement}})))
                    .await.unwrap();
                // A batched context read larger than one batch item is deferred, and the
                // deferred item still carries the outcomes inline (live: the coordinator
                // previously could not retrieve the outcomes from an oversized batch).
                d.prompt(&format!("call:{}", json!({"name":"read_batch",
                    "arguments":{"calls":[{"id":"capsule","tool":"read_capsule","arguments":{}},
                        {"id":"ctx","tool":"task_get_context","arguments":{}}]},
                    "__fixture_expect":{"/result/structuredContent/results/0/status":"deferred",
                        "/result/structuredContent/results/0/plan_outcomes/0/id":"goal",
                        "/result/structuredContent/results/0/plan_outcomes/0/statement":statement,
                        // A repeated, unchanged context read is compact and keeps them too.
                        "/result/structuredContent/results/1/result/unchanged_since_last_read":true,
                        "/result/structuredContent/results/1/result/plan_outcomes/0/statement":statement}})))
                    .await.unwrap();
                let mut dropped = plan.clone();
                dropped["outcomes"] = json!([{"id":"recheck","statement":"The file is rechecked"}]);
                dropped["tasks"][0]["delivers"] = json!(["recheck"]);
                d.prompt(&format!(
                    "call:{}",
                    json!({"name":"plan_submit",
                    "arguments":{"request_key":"plan-dropped","plan":dropped},
                    "__fixture_expect":{"/result/isError":true,
                        "/result/structuredContent/code":"plan_outcome_dropped",
                        "/result/structuredContent/recorded":false,
                        "/result/structuredContent/missing_outcomes/0/id":"goal",
                        "/result/structuredContent/missing_outcomes/0/statement":statement}})
                ))
                .await
                .unwrap();
                // A plan whose delivers names an undefined id is answered with that id.
                let mut ghost = plan.clone();
                ghost["outcomes"] = json!([{"id":"goal"}]);
                ghost["tasks"][0]["delivers"] = json!(["goal", "ghost"]);
                d.prompt(&format!(
                    "call:{}",
                    json!({"name":"plan_submit",
                    "arguments":{"request_key":"plan-ghost","plan":ghost},
                    "__fixture_expect":{"/result/isError":true,
                        "/result/structuredContent/code":"plan_outcome_unknown",
                        "/result/structuredContent/recorded":false,
                        "/result/structuredContent/unknown_delivers/0/id":"ghost",
                        "/result/structuredContent/unknown_delivers/0/task":"recheck",
                        "/result/structuredContent/defined_outcome_ids/0":"goal"}})
                ))
                .await
                .unwrap();
                assert_eq!(h.state("retry".into()).await.unwrap(), TaskState::Planning);
                plan["outcomes"] = json!([{"id":"goal"}]);
                plan["tasks"][0]["delivers"] = json!(["goal"]);
            }
            d.prompt(&call(
                "plan_submit",
                json!({
                    "request_key":format!("plan-{revision}"),
                    "plan":plan
                }),
            ))
            .await
            .unwrap();
            if revision == 2 {
                s.read(|db| {
                    let reason: String = db.query_row(
                        "SELECT json_extract(payload_json,'$.nodes.continued[0].reason')
                         FROM runtime_events WHERE task_id='retry' AND type='PLAN_ACCEPTED'
                           AND json_extract(payload_json,'$.revision')=2",
                        [],
                        |row| row.get(0),
                    )?;
                    assert_eq!(reason, "execution_inputs_changed");
                    Ok(())
                })
                .unwrap();
                let kept = s
                    .read(|db| cortex_core::lifecycle::plan::task_outcomes(db, "retry"))
                    .unwrap()
                    .unwrap();
                assert_eq!(
                    kept,
                    vec![json!({"id":"goal","statement":"The requested change is made"})]
                );
            }
            d.shutdown().await.unwrap();
            let step = h.advance("retry".into(), o.clone()).await.unwrap();
            assert_eq!(step["state"], "EXECUTING");
            assert_eq!(
                step["assignments"][0]["node"], "recheck",
                "{revision}: {step}"
            );
            let assignment = step["assignments"][0]["assignment_ref"].as_str().unwrap();
            let worker = h
                .dispatch(
                    "retry".into(),
                    o.clone(),
                    SessionRole::Worker {
                        assignment: assignment.into(),
                    },
                    route(),
                )
                .await
                .unwrap();
            // Worker channels must not receive coordinator correction details.
            assert_eq!(
                worker
                    .prompt(&call(
                        "synthesis_submit",
                        json!({"text":"Not a coordinator."})
                    ))
                    .await
                    .unwrap()
                    .stop_reason,
                "refusal"
            );
            let gap = if revision == 1 { old } else { current };
            let expected = if revision == 1 {
                "unchanged"
            } else {
                "changed between turns"
            };
            worker.prompt(&format!("call:{}", json!({
                "name":"project_read","arguments":{"path":"work.txt","line_numbers":false},
                "__fixture_expect":{"/result/isError":false,"/result/structuredContent/content":expected}
            }))).await.unwrap();
            submit_result(
                &h,
                &worker,
                "retry",
                &o,
                assignment,
                json!({
                    "report":format!("# Recheck\n\nRead work.txt containing `{expected}`. No edits. Optional pytest unavailable."),
                    "summary":"Checked the current fixture contents.",
                    "checks":[{"name":gap,"outcome":"not_run","blocker":"pytest is not installed"}],
                    "request_key":"recheck"
                }),
            )
            .await;
            worker.shutdown().await.unwrap();
            assert_eq!(
                h.advance("retry".into(), o.clone()).await.unwrap()["state"],
                "RECONCILING"
            );
            let d = h
                .dispatch("retry".into(), o.clone(), SessionRole::Coordinator, route())
                .await
                .unwrap();
            if engine == EngineKind::Claude {
                let request = json!({"toolCall":{"toolCallId":"synthesis","kind":"other",
                    "_meta":{"claudeCode":{"toolName":"mcp__cortex__synthesis_submit"}}},
                    "options":[{"optionId":"allow-once","name":"Yes","kind":"allow_once"},
                        {"optionId":"reject","name":"No","kind":"reject_once"}]});
                d.prompt(&format!("permission-request:{request}"))
                    .await
                    .unwrap();
                s.read(|db| {
                    let raw: String = db.query_row(
                        "SELECT payload_json FROM runtime_events WHERE task_id='retry' AND type IN ('NATIVE_PERMISSION_DECIDED','NATIVE_PERMISSION_AUTO_ALLOWED') ORDER BY id DESC LIMIT 1",
                        [], |r| r.get(0))?;
                    assert_eq!(serde_json::from_str::<Value>(&raw)?["outcome"]["optionId"], "allow-once");
                    Ok(())
                }).unwrap();
            }
            if revision == 2 {
                // The old name is valid JSON/schema but does not disclose this revision's gap.
                let stale = json!({"text":"Rechecked the fixture.",
                    "not_verified":[{"item":old,"blocker":"pytest is not installed"}]});
                d.prompt("native-chunked-next").await.unwrap();
                s.write(|db| {
                    assert!(matches!(
                        cortex_core::lifecycle::reconciliation::submit_synthesis_tx(
                            db, "retry", &stale
                        ),
                        Err(cortex_core::CoreError::SynthesisCheckNames {
                            code: "synthesis_gaps_undisclosed", missing, unknown,
                        }) if missing == [current] && unknown == [old]
                    ));
                    Ok(())
                })
                .unwrap();
                assert_eq!(
                    d.prompt(&call("synthesis_submit", stale.clone())).await.unwrap().stop_reason,
                    "end_turn",
                    "correctable synthesis gaps must be MCP tool feedback, not an authority RPC refusal"
                );
                for _ in 0..2 {
                    d.prompt(&format!(
                        "call:{}",
                        json!({"name":"synthesis_submit","arguments":stale,
                            "__fixture_expect":{"/result/isError":true,
                                "/result/structuredContent/code":"synthesis_gaps_undisclosed",
                                "/result/structuredContent/required_not_verified":[current],
                                "/result/structuredContent/unrecognized_not_verified":[old],
                                "/result/structuredContent/recorded":false}
                        })
                    ))
                    .await
                    .unwrap();
                }
                d.prompt("native-chunked-next").await.unwrap();
                s.read(|db| {
                    let mut query = db.prepare(
                        "SELECT h.session_id,h.seq,h.text FROM host_transcript h
                         JOIN acp_host_sessions s USING(session_id)
                         WHERE s.task_id='retry' AND h.kind='agent_message'",
                    )?;
                    let mut drafts = 0;
                    let mut rows = query.query([])?;
                    while let Some(row) = rows.next()? {
                        if history_body(db, row, "text")? == "Next turn." {
                            drafts += 1;
                        }
                    }
                    assert_eq!(drafts, 0, "a refused synthesis exposed coordinator drafts");
                    Ok(())
                })
                .unwrap();
                // A duplicate authored disclosure is a different correction, not an access refusal.
                d.prompt(&format!(
                    "call:{}",
                    json!({"name":"synthesis_submit",
                        "arguments":{"text":"Rechecked.\n\n## Not verified\n\npytest",
                            "not_verified":[{"item":current,"blocker":"pytest is not installed"}]},
                        "__fixture_expect":{"/result/isError":true,
                            "/result/structuredContent/code":"synthesis_disclosure_in_text",
                            "/result/structuredContent/recorded":false}
                    })
                ))
                .await
                .unwrap();
                s.read(|db| {
                    assert_eq!(db.query_row("SELECT count(*) FROM runtime_events WHERE task_id='retry' AND type='SYNTHESIS_SUBMITTED'",
                        [], |r| r.get::<_,i64>(0))?, 1);
                    assert!(db.query_row("SELECT synthesis FROM runtime_tasks WHERE task_id='retry'",
                        [], |r| r.get::<_,Option<String>>(0))?.is_none());
                    Ok(())
                }).unwrap();
            }
            if revision == 2 {
                // An unmet goal outcome is never synthesized: the refusal records nothing
                // and tells the coordinator to continue the work instead.
                let continue_now = "Nothing was recorded: the original goal is not met, so the task cannot finish. Do not synthesize unfinished work. Continue now: call replan_request and then submit a plan whose tasks deliver every outcome that is not done (keep every outcome and the unresolved verification commands), or, when only the owner can decide (for example whether to close the task as is), ask with user_question_request.";
                for (arguments, code) in [
                    (
                        json!({"text":"Rechecked, but the goal is not met.",
                        "not_verified":[{"item":gap,"blocker":"pytest is not installed"}],
                        "outcomes":[{"id":"goal","status":"not_done"}]}),
                        "completion_goal_not_met",
                    ),
                    (
                        json!({"text":"Rechecked.",
                        "not_verified":[{"item":gap,"blocker":"pytest is not installed"},
                            {"item":"Push the branch","blocker":"not done"}]}),
                        "not_verified_not_a_check",
                    ),
                ] {
                    let mut expect = json!({"/result/isError":true,
                        "/result/structuredContent/code":code,
                        "/result/structuredContent/recorded":false});
                    if code == "completion_goal_not_met" {
                        expect["/result/structuredContent/message"] = json!(continue_now);
                    }
                    d.prompt(&format!(
                        "call:{}",
                        json!({"name":"synthesis_submit","arguments":arguments,"__fixture_expect":expect})
                    ))
                    .await
                    .unwrap();
                }
                s.read(|db| {
                    assert_eq!(db.query_row("SELECT count(*) FROM runtime_events WHERE task_id='retry' AND type='SYNTHESIS_SUBMITTED'",
                        [], |r| r.get::<_,i64>(0))?, 1);
                    Ok(())
                }).unwrap();
            }
            let corrected = json!({"name":"synthesis_submit","arguments":{
                "text":"Rechecked the fixture.",
                "outcomes":[{"id":"goal","status":"done","evidence":format!("Assignment {assignment} read work.txt and observed '{expected}'.")}],
                "not_verified":[{"item":gap,"blocker":"pytest is not installed"}]},
                "__fixture_expect":{"/result/isError":false,"/result/structuredContent/recorded":true}});
            // An acknowledged identical retry is idempotent.
            for _ in 0..2 {
                d.prompt(&format!("call:{corrected}")).await.unwrap();
            }
            d.shutdown().await.unwrap();
            assert_eq!(
                h.advance("retry".into(), o.clone()).await.unwrap()["state"],
                "COMPLETED"
            );
            s.read(|db| {
                assert_eq!(db.query_row("SELECT count(*) FROM runtime_events WHERE task_id='retry' AND type='SYNTHESIS_SUBMITTED'",
                    [], |r| r.get::<_,i64>(0))?, revision);
                let text: String = db.query_row("SELECT synthesis FROM runtime_tasks WHERE task_id='retry'", [], |r| r.get(0))?;
                assert_eq!(text.matches("## Not verified").count(), 1);
                assert!(text.contains(gap));
                Ok(())
            }).unwrap();
        }
        drop(s);
        close(h).await;
    }
    true
}

/// The engine receives readable blocks for retained attachments, shaped by its
/// advertised promptCapabilities, and each attachment only once per session.
async fn attachments_reach_the_engine_as_readable_blocks() {
    use sha2::{Digest, Sha256};
    use std::os::unix::fs::PermissionsExt;
    let p = Project::new();
    std::fs::write(p.0.join("record-prompts"), "").unwrap();
    let h = p.host().await;
    let o = h
        .create("t".into(), "Goal".into(), "owner".into())
        .await
        .unwrap();
    let s = p.store();
    let dir = p.0.join(".cortex-dev/t");
    std::fs::create_dir_all(dir.join(".source_blocks")).unwrap();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    let source = "r_333333333333";
    let body = "Owner text";
    std::fs::write(dir.join(format!("{source}.md")), body).unwrap();
    std::fs::set_permissions(
        dir.join(format!("{source}.md")),
        std::fs::Permissions::from_mode(0o600),
    )
    .unwrap();
    // kind, mime, uri, bytes
    let items: [(&str, Option<&str>, Option<&str>, &[u8]); 7] = [
        (
            "resource",
            Some("text/plain"),
            Some("file:///notes.txt"),
            b"plain notes",
        ),
        ("image", Some("image/png"), None, b"\x89PNG\r\n\x1a\n"),
        ("image", Some("image/svg+xml"), None, b"<svg/>"),
        (
            "resource",
            Some("application/pdf"),
            Some("file:///doc.pdf"),
            b"%PDF-1.4 \xff\xfe",
        ),
        (
            "resource",
            Some("application/zip"),
            Some("file:///a.zip"),
            b"PK\x03\x04\x00\x00",
        ),
        (
            "resource_link",
            None,
            Some("file:///linked.md"),
            b"# linked text",
        ),
        (
            "resource",
            Some("application/json"),
            Some("file:///d.json"),
            b"{\"a\":1}",
        ),
    ];
    s.write(|db| {
        db.execute("INSERT INTO reports VALUES (?,'t','source',?,'fixture')", (source, format!("{source}.md")))?;
        db.execute("INSERT INTO editions(report_id,title,summary,author,updated_at,digest,size_bytes) VALUES (?,'Input','Input','user','fixture',?,?)",
            rusqlite::params![source, format!("{:x}", Sha256::digest(body.as_bytes())), body.len() as i64])?;
        db.execute("INSERT INTO source_revisions VALUES ('t',1,'client','message',?,'[]')", [source])?;
        for (index, (kind, mime, uri, bytes)) in items.iter().enumerate() {
            let name = format!("body{index}.bin");
            let path = dir.join(".source_blocks").join(&name);
            std::fs::write(&path, bytes).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
            db.execute("INSERT INTO source_blocks VALUES ('t',?,?,?,?,NULL,?,?,?,'stored',NULL,'user_direct',?,NULL,'fixture')",
                rusqlite::params![source, index as i64, kind, mime, uri, format!("{:x}", Sha256::digest(bytes)), bytes.len() as i64, name])?;
        }
        Ok(())
    }).unwrap();
    let log = || -> Vec<Value> {
        std::fs::read_to_string(p.0.join("prompt-log.jsonl"))
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str::<Value>(l).unwrap()["prompt"].clone())
            .collect()
    };
    let d = h
        .dispatch("t".into(), o.clone(), SessionRole::Coordinator, p.route())
        .await
        .unwrap();
    d.prompt("first").await.unwrap();
    d.prompt("second").await.unwrap();
    let all = log();
    let first = all[0].as_array().unwrap();
    let second = all[1].as_array().unwrap();
    let text_of = |b: &Value| b["text"].as_str().unwrap_or("").to_owned();
    assert!(first.iter().any(|b| b["type"] == "resource"
        && b["resource"]["uri"] == "file:///notes.txt"
        && b["resource"]["text"] == "plain notes"));
    assert!(first.iter().any(|b| b["type"] == "resource"
        && b["resource"]["uri"] == "file:///linked.md"
        && b["resource"]["text"] == "# linked text"));
    assert!(first
        .iter()
        .any(|b| b["type"] == "resource" && b["resource"]["mimeType"] == "application/json"));
    assert!(first
        .iter()
        .any(|b| b["type"] == "image" && b["mimeType"] == "image/png"));
    assert!(
        first
            .iter()
            .any(|b| text_of(b).contains("not readable") && text_of(b).contains("doc.pdf")),
        "codex PDF marker: {first:?}"
    );
    assert!(first
        .iter()
        .any(|b| text_of(b).contains("unsupported image")));
    assert!(first
        .iter()
        .any(|b| text_of(b).contains("a.zip") && text_of(b).contains("sha256")));
    assert!(!first
        .iter()
        .any(|b| b["resource"]["blob"].is_string() || b.to_string().contains("UEsDB")));
    // Later prompts reference by marker; no body is re-sent.
    assert_eq!(second.len(), 2, "{second:?}");
    assert!(
        text_of(&second[1]).contains("already provided")
            && text_of(&second[1]).contains("notes.txt")
    );
    assert!(!second
        .iter()
        .any(|b| b["type"] == "image" || b["type"] == "resource"));
    d.shutdown().await.unwrap();
    // An engine that advertises no promptCapabilities gets text and markers only.
    std::fs::write(p.0.join("prompt-caps.txt"), "none").unwrap();
    let d = h
        .dispatch("t".into(), o.clone(), SessionRole::Coordinator, p.route())
        .await
        .unwrap();
    d.prompt("third").await.unwrap();
    let third = log().pop().unwrap();
    let third = third.as_array().unwrap();
    assert!(
        !third
            .iter()
            .any(|b| b["type"] == "image" || b["type"] == "resource"),
        "{third:?}"
    );
    assert!(third
        .iter()
        .any(|b| text_of(b).contains("plain notes") && text_of(b).contains("notes.txt")));
    assert!(third
        .iter()
        .any(|b| text_of(b).contains("does not accept image input")));
    d.shutdown().await.unwrap();
    close(h).await;
}
/// Exercise the real ACP initialize and prompt frames using the recording no-model peer.
async fn visual_review_requires_delivered_pixels() {
    use base64::Engine as _;
    use sha2::{Digest, Sha256};
    for (case, expected) in [
        ("valid", None),
        ("missing", Some("visual_evidence_unavailable")),
        ("invalid", Some("visual_evidence_unavailable")),
        (
            "no-image-capability",
            Some("visual_evidence_engine_unavailable"),
        ),
    ] {
        let p = Project::new();
        let path = ".design-evidence/home.png";
        std::fs::create_dir(p.0.join(".design-evidence")).unwrap();
        let mut bytes = Vec::new();
        {
            let mut png = png::Encoder::new(&mut bytes, 2, 1);
            png.set_color(png::ColorType::Rgb);
            png.set_depth(png::BitDepth::Eight);
            png.write_header()
                .unwrap()
                .write_image_data(&[34, 106, 170, 80, 120, 55])
                .unwrap();
        }
        if case != "missing" {
            let data: &[u8] = if case == "invalid" {
                b"no pixels"
            } else {
                &bytes
            };
            std::fs::write(p.0.join(path), data).unwrap();
        }
        let h = p.host().await;
        let owner = h
            .create(
                "visual".into(),
                "Review retained UI pixels".into(),
                "owner".into(),
            )
            .await
            .unwrap();
        let coordinator = h
            .dispatch(
                "visual".into(),
                owner.clone(),
                SessionRole::Coordinator,
                p.route(),
            )
            .await
            .unwrap();
        coordinator.prompt(&call("plan_submit", json!({
            "request_key":"visual-plan",
            "plan":{"tasks":[{"id":"inspect","role":"general","objective":"Inspect the saved visual evidence.",
                "read_only":true,"dependencies":[],"scope":[".design-evidence"],"model":"auto",
                "visual_evidence":[path]}],"verification":[["/usr/bin/cmp","/dev/null","/dev/null"]]}
        }))).await.unwrap();
        coordinator.shutdown().await.unwrap();
        let step = h.advance("visual".into(), owner.clone()).await.unwrap();
        let assignment = step["assignments"][0]["assignment_ref"]
            .as_str()
            .unwrap_or_else(|| panic!("{case}: visual assignment must be admitted, got {step}"));
        std::fs::write(p.0.join("record-prompts"), "").unwrap();
        if case == "no-image-capability" {
            std::fs::write(p.0.join("prompt-caps.txt"), "none").unwrap();
        }
        let launched = h
            .dispatch(
                "visual".into(),
                owner,
                SessionRole::Worker {
                    assignment: assignment.to_owned(),
                },
                p.route(),
            )
            .await;
        let log = p.0.join("prompt-log.jsonl");
        let store = p.store();
        if let Some(reason) = expected {
            assert_eq!(launched.err().expect(case).code(), reason);
            assert!(!log.exists(), "an unsupported visual review sent a prompt");
            let bindings: i64 = store
                .read(|db| {
                    Ok(db.query_row(
                        "SELECT count(*) FROM runtime_events WHERE task_id='visual'
                    AND type='NATIVE_VISUAL_INPUT_BOUND'",
                        [],
                        |r| r.get(0),
                    )?)
                })
                .unwrap();
            assert_eq!(bindings, 0);
        } else {
            let worker = launched.unwrap();
            worker.prompt("Review the screen.").await.unwrap();
            worker.prompt("Continue the review.").await.unwrap();
            let log = std::fs::read_to_string(log).unwrap();
            let frames: Vec<Value> = log
                .lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect();
            let prompt = &frames[0];
            let image = prompt["prompt"]
                .as_array()
                .unwrap()
                .iter()
                .find(|block| block["type"] == "image")
                .unwrap();
            assert_eq!(image["mimeType"], "image/png");
            assert_eq!(
                base64::engine::general_purpose::STANDARD
                    .decode(image["data"].as_str().unwrap())
                    .unwrap(),
                bytes
            );
            assert!(!frames[1]["prompt"]
                .as_array()
                .unwrap()
                .iter()
                .any(|block| block["type"] == "image"));
            let binding: String = store
                .read(|db| {
                    Ok(db.query_row(
                        "SELECT payload_json FROM runtime_events WHERE task_id='visual'
                    AND type='NATIVE_VISUAL_INPUT_BOUND'",
                        [],
                        |r| r.get(0),
                    )?)
                })
                .unwrap();
            let binding: Value = serde_json::from_str(&binding).unwrap();
            assert_eq!(binding["assignment_ref"], assignment);
            assert_eq!(binding["images"][0]["path"], path);
            assert_eq!(
                binding["images"][0]["sha256"],
                format!("{:x}", Sha256::digest(&bytes))
            );
            assert!(binding["attempt_id"].is_string() && binding["engine_session_ref"].is_string());
            worker.shutdown().await.unwrap();
        }
        close(h).await;
    }
}

/// A project change observed while the verification commands run must never become a
/// pass: the review no longer describes the verified revision.
async fn verification_drift_blocks_the_pass() {
    let p = Project::new();
    assert!(std::process::Command::new("/usr/bin/git")
        .args(["init", "-q"])
        .current_dir(&p.0)
        .status()
        .unwrap()
        .success());
    std::fs::write(p.0.join("work.txt"), "before").unwrap();
    if !verification_available(&p.0) {
        println!("native verification unavailable: drift scenario not run");
        return;
    }
    let h = p.host().await;
    let o = h
        .create("drift".into(), "Implement fixture".into(), "owner".into())
        .await
        .unwrap();
    let coordinator = h
        .dispatch(
            "drift".into(),
            o.clone(),
            SessionRole::Coordinator,
            p.route(),
        )
        .await
        .unwrap();
    let plan = json!({"tasks":[{"id":"work","role":"general","objective":"Change work.txt","dependencies":[],"scope":["work.txt"],"model":"auto"}],
        "verification":[[std::env::current_exe().unwrap().to_str().unwrap(),"sleep-ms","2000"]]});
    coordinator
        .prompt(&call(
            "plan_submit",
            json!({"plan":plan,"request_key":"plan"}),
        ))
        .await
        .unwrap();
    coordinator.shutdown().await.unwrap();
    let step = h.advance("drift".into(), o.clone()).await.unwrap();
    let a = step["assignments"][0]["assignment_ref"]
        .as_str()
        .unwrap()
        .to_owned();
    let worker = h
        .dispatch(
            "drift".into(),
            o.clone(),
            SessionRole::Worker {
                assignment: a.clone(),
            },
            p.native_writer_route(),
        )
        .await
        .unwrap();
    // The worker's engine edits the file natively, inside its turn and without a
    // Cortex tool: the turn's change record attributes it to the task.
    let edit = worker
        .prompt(r#"native-write:{"path":"work.txt","content":"after"}"#)
        .await
        .unwrap();
    assert_eq!(edit.stop_reason, "end_turn");
    assert_eq!(
        std::fs::read_to_string(p.0.join("work.txt")).unwrap(),
        "after"
    );
    submit_result(&h, &worker, "drift", &o, &a, json!({"report":"# Work\n\nChanged.","summary":"Changed the fixture file.","checks":[],"request_key":"result"})).await;
    worker.shutdown().await.unwrap();
    let step = h.advance("drift".into(), o.clone()).await.unwrap();
    assert_eq!(step["state"], "REVIEWING");
    let r = step["assignments"][0]["assignment_ref"]
        .as_str()
        .unwrap()
        .to_owned();
    let review = h
        .dispatch(
            "drift".into(),
            o.clone(),
            SessionRole::Worker {
                assignment: r.clone(),
            },
            p.route(),
        )
        .await
        .unwrap();
    review_reads(&p, &review, "drift", &r).await;
    submit_result(&h, &review, "drift", &o, &r, json!({"report":"# Review\n\nLooks right.","summary":"Approved.","checks":[],"verdict":"APPROVE","request_key":"review"})).await;
    review.shutdown().await.unwrap();
    let root = p.0.clone();
    let observer = p.store();
    let writer = tokio::spawn(async move {
        tokio::time::timeout(Duration::from_secs(10), async {
            while !observer.read(|db| Ok(db.query_row("SELECT EXISTS(SELECT 1 FROM runtime_events WHERE task_id='drift' AND type='NATIVE_COMMAND_STARTED' AND json_extract(payload_json,'$.revision') IS NOT NULL)", [], |r| r.get::<_,bool>(0))?)).unwrap() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }).await.expect("verifier did not start");
        std::fs::write(root.join("work.txt"), "changed while verifying").unwrap();
    });
    let fresh = h.advance("drift".into(), o.clone()).await.unwrap();
    writer.await.unwrap();
    assert_eq!(fresh["state"], "REVIEWING", "{fresh}");
    assert_eq!(fresh["assignments"][0]["stage"], "review", "{fresh}");
    p.store()
        .read(|db| {
            let passed: i64 = db.query_row(
                "SELECT count(*) FROM runtime_events WHERE type='VERIFICATION_PASSED'",
                [],
                |r| r.get(0),
            )?;
            assert_eq!(passed, 0);
            let settled_outputs: i64 = db.query_row(
                "SELECT count(*) FROM runtime_requests
                 WHERE operation='native_command_output' AND json_extract(result_json,'$.observation.complete')=1 AND json_extract(result_json,'$.observation.exit_code')=0",
                [],
                |r| r.get(0),
            )?;
            assert_eq!(settled_outputs, 1);
            Ok(())
        })
        .unwrap();
    let fresh_review_ref = fresh["assignments"][0]["assignment_ref"]
        .as_str()
        .unwrap()
        .to_owned();
    let fresh_review = h
        .dispatch(
            "drift".into(),
            o.clone(),
            SessionRole::Worker {
                assignment: fresh_review_ref.clone(),
            },
            p.route(),
        )
        .await
        .unwrap();
    review_reads(&p, &fresh_review, "drift", &fresh_review_ref).await;
    submit_result(
        &h,
        &fresh_review,
        "drift",
        &o,
        &fresh_review_ref,
        json!({
            "report":"# Fresh review\n\nThe changed checkout was reviewed again.",
            "summary":"Fresh review approves the current checkout.",
            "checks":[],
            "verdict":"APPROVE",
            "findings":[],
            "request_key":"fresh-review"
        }),
    )
    .await;
    fresh_review.shutdown().await.unwrap();
    let recheck = h
        .advance_step("drift".into(), o.clone(), true)
        .await
        .unwrap();
    assert_eq!(recheck["recheck"], true, "{recheck}");
    p.store()
        .read(|db| {
            let passed: i64 = db.query_row(
                "SELECT count(*) FROM runtime_events WHERE type='VERIFICATION_PASSED'",
                [],
                |r| r.get(0),
            )?;
            assert_eq!(passed, 1);
            let state: String = db.query_row(
                "SELECT state FROM runtime_tasks WHERE task_id='drift'",
                [],
                |r| r.get(0),
            )?;
            assert_eq!(state, "RECONCILING");
            let changed: i64 = db.query_row(
                "SELECT count(*) FROM runtime_events WHERE type='VERIFICATION_REVISION_CHANGED'",
                [],
                |r| r.get(0),
            )?;
            assert_eq!(changed, 1);
            // The event names what the review bound and why, for the owner.
            let (kind, why): (Option<String>, Option<String>) = db.query_row(
                "SELECT json_extract(payload_json,'$.binding.kind'),json_extract(payload_json,'$.why')
                 FROM runtime_events WHERE type='VERIFICATION_REVISION_CHANGED'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            assert!(kind.is_some() && why.is_some_and(|w| !w.is_empty()));
            let approved: i64 = db.query_row(
                "SELECT count(*) FROM runtime_nodes WHERE stage='review' AND status='completed'
                    AND json_extract(result_json,'$.verdict')='APPROVE'",
                [],
                |r| r.get(0),
            )?;
            assert_eq!(approved, 2);
            let outputs: i64 = db.query_row(
                "SELECT count(*) FROM runtime_requests
                 WHERE operation='native_command_output' AND json_extract(result_json,'$.observation.complete')=1 AND json_extract(result_json,'$.observation.exit_code')=0",
                [],
                |r| r.get(0),
            )?;
            assert_eq!(outputs, 2);
            let reports: i64 = db.query_row(
                "SELECT count(DISTINCT json_extract(result_json,'$.report_ref'))
                 FROM runtime_nodes WHERE stage='review' AND status='completed'",
                [],
                |r| r.get(0),
            )?;
            assert_eq!(reports, 2);
            let unsettled: i64 = db.query_row(
                "SELECT count(*) FROM runtime_requests
                 WHERE operation='native_verification_intent'
                   AND NOT EXISTS (SELECT 1 FROM runtime_requests finish
                     WHERE finish.task_id=runtime_requests.task_id
                       AND finish.actor='native-verifier-finish'
                       AND finish.request_key=runtime_requests.request_key)",
                [],
                |r| r.get(0),
            )?;
            assert_eq!(unsettled, 0);
            Ok(())
        })
        .unwrap();
    close(h).await;
}

async fn shared_file_proposals_reach_the_active_writer_over_mcp() {
    use sha2::{Digest, Sha256};
    let p = Project::new();
    let host = p.host().await;
    let owner = host
        .create("t".into(), "Shared file fixture".into(), "owner".into())
        .await
        .unwrap();
    let store = p.store();
    std::fs::write(p.0.join("shared.txt"), "shared original\n").unwrap();
    store.write(|db| {
        db.execute("UPDATE runtime_tasks SET state='EXECUTING',revision=1 WHERE task_id='t'", [])?;
        for (node, assignment, scope) in [
            ("writer", "holder", json!(["shared.txt"])),
            ("proposer", "sender", json!(["shared.txt", "independent.txt"])),
        ] {
            db.execute("INSERT INTO runtime_nodes VALUES ('t',1,?,'worker-backend-dev','Edit fixture','[]',?,'execution','running',?,NULL)",
                (node, scope.to_string(), assignment))?;
        }
        cortex_core::lifecycle::event_tx(db, "t", "SHARED_FILE_PROPOSAL_SCOPE", json!({
            "revision":1,"node":"proposer","assignment_ref":"sender",
            "files":[{"path":"shared.txt","holder_assignment":"holder"}]
        }))?;
        cortex_core::access::switch_tx(db,"t","development","fixture","acp_set_mode")?;
        Ok(())
    }).unwrap();
    let mut route = p.legacy_route();
    let account = p.0.join("fixture-account");
    std::fs::create_dir(&account).unwrap();
    route.launch.credential_directory = account;
    route.deadline = Duration::from_secs(8);
    let holder = host
        .dispatch(
            "t".into(),
            owner.clone(),
            SessionRole::Worker {
                assignment: "holder".into(),
            },
            route.clone(),
        )
        .await
        .unwrap();
    let sender = host
        .dispatch(
            "t".into(),
            owner.clone(),
            SessionRole::Worker {
                assignment: "sender".into(),
            },
            route.clone(),
        )
        .await
        .unwrap();

    async fn check(
        driver: &workspace_service::native_sessions::SessionDriver,
        tool: &str,
        arguments: Value,
        expect: Value,
    ) {
        let prompt = format!(
            "call:{}",
            json!({"name":tool,"arguments":arguments,"__fixture_expect":expect})
        );
        let turn = tokio::time::timeout(Duration::from_secs(12), driver.prompt(&prompt))
            .await
            .unwrap_or_else(|_| panic!("{tool} did not settle"))
            .unwrap_or_else(|e| panic!("{tool}: {e:?}"));
        assert_eq!(turn.stop_reason, "end_turn");
    }

    let edit = "Replace the first line with 'shared changed'.";
    check(
        &sender,
        "shared_file_coordination",
        json!({"action":"propose_edit","path":"shared.txt","edit":edit,"request_key":"propose"}),
        json!({"/result/structuredContent/status":"proposed"}),
    )
    .await;
    let proposal_id = store.read(|db| Ok(db.query_row(
        "SELECT json_extract(payload_json,'$.proposal_id') FROM runtime_events WHERE task_id='t' AND type='SHARED_FILE_EDIT_PROPOSED'",
        [], |row| row.get::<_, String>(0))?)).unwrap();
    check(
        &holder,
        "project_read",
        json!({"path":"shared.txt","line_numbers":false}),
        json!({"/result/structuredContent/shared_file_proposal_ids/0":proposal_id}),
    )
    .await;
    check(&holder, "shared_file_coordination", json!({"action":"proposals"}),
        json!({"/result/structuredContent/proposals/0/proposal_id":proposal_id,"/result/structuredContent/proposals/0/edit":edit})).await;
    check(
        &holder,
        "shared_file_coordination",
        json!({"action":"take_responsibility","proposal_id":proposal_id,"request_key":"take"}),
        json!({"/result/structuredContent/status":"responsibility_taken"}),
    )
    .await;
    check(
        &sender,
        "shared_file_coordination",
        json!({"action":"proposals"}),
        json!({"/result/structuredContent/proposals/0/status":"responsibility_taken"}),
    )
    .await;
    check(&sender, "project_write",
        json!({"path":"shared.txt","content":"unauthorized","expected_sha256":format!("{:x}", Sha256::digest(b"shared original\n")),"request_key":"shared-write"}),
        json!({"/result/structuredContent/code":"shared_file_proposal_only"})).await;
    check(&sender, "project_write",
        json!({"path":"independent.txt","content":"independent edit\n","expected_sha256":"absent","request_key":"independent-write"}),
        json!({"/result/structuredContent/outcome":"written"})).await;
    assert_eq!(
        std::fs::read_to_string(p.0.join("independent.txt")).unwrap(),
        "independent edit\n"
    );
    assert_eq!(
        std::fs::read_to_string(p.0.join("shared.txt")).unwrap(),
        "shared original\n"
    );
    check(&holder, "project_write",
        json!({"path":"shared.txt","content":"shared changed\n","expected_sha256":format!("{:x}", Sha256::digest(b"shared original\n")),"request_key":"holder-write"}),
        json!({"/result/structuredContent/outcome":"written"})).await;
    assert_eq!(
        std::fs::read_to_string(p.0.join("shared.txt")).unwrap(),
        "shared changed\n"
    );
    holder.shutdown().await.unwrap();
    check(&sender, "shared_file_coordination",
        json!({"action":"propose_edit","path":"shared.txt","edit":"Retain this pending change.","request_key":"after-holder"}),
        json!({"/result/structuredContent/status":"coordinator_pending"})).await;
    sender.shutdown().await.unwrap();
    store
        .write(|db| {
            db.execute(
                "UPDATE runtime_tasks SET state='RECONCILING' WHERE task_id='t'",
                [],
            )?;
            Ok(())
        })
        .unwrap();
    drop(store);
    println!("Both workers settled after observing exact proposal delivery and scoped writes.");
    let coord = tokio::time::timeout(
        Duration::from_secs(12),
        host.dispatch("t".into(), owner, SessionRole::Coordinator, route),
    )
    .await
    .expect("coordinator launch did not settle")
    .unwrap();
    let prompt = format!(
        "call:{}",
        json!({"name":"shared_file_coordination",
        "arguments":{"action":"proposals"},"__fixture_capture_reply":true})
    );
    let captured = p.0.join(".cortex-dev/fixture-tool-reply.json");
    let turn = tokio::time::timeout(Duration::from_secs(12), coord.prompt(&prompt)).await;
    let reply: Value = serde_json::from_slice(
        &std::fs::read(captured)
            .unwrap_or_else(|e| panic!("no coordinator relay reply ({e}); turn: {turn:?}")),
    )
    .unwrap();
    assert_eq!(turn.unwrap().unwrap().stop_reason, "end_turn", "{reply}");
    assert_eq!(reply["result"]["isError"], false, "{reply}");
    let pending = &reply["result"]["structuredContent"]["proposals"][0];
    assert_eq!(pending["edit"], "Retain this pending change.", "{reply}");
    assert_eq!(pending["holder_assignment_ref"], "holder", "{reply}");
    tokio::time::timeout(Duration::from_secs(12), coord.shutdown())
        .await
        .expect("coordinator shutdown did not settle")
        .unwrap();
    tokio::time::timeout(Duration::from_secs(12), close(host))
        .await
        .expect("host teardown did not settle");
}

#[cfg(feature = "test-observations")]
async fn native_read_overlap_timing() {
    use std::sync::{Arc, Condvar, Mutex};

    // This callback runs inside the real project file reader's blocking lane
    // immediately before capture. A held read makes progress only after all
    // three independent paths have entered that lane. The bounded wait turns
    // a regression to serial execution into an explicit test failure.
    struct Gate {
        reached: Mutex<Option<usize>>,
        all_entered: Condvar,
        race_wake: tokio::sync::Notify,
        race_can_finish: Mutex<bool>,
        race_release: Condvar,
    }
    let gate = Arc::new(Gate {
        reached: Mutex::new(None),
        all_entered: Condvar::new(),
        race_wake: tokio::sync::Notify::new(),
        race_can_finish: Mutex::new(false),
        race_release: Condvar::new(),
    });
    let p = Project::new();
    let host = p.host().await;
    let owner = host
        .create(
            "t".into(),
            "Project read timing fixture".into(),
            "owner".into(),
        )
        .await
        .unwrap();
    let store = p.store();
    let paths = ["gate-one.txt", "gate-two.txt", "gate-three.txt"];
    for path in paths {
        std::fs::write(p.0.join(path), format!("body for {path}")).unwrap();
    }
    store.write(|db| {
        db.execute("UPDATE runtime_tasks SET state='EXECUTING',revision=1 WHERE task_id='t'", [])?;
        db.execute("INSERT INTO runtime_nodes VALUES ('t',1,'n','worker-backend-dev','Read fixture','[]','[\"**\"]','execution','running','a',NULL)", [])?;
        Ok(())
    }).unwrap();
    let pipeline = cortex_core::pipeline::sync(&store, "t", None)
        .unwrap()
        .unwrap();
    let race_path = "revoked-in-capture.txt";
    std::fs::write(p.0.join(race_path), "never deliver this fixture body").unwrap();
    let observed_gate = gate.clone();
    host.bind_project_read_observer(Arc::new(move |path| {
        if path == race_path {
            let release = observed_gate.race_can_finish.lock().unwrap();
            observed_gate.race_wake.notify_one();
            let (allowed, _) = observed_gate
                .race_release
                .wait_timeout_while(release, Duration::from_secs(4), |allowed| !*allowed)
                .unwrap();
            assert!(*allowed, "owner never released the revocation race");
            return;
        }
        assert!(paths.contains(&path));
        let mut reached = observed_gate.reached.lock().unwrap();
        if let Some(count) = reached.as_mut() {
            *count += 1;
            if *count == paths.len() {
                observed_gate.all_entered.notify_all();
            } else {
                let (end, _) = observed_gate
                    .all_entered
                    .wait_timeout_while(reached, Duration::from_secs(4), |current| {
                        *current != Some(paths.len())
                    })
                    .unwrap();
                reached = end;
                assert_eq!(
                    *reached,
                    Some(paths.len()),
                    "the real read lane serialized independent paths"
                );
            }
        }
        drop(reached);
        std::thread::sleep(Duration::from_millis(150));
    }));
    let worker = host
        .dispatch(
            "t".into(),
            owner,
            SessionRole::Worker {
                assignment: "a".into(),
            },
            p.route(),
        )
        .await
        .unwrap();
    let mut separate: Vec<Value> = paths.iter().enumerate().map(|(index,path)| json!({
        "id":format!("rpc-{index}"),"tool":"project_read","arguments":{"path":path,"line_numbers":false},
        "expect":{"/result/structuredContent/content":format!("body for {path}")},
    })).collect();
    separate.push(json!({
        "id":27,"tool":"list_reports","arguments":{"limit":5},
        "expect":{"/result/structuredContent/reports/0/report_id":pipeline}
    }));
    let members = separate.iter().map(|item| json!({
        "id":item["id"].as_str().unwrap_or("list"),"tool":item["tool"],"arguments":item["arguments"]
    })).collect::<Vec<_>>();
    let mut expected_batch = serde_json::Map::new();
    expected_batch.insert(
        "/result/structuredContent/outcome".into(),
        json!("complete"),
    );
    for (position, member) in members.iter().enumerate() {
        expected_batch.insert(
            format!("/result/structuredContent/results/{position}/id"),
            member["id"].clone(),
        );
        let result = if position < 3 {
            "content"
        } else {
            "reports/0/report_id"
        };
        expected_batch.insert(
            format!("/result/structuredContent/results/{position}/result/{result}"),
            if position < 3 {
                json!(format!("body for {}", paths[position]))
            } else {
                json!(pipeline)
            },
        );
    }

    let run = |calls: Vec<Value>, sequential| {
        call(
            "__fixture_pipelined_calls",
            json!({"calls":calls,"sequential":sequential}),
        )
    };
    let started = std::time::Instant::now();
    assert_eq!(
        worker
            .prompt(&run(separate.clone(), true))
            .await
            .unwrap()
            .stop_reason,
        "end_turn"
    );
    let sequential = started.elapsed();
    *gate.reached.lock().unwrap() = Some(0);
    let started = std::time::Instant::now();
    assert_eq!(
        worker
            .prompt(&run(separate, false))
            .await
            .unwrap()
            .stop_reason,
        "end_turn"
    );
    let pipelined = started.elapsed();
    assert_eq!(*gate.reached.lock().unwrap(), Some(paths.len()));
    *gate.reached.lock().unwrap() = Some(0);
    let started = std::time::Instant::now();
    assert_eq!(
        worker
            .prompt(&run(
                vec![json!({"id":"batch","tool":"read_batch",
        "arguments":{"calls":members},"expect":expected_batch})],
                false
            ))
            .await
            .unwrap()
            .stop_reason,
        "end_turn"
    );
    let batch = started.elapsed();
    assert_eq!(*gate.reached.lock().unwrap(), Some(paths.len()));
    println!("native file lane, three actual files and a report listing, with a synthetic 150 ms/file delay: serial {} ms, separate pipelined MCP calls {} ms, one ordered read_batch {} ms; both concurrent modes reached all three capture barriers before release",
        sequential.as_millis(), pipelined.as_millis(), batch.as_millis());
    let race = run(
        vec![
            json!({"id":"revoked-batch","tool":"read_batch","arguments":{"calls":[
        {"id":"report","tool":"list_reports","arguments":{"limit":5}},
        {"id":"in-flight","tool":"project_read","arguments":{"path":race_path,"line_numbers":false}}
    ]},"expect":{"/error/data/code":"channel_authority_refused"}}),
        ],
        false,
    );
    let revoke = async {
        gate.race_wake.notified().await;
        store
            .write(|db| {
                let channel: String = db.query_row(
                    "SELECT channel_id FROM trusted_channels WHERE task_id='t' AND role='worker'",
                    [],
                    |r| r.get(0),
                )?;
                cortex_core::channels::revoke_tx(db, &channel)
            })
            .unwrap();
        *gate.race_can_finish.lock().unwrap() = true;
        gate.race_release.notify_all();
    };
    let (turn, ()) = tokio::join!(worker.prompt(&race), revoke);
    let marker = p.0.join("mcp-revocation-observed.json");
    let evidence: Value = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            match std::fs::read(&marker) {
                Ok(bytes) => break serde_json::from_slice(&bytes).unwrap(),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                Err(error) => panic!("unreadable MCP observation: {error}"),
            }
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "no MCP revocation reply reached the fake peer; ACP turn: {:?}",
            turn.as_ref()
                .map(|turn| turn.stop_reason.as_str())
                .map_err(|error| error.code())
        )
    });
    assert_eq!(
        evidence,
        json!({"id":"revoked-batch","code":"channel_authority_refused","has_result":false})
    );
    match turn {
        Ok(turn) => assert_eq!(turn.stop_reason, "end_turn"),
        Err(error) => assert_eq!(error.code(), "native_turn_outcome_unknown"),
    }
    use sha2::{Digest, Sha256};
    let key = format!("file-read:{:x}", Sha256::digest(race_path));
    let coverage: i64 = store
        .read(|db| {
            Ok(db.query_row(
                "SELECT count(*) FROM runtime_requests WHERE task_id='t' AND request_key=?",
                [&key],
                |r| r.get(0),
            )?)
        })
        .unwrap();
    assert_eq!(coverage, 0, "revoked read must not commit coverage");
    println!("revoked on capture lane: whole batch withheld, no sibling bodies or read coverage");
    worker.shutdown().await.unwrap();
    close(host).await;
}

/// One no-model ACP worker turn sends independent request frames through a
/// single real broker relay. Pair by JSON-RPC ID and check native read coverage.
async fn pipelined_native_read_calls() {
    let p = Project::new();
    let host = p.host().await;
    let owner = host
        .create("t".into(), "Pipelined MCP fixture".into(), "owner".into())
        .await
        .unwrap();
    let store = p.store();
    store.write(|db| {
        db.execute("UPDATE runtime_tasks SET state='EXECUTING',revision=1 WHERE task_id='t'", [])?;
        db.execute("INSERT INTO runtime_nodes VALUES ('t',1,'n','worker-backend-dev','Read fixture','[]','[\"**\"]','execution','running','a',NULL)", [])?;
        Ok(())
    }).unwrap();
    for (name, body) in [
        ("native.txt", "native-direct"),
        ("batch.txt", "native-batch"),
        ("unused.txt", "preflight-must-withhold"),
    ] {
        std::fs::write(p.0.join(name), body).unwrap();
    }
    let pipeline = cortex_core::pipeline::sync(&store, "t", None)
        .unwrap()
        .unwrap();
    let worker = host
        .dispatch(
            "t".into(),
            owner,
            SessionRole::Worker {
                assignment: "a".into(),
            },
            p.route(),
        )
        .await
        .unwrap();
    let started = std::time::Instant::now();
    let prompt = call(
        "__fixture_pipelined_calls",
        json!({"calls":[
            {"id":"file-A","tool":"project_read","arguments":{"path":"native.txt","line_numbers":false},
                "expect":{"/result/structuredContent/content":"native-direct"}},
            {"id":42,"tool":"list_reports","arguments":{"limit":5},
                "expect":{"/result/structuredContent/reports/0/report_id":pipeline}},
            {"id":"isolated","tool":"project_read","arguments":{"path":"../invalid.txt"},
                "expect":{"/result/structuredContent/code":"private_or_invalid_path"}},
            {"id":"batch","tool":"read_batch","arguments":{"calls":[
                {"id":"first","tool":"list_reports","arguments":{"limit":5}},
                {"id":"deny","tool":"project_read","arguments":{"path":".cortex-dev/cortex.sqlite3"}},
                {"id":"third","tool":"project_read","arguments":{"path":"batch.txt","line_numbers":false}}
            ]},"expect":{"/result/structuredContent/outcome":"incomplete",
                "/result/structuredContent/results/0/id":"first","/result/structuredContent/results/0/result/reports/0/report_id":pipeline,
                "/result/structuredContent/results/1/id":"deny","/result/structuredContent/results/1/status":"error",
                "/result/structuredContent/results/2/id":"third","/result/structuredContent/results/2/result/content":"native-batch"}},
            {"id":"preflight","tool":"read_batch","arguments":{"calls":[
                {"id":"first","tool":"project_read","arguments":{"path":"unused.txt"}},
                {"id":"duplicate","tool":"list_reports","arguments":{}},
                {"id":"duplicate","tool":"list_reports","arguments":{}}
            ]},"expect":{"/result/structuredContent/code":"invalid_arguments","/result/structuredContent/field":"calls[2].id"}}
        ]}),
    );
    assert_eq!(
        worker.prompt(&prompt).await.unwrap().stop_reason,
        "end_turn"
    );
    let coverage: Vec<String> = store
        .read(|db| {
            let mut q = db.prepare(
                "SELECT request_key FROM runtime_requests
            WHERE operation='native_file_read' ORDER BY 1",
            )?;
            let rows = q.query_map([], |r| r.get(0))?.collect::<Result<_, _>>()?;
            Ok(rows)
        })
        .unwrap();
    use sha2::{Digest, Sha256};
    let mut expected =
        ["batch.txt", "native.txt"].map(|path| format!("file-read:{:x}", Sha256::digest(path)));
    expected.sort();
    assert_eq!(coverage, expected);
    println!("native fake ACP worker: five separate MCP IDs, ordered batch, denied private reads and preflight isolation ({} ms)", started.elapsed().as_millis());
    worker.shutdown().await.unwrap();
    close(host).await;
}

/// A real socket disconnect while a service command is held by launch admission.
async fn admission_caller_loss() {
    use workspace_service::native_sessions::SessionDriver;
    async fn checked(driver: &SessionDriver, name: &str, args: Value, expect: Value) {
        let prompt = format!(
            "call:{}",
            json!({"name":name,"arguments":args,
            "__fixture_expect":expect})
        );
        assert_eq!(
            driver.prompt(&prompt).await.unwrap().stop_reason,
            "end_turn"
        );
    }
    let p = Project::new();
    let host = p.host().await;
    let owner = host
        .create("t".into(), "Command caller loss".into(), "owner".into())
        .await
        .unwrap();
    let store = p.store();
    store.write(|db| {
        db.execute("UPDATE runtime_tasks SET state='EXECUTING',revision=1 WHERE task_id='t'", [])?;
        db.execute("INSERT INTO runtime_nodes VALUES ('t',1,'n','worker-backend-dev','Run fixture','[]','[\"**\"]','execution','running','a',NULL)", [])?;
        cortex_core::access::switch_tx(db, "t", "auto", "fixture-auto", "acp_set_mode")
    }).unwrap();
    let mut route = p.legacy_route();
    route.deadline = Duration::from_secs(30);
    let worker = host
        .dispatch(
            "t".into(),
            owner,
            SessionRole::Worker {
                assignment: "a".into(),
            },
            route,
        )
        .await
        .unwrap();
    std::fs::write(p.0.join("fixture.sh"), "echo fixture\n").unwrap();
    let private = format!("admission.{}", std::process::id());
    assert_eq!(std::env::var("CORTEX_RESOURCE_NAMESPACE").unwrap(), private);
    // This scenario runs in its own process. Put the heavy floor above the
    // fixed 64 GiB sample while keeping the light floor at its usual value.
    let heavy_floor = std::env::var_os("CORTEX_MEMORY_HEAVY_MIB");
    std::env::set_var("CORTEX_MEMORY_HEAVY_MIB", "131072");
    checked(
        &worker,
        "command_run",
        json!({"argv":["rg","-n","fixture","fixture.sh"],"request_key":"light-rg"}),
        json!({"/result/structuredContent/exit_code":0,
            "/result/structuredContent/output":"1:echo fixture\n"}),
    )
    .await;
    let processes = || {
        store
            .read(|db| {
                Ok(db.query_row(
        "SELECT count(*) FROM runtime_events WHERE task_id='t' AND type='NATIVE_COMMAND_PROCESS'",
        [], |row| row.get::<_, i64>(0),
    )?)
            })
            .unwrap()
    };
    let after_rg = processes();
    assert_eq!(after_rg, 1);
    println!("Direct rg completed while substantial commands waited for memory");

    let lost = call(
        "__fixture_pipelined_calls",
        json!({
            "disconnect_during_admission":true,
            "calls":[
                {"id":"admitted","tool":"command_run","arguments":{
                    "argv":["/usr/bin/touch","abandoned-effect"],"request_key":"abandoned"},
                    "expect":{}},
                {"id":"read-during-admission","tool":"project_read","arguments":{
                    "path":"fixture.sh","line_numbers":false},
                    "expect":{"/result/structuredContent/content":"echo fixture\n"}}
            ]
        }),
    );
    let ready = async {
        loop {
            let waiting = store.read(|db| Ok(db.query_row(
                "SELECT EXISTS(SELECT 1 FROM runtime_events WHERE task_id='t'
                 AND type='NATIVE_RESOURCE_WAITING' AND json_extract(payload_json,'$.reason')='memory_reserve')",
                [], |row| row.get::<_, bool>(0),
            )?)).unwrap();
            if waiting {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(!p.0.join("abandoned-effect").exists());
        std::fs::write(p.0.join("admission-disconnect-now"), "close").unwrap();
    };
    {
        let prompt = worker.prompt(&lost);
        tokio::pin!(prompt);
        tokio::select! {
            result = &mut prompt => panic!("peer ended before the admission wait: {:?}",
                result.as_ref().map(|turn| turn.stop_reason.as_str()).map_err(|error| error.code())),
            result = tokio::time::timeout(Duration::from_secs(8), ready) => {
                result.expect("no memory_reserve event for the queued request");
            }
        }
        assert_eq!(prompt.await.unwrap().stop_reason, "end_turn");
    }
    match heavy_floor {
        Some(value) => std::env::set_var("CORTEX_MEMORY_HEAVY_MIB", value),
        None => std::env::remove_var("CORTEX_MEMORY_HEAVY_MIB"),
    }

    let receipt = |key: &str| {
        store.read(|db| {
        let raw: String = db.query_row(
            "SELECT result_json FROM runtime_requests WHERE request_key=? AND operation='outside_command'",
            [format!("{key}.host")], |row| row.get(0),
        )?;
        let saved: Value = serde_json::from_str(&raw)?;
        Ok(saved["reply"].get("structuredContent").cloned().unwrap_or(saved))
    }).unwrap()
    };
    let abandoned = tokio::time::timeout(Duration::from_secs(8), async {
        loop {
            let value = receipt("abandoned");
            if value["settled"] == true {
                break value;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    assert!(
        !p.0.join("abandoned-effect").exists(),
        "caller disappeared but payload ran"
    );
    assert_eq!(processes(), after_rg);
    assert_eq!(abandoned["launched"], false);
    assert_eq!(abandoned["failure"], "command_not_started");
    assert_eq!(abandoned["cause"], "command_cancelled_before_start");
    println!("Wire disconnect: genuine admission wait and independent read, not-started receipt, no process or payload effect after pressure cleared");

    let live = json!({"argv":["/bin/sh","-ec",
        "printf x >> running-count; while [ ! -f release-live ]; do sleep 0.05; done"],
        "request_key":"live","timeout_seconds":20,"allow_wait":true});
    checked(&worker, "command_run", live.clone(), json!({
        "/result/structuredContent/state":"running","/result/structuredContent/wait_supported":true
    })).await;
    let pending = receipt("live");
    let reference = pending["tool_call_ref"].as_str().unwrap();
    assert_eq!(pending["handle"]["reference"], reference);
    assert_eq!(
        std::fs::read_to_string(p.0.join("running-count")).unwrap(),
        "x"
    );
    checked(&worker, "command_run", live, json!({
        "/result/structuredContent/state":"running","/result/structuredContent/tool_call_ref":reference
    })).await;
    std::fs::write(p.0.join("release-live"), "finish").unwrap();
    tokio::time::timeout(Duration::from_secs(8), async {
        while receipt("live")["settled"] != true {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    checked(
        &worker,
        "command_wait",
        json!({"tool_call_ref":reference,"request_key":"observe-live"}),
        json!({"/result/structuredContent/tool_call_ref":reference,
            "/result/structuredContent/state":"exited","/result/structuredContent/exit_code":0}),
    )
    .await;
    checked(
        &worker,
        "command_status",
        json!({"tool_call_ref":reference}),
        json!({"/result/structuredContent/tool_call_ref":reference,
            "/result/structuredContent/settled":true,"/result/structuredContent/exit_code":0}),
    )
    .await;
    let wait_events: i64 = store
        .read(|db| {
            Ok(db.query_row(
            "SELECT count(*) FROM runtime_events WHERE task_id='t' AND type='WORKER_WAIT_CHANGED'
             AND json_extract(payload_json,'$.tool_call_ref')=?",
            [reference],
            |row| row.get(0),
        )?)
        })
        .unwrap();
    assert_eq!(
        wait_events, 0,
        "an already settled command does not create a wait"
    );
    assert_eq!(processes(), after_rg + 1);
    assert_eq!(
        std::fs::read_to_string(p.0.join("running-count")).unwrap(),
        "x"
    );
    assert!(!p.0.join("abandoned-effect").exists());
    worker.shutdown().await.unwrap();
    close(host).await;
    println!("Healthy admission: direct rg on a shell file, one live payload with its exact pending and terminal receipt after relay close and repeated key");
}

/// Recovery reads, preflight, directory/delete/skill-link effects and the
/// structured tool errors, all through the real gateway with the fake engine.
async fn read_batch_original_size_and_image_delivery() {
    use base64::{engine::general_purpose::STANDARD, Engine as _};
    use cortex_core::store::documents::{Publication, Publisher};
    use sha2::{Digest, Sha256};

    let p = Project::new();
    let host = p.host().await;
    let owner = host
        .create("t".into(), "Batch delivery fixture".into(), "owner".into())
        .await
        .unwrap();
    let store = p.store();
    let driver = host
        .dispatch("t".into(), owner, SessionRole::Coordinator, p.route())
        .await
        .unwrap();
    let reply_path = p.0.join(".cortex-dev/fixture-tool-reply.json");
    let invoke = async |name: &str, args: Value| {
        let prompt = format!(
            "call:{}",
            json!({
                "name":name, "arguments":args, "__fixture_capture_reply":true,
            })
        );
        assert_eq!(
            driver.prompt(&prompt).await.unwrap().stop_reason,
            "end_turn",
            "{name}"
        );
        let reply: Value = serde_json::from_slice(&std::fs::read(&reply_path).unwrap()).unwrap();
        std::fs::remove_file(&reply_path).unwrap();
        assert_eq!(reply["result"]["isError"], false, "{name}");
        reply["result"].clone()
    };

    let image = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+jf2kAAAAASUVORK5CYII=";
    let image_bytes = STANDARD.decode(image).unwrap();
    std::fs::write(p.0.join("fixture.png"), &image_bytes).unwrap();
    std::fs::write(p.0.join("fixture.txt"), "Inline text").unwrap();
    let image_args = json!({"path":"fixture.png"});
    let mut calls = vec![
        json!({"id":"text","tool":"project_read","arguments":{"path":"fixture.txt","line_numbers":false}}),
        json!({"id":"image","tool":"project_read","arguments":image_args}),
    ];
    let mut expected = Vec::new();
    let publisher = Publisher::new(&store);
    let publish = |key: &str, artifacts: Value| {
        let draft = publisher
            .create_draft("t", "runtime", "general", key)
            .unwrap();
        let markdown = format!(
            "{}\n\n# Unicode fixture\n\nПример 🙂\n",
            draft.markdown.lines().next().unwrap()
        );
        publisher
            .write_draft("t", "runtime", &draft.draft_id, &markdown)
            .unwrap();
        let report = publisher
            .publish(
                "t",
                "runtime",
                &draft.draft_id,
                key,
                Publication {
                    title: "Boundary report",
                    summary: "Batch boundary fixture",
                    author: "runtime",
                    source_revision: 0,
                    artifacts,
                },
            )
            .unwrap();
        (json!({"report_id":report.report_id}), markdown)
    };
    let read_output = async |id: &str, size: usize| {
        let mut assembled = Vec::new();
        loop {
            let reply = invoke(
                "read_large_output",
                json!({
                    "large_output_id":id, "offset":assembled.len(), "limit":8192,
                }),
            )
            .await;
            let page = &reply["structuredContent"];
            assert_eq!(page["byte_count"], size);
            assert_eq!(page["integrity_verified"], true);
            let chunk = page["chunk"].as_str().unwrap();
            match page["encoding"].as_str().unwrap() {
                "utf-8" => assembled.extend_from_slice(chunk.as_bytes()),
                "base64" => assembled.extend(STANDARD.decode(chunk).unwrap()),
                encoding => panic!("unexpected encoding {encoding}"),
            }
            if page["next_offset"].is_null() {
                break;
            }
            assert_eq!(page["next_offset"], assembled.len());
            assert!(assembled.len() < size);
        }
        assembled
    };
    let artifacts = |mut padding: usize| {
        let entries = (0..8)
            .map(|index| {
                let extra = padding.min(4095);
                padding -= extra;
                json!({"reference":"x".repeat(1 + extra),"version":format!("v{index}")})
            })
            .collect::<Vec<_>>();
        assert_eq!(padding, 0);
        json!(entries)
    };
    // Measure a real publication before choosing the padding for the next four
    // reports. IDs, hashes, timestamps and markdown lengths have fixed widths.
    let (calibration, _) = publish("calibration", artifacts(0));
    let native = invoke("read_report", calibration).await;
    let base_len = serde_json::to_vec(&native["structuredContent"])
        .unwrap()
        .len();
    for (index, size) in [6144, 6145, 32768, 32769].into_iter().enumerate() {
        let key = format!("boundary-{index}");
        let report_artifacts = artifacts(size - base_len);
        let (args, markdown) = publish(&key, report_artifacts.clone());
        let direct = invoke("read_report", args.clone()).await;
        let native = &direct["structuredContent"];
        let bytes = if size > 32768 {
            assert_eq!(native["deferred"], true);
            read_output(native["large_output_id"].as_str().unwrap(), size).await
        } else {
            serde_json::to_vec(native).unwrap()
        };
        assert_eq!(bytes.len(), size);
        let report: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(report["report_id"], args["report_id"]);
        assert_eq!(report["markdown"], markdown);
        assert_eq!(report["artifacts"], report_artifacts);
        calls.push(json!({"id":key,"tool":"read_report","arguments":args}));
        expected.push(bytes);
    }

    let retention_count = || {
        store
            .read(|db| {
                Ok(db.query_row(
                    "SELECT count(*) FROM large_outputs WHERE task_id='t'",
                    [],
                    |row| row.get::<_, i64>(0),
                )?)
            })
            .unwrap()
    };
    let before = retention_count();
    let batch = invoke("read_batch", json!({"calls":calls})).await;
    let envelope = &batch["structuredContent"];
    assert_eq!(envelope["outcome"], "complete");
    assert_eq!(envelope["executed_count"], 6);
    assert_eq!(envelope["returned_count"], 2);
    assert_eq!(envelope["deferred_count"], 4);
    let members = envelope["results"].as_array().unwrap();
    assert_eq!(members.len(), 6);
    assert_eq!(members[0]["status"], "ok");
    assert_eq!(members[0]["result"]["content"], "Inline text");
    let image_item = &members[1];
    assert_eq!(image_item["status"], "deferred");
    assert_eq!(image_item["reason"], "image_requires_individual_read");
    assert!(image_item["hint"]
        .as_str()
        .unwrap()
        .contains("Call project_read individually with the same arguments"));
    assert!(image_item.get("large_output_id").is_none());
    assert_eq!(image_item["result"]["size_bytes"], image_bytes.len());
    assert_eq!(
        image_item["result"]["sha256"],
        format!("{:x}", Sha256::digest(&image_bytes))
    );
    let direct = invoke("project_read", image_args).await;
    assert_eq!(
        direct["content"][1],
        json!({"type":"image","mimeType":"image/png","data":image})
    );

    assert_eq!(members[2]["status"], "ok");
    assert_eq!(
        serde_json::to_vec(&members[2]["result"]).unwrap(),
        expected[0]
    );
    for (index, (member, bytes)) in members[3..].iter().zip(&expected[1..]).enumerate() {
        assert_eq!(member["id"], format!("boundary-{}", index + 1));
        assert_eq!(member["status"], "deferred");
        assert_eq!(member["byte_count"], bytes.len());
        let output = member["large_output_id"].as_str().unwrap();
        let digest = member["result_sha256"].as_str().unwrap();
        let assembled = read_output(output, bytes.len()).await;
        assert_eq!(&assembled, bytes);
        assert_eq!(format!("{:x}", Sha256::digest(&assembled)), digest);
    }
    assert_eq!(
        retention_count() - before,
        3,
        "one retained original per deferred batch document"
    );
    driver.shutdown().await.unwrap();
    close(host).await;
}

async fn recovery_project_operations_and_structured_tool_errors() {
    async fn checked(
        d: &workspace_service::native_sessions::SessionDriver,
        name: &str,
        args: Value,
        expected: Value,
        stop: &str,
    ) {
        let batch_members = args["calls"].as_array().map(|calls| {
            calls
                .iter()
                .filter_map(|call| call["id"].as_str())
                .collect::<Vec<_>>()
                .join(",")
        });
        let target = args["request_key"]
            .as_str()
            .or_else(|| args["path"].as_str())
            .or(batch_members.as_deref())
            .unwrap_or("-");
        let prompt = format!(
            "call:{}",
            json!({"name":name,"arguments":args,"__fixture_expect":expected})
        );
        let turn = tokio::time::timeout(Duration::from_secs(15), d.prompt(&prompt))
            .await
            .unwrap_or_else(|_| panic!("{name} fixture action {target}: no reply"))
            .unwrap_or_else(|e| panic!("{name} fixture action {target}: {e:?}"));
        assert_eq!(turn.stop_reason, stop, "{name}");
    }
    let p = Project::new();
    let h = p.host().await;
    let o = h
        .create("t".into(), "Recovery fixture".into(), "owner".into())
        .await
        .unwrap();
    let s = p.store();
    let d = h
        .dispatch("t".into(), o.clone(), SessionRole::Coordinator, p.route())
        .await
        .unwrap();
    checked(&d, "task_get_context", json!({}), json!({"/result/isError":false,
        "/result/structuredContent/task":"t","/result/structuredContent/original_goal":"Recovery fixture",
        "/result/structuredContent/state":"PLANNING"}), "end_turn").await;
    // An identical repeat read costs a compact unchanged receipt.
    checked(
        &d,
        "task_get_context",
        json!({}),
        json!({
        "/result/structuredContent/unchanged_since_last_read":true}),
        "end_turn",
    )
    .await;
    checked(
        &d,
        "read_capsule",
        json!({}),
        json!({"/result/isError":false,
        "/result/structuredContent/recipient/role":"coordinator",
        "/result/structuredContent/original_goal":"Recovery fixture"}),
        "end_turn",
    )
    .await;
    checked(
        &d,
        "read_capsule",
        json!({"at_revision":5}),
        json!({"/result/isError":true,
        "/result/structuredContent/code":"at_revision_out_of_range",
        "/result/structuredContent/field":"at_revision"}),
        "end_turn",
    )
    .await;
    // read_report without report_id or cursor names the missing pipeline, not a refusal.
    checked(
        &d,
        "read_report",
        json!({}),
        json!({"/result/isError":true,
        "/result/structuredContent/code":"pipeline_missing"}),
        "end_turn",
    )
    .await;
    // An absent bare name has no candidates to probe. It is reported missing
    // even when the read-only sandbox cannot launch.
    checked(&d, "check_preflight", json!({"argv":["cortex-fixture-missing-program","--version"]}),
        json!({"/result/isError":false,"/result/structuredContent/available":false,
            "/result/structuredContent/reason":"program_missing","/result/structuredContent/evidence":false}),
        "end_turn").await;
    checked(&d, "check_preflight", json!({"argv":["cargo","test","|","cat"]}), json!({"/result/isError":true,
        "/result/structuredContent/code":"verification_shell_syntax","/result/structuredContent/field":"argv"}),
        "end_turn").await;
    // The runtime's initial pipeline edition (published at the driver boundary before
    // the first coordinator turn) is the default read_report document.
    let pipeline = cortex_core::pipeline::sync(&s, "t", None).unwrap().unwrap();
    checked(&d, "read_report", json!({}), json!({"/result/isError":false,"/result/structuredContent/report_id":pipeline,
        "/result/structuredContent/kind":"pipeline","/result/structuredContent/title":"Initial pipeline",
        "/result/structuredContent/source_attachments":[]}), "end_turn").await;
    // A model draft of the pipeline stays refused: the template is not offered.
    checked(
        &d,
        "create_draft",
        json!({"template":"pipeline","request_key":"own-pipeline"}),
        json!({
        "/error/code":-32602,"/error/data/code":"invalid_arguments"}),
        "refusal",
    )
    .await;
    checked(&d, "tools_discover", json!({"name":"read_batch"}), json!({
        "/result/isError":false,
        "/result/structuredContent/tool/inputSchema/properties/calls/items/allOf/0/if/properties/tool/enum/0":"list_reports",
        "/result/structuredContent/tool/inputSchema/properties/calls/items/allOf/0/then/properties/arguments/properties/limit/type":"integer"
    }), "end_turn").await;
    // read_batch: evidence reads run in order through the same handlers as direct calls;
    // one failing item leaves the others and makes the batch result incomplete.
    let direct = cortex_core::store::documents::Publisher::new(&s)
        .read_report("t", &pipeline, None, 300)
        .unwrap();
    checked(&d, "read_batch", json!({"calls":[
        {"id":"list","tool":"list_reports","arguments":{"limit":5}},
        {"id":"pipe","tool":"read_report","arguments":{"report_id":pipeline,"limit":300}},
        {"id":"bad","tool":"read_report","arguments":{"report_id":"r_000000000000"}},
        {"id":"src","tool":"list_sources","arguments":{}}]}),
        json!({"/result/isError":true,"/result/structuredContent/outcome":"incomplete",
            "/result/structuredContent/executed_count":4,"/result/structuredContent/returned_count":3,
            "/result/structuredContent/results/0/id":"list","/result/structuredContent/results/0/status":"ok",
            "/result/structuredContent/results/0/result/reports/0/report_id":pipeline,
            "/result/structuredContent/results/1/status":"ok",
            "/result/structuredContent/results/1/result/markdown":direct.markdown,
            "/result/structuredContent/results/1/result/sha256":direct.sha256,
            "/result/structuredContent/results/1/result/next_cursor":direct.next_cursor,
            "/result/structuredContent/results/2/status":"error",
            "/result/structuredContent/results/2/error/code":"not_found",
            "/result/structuredContent/results/3/status":"ok"}), "end_turn").await;
    // A write, a decision, a probe and a recursive batch are not batchable: the advertised
    // item enum refuses them before anything runs, naming the exact field and constraint.
    for tool in [
        "project_write",
        "plan_submit",
        "check_preflight",
        "read_batch",
    ] {
        checked(
            &d,
            "read_batch",
            json!({"calls":[{"id":"x","tool":tool,"arguments":{}}]}),
            json!({"/error/code":-32602,"/error/data/code":"invalid_arguments",
                "/error/data/field":"arguments.calls[0].tool","/error/data/reason":"invalid_enum"}),
            "refusal",
        )
        .await;
    }
    // The calling peer constructs a project-relative target from a known
    // file-relative sibling reference before sending either request.
    let source = "episode/preparation/plan.md";
    let reference = "../narration/U01.receipt.json";
    let (parent, _) = source.rsplit_once('/').unwrap();
    let (grandparent, _) = parent.rsplit_once('/').unwrap();
    let target = format!("{grandparent}/{}", reference.strip_prefix("../").unwrap());
    std::fs::create_dir_all(p.0.join(parent)).unwrap();
    std::fs::create_dir_all(p.0.join("episode/narration")).unwrap();
    std::fs::write(p.0.join(source), reference).unwrap();
    std::fs::write(p.0.join(&target), "public fixture").unwrap();
    std::os::unix::fs::symlink("narration", p.0.join("episode/linked")).unwrap();
    checked(
        &d,
        "project_read",
        json!({"path":target,"line_numbers":false}),
        json!({"/result/isError":false,"/result/structuredContent/path":target,
            "/result/structuredContent/content":"public fixture"}),
        "end_turn",
    )
    .await;
    let refused = [
        (format!("{parent}/{reference}"), "private_or_invalid_path"),
        ("../outside.txt".into(), "private_or_invalid_path"),
        ("episode/linked/U01.receipt.json".into(), "symlink_refused"),
    ];
    for (path, code) in &refused {
        checked(
            &d,
            "project_read",
            json!({"path":path}),
            json!({"/result/isError":true,"/result/structuredContent/code":code,
                "/result/structuredContent/field":"path"}),
            "end_turn",
        )
        .await;
    }
    checked(
        &d,
        "project_read",
        json!({"path":".cortex-dev/cortex.sqlite3"}),
        json!({"/result/isError":true}),
        "end_turn",
    )
    .await;
    let mut calls = vec![
        // The same page was just read directly: force the content, which an unchanged repeat omits.
        json!({"id":"sibling","tool":"project_read","arguments":{"path":target,"line_numbers":false,"force_full":true}}),
    ];
    let mut expected = json!({"/result/isError":true,"/result/structuredContent/outcome":"incomplete",
        "/result/structuredContent/results/0/status":"ok",
        "/result/structuredContent/results/0/result/content":"public fixture"});
    for (index, (path, code)) in refused.iter().enumerate() {
        calls.push(
            json!({"id":format!("bad{index}"),"tool":"project_read","arguments":{"path":path}}),
        );
        expected[format!("/result/structuredContent/results/{}/error/code", index + 1)] =
            json!(code);
    }
    checked(
        &d,
        "read_batch",
        json!({"calls":calls}),
        expected,
        "end_turn",
    )
    .await;

    // Newly batchable reads run through their own handlers. A private path is refused
    // inside the batch (a direct project_read of it is decided by the runtime and
    // asks the owner outside Auto); the other items still deliver.
    std::fs::write(p.0.join("notes.txt"), "batched line\n").unwrap();
    checked(
        &d,
        "read_batch",
        json!({"calls":[
        {"id":"file","tool":"project_read","arguments":{"path":"notes.txt"}},
        {"id":"dir","tool":"project_read","arguments":{"path":"."}},
        {"id":"private","tool":"project_read","arguments":{"path":".cortex/cortex.sqlite3"}},
        {"id":"skill","tool":"read_skill","arguments":{"skill":"no-such-skill"}},
        {"id":"ctx","tool":"task_get_context","arguments":{}},
        {"id":"tool","tool":"tools_discover","arguments":{"name":"read_report"}}]}),
        json!({"/result/isError":true,"/result/structuredContent/outcome":"incomplete",
            "/result/structuredContent/executed_count":6,
            "/result/structuredContent/results/0/status":"ok",
            "/result/structuredContent/results/0/result/content":"1\tbatched line\n",
            "/result/structuredContent/results/1/status":"ok",
            "/result/structuredContent/results/2/status":"error",
            "/result/structuredContent/results/2/error/code":"private_or_invalid_path",
            "/result/structuredContent/results/3/status":"error"}),
        "end_turn",
    )
    .await;
    // An inline batched project_read leaves the same coverage as a direct read.
    checked(&d, "read_batch", json!({"calls":[{"id":"file","tool":"project_read","arguments":{"path":"notes.txt"}}]}),
        json!({"/result/isError":false,"/result/structuredContent/results/0/result/read_coverage_complete":true}), "end_turn").await;
    // Pagination alone is a successful delivery. Consume the exact native cursor
    // without inventing a batch-level continuation.
    std::fs::write(p.0.join("paged.txt"), "first\nsecond\n").unwrap();
    checked(
        &d,
        "read_batch",
        json!({"calls":[
            {"id":"page","tool":"project_read","arguments":{"path":"paged.txt","limit":1}}
        ]}),
        json!({"/result/isError":false,"/result/structuredContent/outcome":"complete",
        "/result/structuredContent/results/0/status":"ok",
        "/result/structuredContent/results/0/result/complete":false,
        "/result/structuredContent/results/0/result/next_offset":2}),
        "end_turn",
    )
    .await;
    checked(&d, "read_batch", json!({"calls":[
        {"id":"page","tool":"project_read","arguments":{"path":"paged.txt","offset":2,"limit":1}}
    ]}), json!({"/result/isError":false,"/result/structuredContent/results/0/result/content":"2\tsecond\n",
        "/result/structuredContent/results/0/result/next_offset":null}), "end_turn").await;
    // At most eight items, unique ids, member arguments valid for that member.
    let nine: Vec<_> = (0..9)
        .map(|n| json!({"id":format!("i{n}"),"tool":"list_reports","arguments":{}}))
        .collect();
    checked(
        &d,
        "read_batch",
        json!({"calls":nine}),
        json!({"/error/code":-32602}),
        "refusal",
    )
    .await;
    checked(&d, "read_batch", json!({"calls":[{"id":"a","tool":"list_reports","arguments":{}},{"id":"a","tool":"list_reports","arguments":{}}]}),
        json!({"/result/isError":true,"/result/structuredContent/code":"invalid_arguments","/result/structuredContent/field":"calls[1].id"}), "end_turn").await;
    checked(
        &d,
        "read_batch",
        json!({"calls":[{"id":"invalid-report","tool":"read_report","arguments":{"report_id":"bad"}}]}),
        json!({"/error/code":-32602,"/error/data/code":"invalid_arguments",
            "/error/data/field":"arguments.calls[0].arguments.report_id",
            "/error/data/reason":"string_length"}),
        "refusal",
    )
    .await;
    // Keep the member schema valid so the batch byte limit decides the request.
    checked(
        &d,
        "read_batch",
        json!({"calls":[{"id":"oversize","tool":"project_read","arguments":{
            "path":"notes.txt","metadata_only":true,"property_names":vec!["X".repeat(256); 128]
        }}]}),
        json!({"/result/isError":true,"/result/structuredContent/code":"request_too_large"}),
        "end_turn",
    )
    .await;
    // An item reply above 6144 bytes is retained whole and referenced, not inlined.
    // A deferred item is a normal outcome: the batch is complete and not an error.
    {
        let api = cortex_core::store::documents::Publisher::new(&s);
        let draft = api
            .create_draft("t", "runtime", "general", "large")
            .unwrap();
        api.write_draft(
            "t",
            "runtime",
            &draft.draft_id,
            &format!(
                "Cortex draft ID: `{}`\n\n# Large\n\n{}",
                draft.draft_id,
                "é".repeat(5000)
            ),
        )
        .unwrap();
        let large = api
            .publish(
                "t",
                "runtime",
                &draft.draft_id,
                "large",
                cortex_core::store::documents::Publication {
                    title: "Large",
                    summary: "Large evidence",
                    author: "runtime",
                    source_revision: 0,
                    artifacts: json!([]),
                },
            )
            .unwrap();
        checked(&d, "read_batch", json!({"calls":[{"id":"big","tool":"read_report","arguments":{"report_id":large.report_id}}]}),
            json!({"/result/isError":false,"/result/structuredContent/results/0/status":"deferred",
                "/result/structuredContent/outcome":"complete","/result/structuredContent/deferred_count":1,
                "/result/structuredContent/returned_count":0}), "end_turn").await;
        let (retained, filename, digest): (String, String, String) = s.read(|db| {
            Ok(db.query_row("SELECT id,filename,source_ref FROM large_outputs WHERE task_id='t' ORDER BY rowid DESC LIMIT 1",
                [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?)
        }).unwrap();
        let original =
            std::fs::read(s.key().directory().join("t/.native-output").join(&filename)).unwrap();
        assert_eq!(
            format!("{:x}", <sha2::Sha256 as sha2::Digest>::digest(&original)),
            digest
        );
        let full = std::str::from_utf8(&original).unwrap();
        assert!(original.len() > 6144);
        checked(&d, "read_large_output", json!({"large_output_id":retained}),
            json!({"/result/isError":false,"/result/structuredContent/complete":true,
                "/result/structuredContent/next_offset":null,"/result/structuredContent/chunk":full}), "end_turn").await;
        let retention_count = || {
            s.read(|db| {
                Ok(db.query_row(
                    "SELECT count(*) FROM large_outputs WHERE task_id='t'",
                    [],
                    |r| r.get::<_, i64>(0),
                )?)
            })
            .unwrap()
        };
        let before = retention_count();
        // Begin with the screenshot shape (a default-size retained read mixed
        // with another read), then consume each asserted byte cursor in order.
        use base64::Engine as _;
        for (page, bytes) in original.chunks(1536).enumerate() {
            let start = page * 1536;
            let end = start + bytes.len();
            let next = if end < original.len() {
                json!(end)
            } else {
                Value::Null
            };
            let (encoding, chunk) = match std::str::from_utf8(bytes) {
                Ok(text) => ("utf-8", text.to_owned()),
                Err(_) => (
                    "base64",
                    base64::engine::general_purpose::STANDARD.encode(bytes),
                ),
            };
            let mut args = json!({"large_output_id":retained,"offset":start});
            if page != 0 {
                args["limit"] = json!(1536);
            }
            checked(&d, "read_batch", json!({"calls":[
                {"id":"schema","tool":"tools_discover","arguments":{"name":"read_large_output"}},
                {"id":"page","tool":"read_large_output","arguments":args}]}),
                json!({"/result/isError":false,"/result/structuredContent/outcome":"complete",
                    "/result/structuredContent/deferred_count":0,"/result/structuredContent/returned_count":2,
                    "/result/structuredContent/results/0/id":"schema",
                    "/result/structuredContent/results/1/id":"page","/result/structuredContent/results/1/status":"ok",
                    "/result/structuredContent/results/1/result/large_output_id":retained,
                    "/result/structuredContent/results/1/result/offset":start,
                    "/result/structuredContent/results/1/result/next_offset":next,
                    "/result/structuredContent/results/1/result/complete":false,
                    "/result/structuredContent/results/1/result/integrity_verified":true,
                    "/result/structuredContent/results/1/result/byte_count":original.len(),
                    "/result/structuredContent/results/1/result/encoding":encoding,
                    "/result/structuredContent/results/1/result/chunk":chunk}), "end_turn").await;
        }
        assert_eq!(
            retention_count(),
            before,
            "continuations never spool a new result"
        );
        // An item error still makes the batch incomplete and an MCP error.
        checked(&d, "read_batch", json!({"calls":[{"id":"big","tool":"read_report","arguments":{"report_id":large.report_id}},
            {"id":"gone","tool":"read_report","arguments":{"report_id":"r_000000000000"}}]}),
            json!({"/result/isError":true,"/result/structuredContent/outcome":"incomplete",
                "/result/structuredContent/results/0/status":"deferred","/result/structuredContent/results/1/status":"error"}), "end_turn").await;
    }
    d.shutdown().await.unwrap();

    std::fs::create_dir_all(p.0.join("src")).unwrap();
    std::fs::write(p.0.join("src/file.txt"), "remove me").unwrap();
    let file_sha = format!("{:x}", <sha2::Sha256 as sha2::Digest>::digest(b"remove me"));
    use cortex_core::store::owner_file_leases as leases;
    let checkout = leases::Checkout::identify(&p.0).unwrap();
    let epoch = leases::EditorEpoch::new();
    let editor = leases::Editor {
        epoch: &epoch,
        session: "fixture-editor",
    };
    // Model an effect that reaches the gateway after a lease was granted,
    // independent of whether normal scheduler admission would have held it.
    std::fs::create_dir_all(p.0.join(".claude/skills")).unwrap();
    std::fs::create_dir_all(p.0.join(".agents/skills/lease-demo")).unwrap();
    std::fs::write(p.0.join(".agents/skills/lease-demo/SKILL.md"), "fixture").unwrap();
    let held = [
        "src/file.txt",
        "src/fenced-dir",
        ".claude/skills/lease-demo",
    ]
    .map(|p| leases::RelativePath::new(p).unwrap());
    let token = s
        .write(|db| {
            leases::activate_editor_tx(db, &epoch)?;
            held.iter()
                .map(|path| leases::acquire_tx(db, editor, &checkout, path))
                .collect::<cortex_core::CoreResult<Vec<_>>>()
        })
        .unwrap();
    s.write(|db| {
        db.execute("UPDATE runtime_tasks SET state='EXECUTING',revision=1 WHERE task_id='t'", [])?;
        db.execute("INSERT INTO runtime_nodes VALUES ('t',1,'n','worker-backend-dev','Work','[]','[\"src\",\".claude\",\".gitignore\"]','execution','running','a',NULL)", [])?;
        Ok(())
    })
    .unwrap();
    let w = h
        .dispatch(
            "t".into(),
            o.clone(),
            SessionRole::Worker {
                assignment: "a".into(),
            },
            p.route(),
        )
        .await
        .unwrap();
    checked(
        &w,
        "read_capsule",
        json!({}),
        json!({"/result/isError":false,
        "/result/structuredContent/recipient/role":"worker",
        "/result/structuredContent/recipient/assignment":"a"}),
        "end_turn",
    )
    .await;
    let fenced = [
        (
            "project_write",
            json!({"path":"src/file.txt","content":"bad","expected_sha256":file_sha,"request_key":"lease-write"}),
        ),
        (
            "project_edit",
            json!({"path":"src/file.txt","edits":[{"old_string":"remove me","new_string":"bad"}],"request_key":"lease-edit"}),
        ),
        (
            "project_delete",
            json!({"path":"src/file.txt","expected_sha256":file_sha,"request_key":"lease-delete"}),
        ),
        (
            "project_mkdir",
            json!({"path":"src/fenced-dir","request_key":"lease-mkdir"}),
        ),
        (
            "project_skill_link",
            json!({"action":"link","name":"lease-demo","request_key":"lease-link"}),
        ),
    ];
    for replay in [false, true] {
        if replay {
            s.write(|db| {
                for (path, token) in held.iter().zip(&token) {
                    leases::release_tx(db, editor, &checkout, path, token.expose())?;
                }
                Ok(())
            })
            .unwrap();
        }
        for (name, args) in &fenced {
            checked(&w, name, args.clone(), json!({
                "/result/isError":true,
                "/result/structuredContent/code":"owner_file_lease_held",
                "/result/structuredContent/hint":"The owner is editing this file in Code. Leave it unchanged and report the conflict. Read it again after the lease is released before making a new request."
            }), "end_turn").await;
        }
        assert_eq!(
            std::fs::read(p.0.join("src/file.txt")).unwrap(),
            b"remove me"
        );
        assert!(!p.0.join("src/fenced-dir").exists());
        assert!(!p.0.join(".claude/skills/lease-demo").exists());
    }
    checked(
        &w,
        "project_mkdir",
        json!({"path":"src/fenced-dir","request_key":"after-lease"}),
        json!({"/result/structuredContent/created":true}),
        "end_turn",
    )
    .await;

    // A fully rendered text page exceeds the batch inline bound: the batch trims the
    // page to fit inline and records only what it returned.
    let large_text = (0..5)
        .map(|n| format!("{n}:{}\n", "x".repeat(1400)))
        .collect::<String>();
    let large_path = "src/batch-coverage.txt";
    std::fs::write(p.0.join(large_path), &large_text).unwrap();
    let sha = format!(
        "{:x}",
        <sha2::Sha256 as sha2::Digest>::digest(large_text.as_bytes())
    );
    checked(
        &w,
        "read_batch",
        json!({"calls":[{"id":"file","tool":"project_read","arguments":{"path":large_path}}]}),
        json!({"/result/isError":false,"/result/structuredContent/results/0/status":"ok",
            "/result/structuredContent/results/0/result/read_coverage_complete":false}),
        "end_turn",
    )
    .await;
    let replacement = json!({"path":large_path,"content":"replacement\n","expected_sha256":sha});
    checked(
        &w,
        "project_write",
        replacement.clone(),
        json!({"/result/isError":true,"/result/structuredContent/error":"gateway_complete_read_required"}),
        "end_turn",
    )
    .await;
    checked(
        &w,
        "project_edit",
        json!({"path":large_path,"edits":[{"old_string":"no-such-text","new_string":"first:"}]}),
        json!({"/result/isError":true,"/result/structuredContent/code":"gateway_edit_not_found"}),
        "end_turn",
    )
    .await;
    assert_eq!(
        std::fs::read_to_string(p.0.join(large_path)).unwrap(),
        large_text
    );

    // The failed edit returned the current page, which already counts as a complete
    // read; further inline pages keep it complete and the replacement is allowed.
    for (offset, limit, complete) in [(1, 4, true), (5, 1, true)] {
        checked(
            &w,
            "read_batch",
            json!({"calls":[{"id":"file","tool":"project_read",
                "arguments":{"path":large_path,"offset":offset,"limit":limit}}]}),
            json!({"/result/isError":false,"/result/structuredContent/results/0/status":"ok",
                "/result/structuredContent/results/0/result/read_coverage_complete":complete}),
            "end_turn",
        )
        .await;
    }
    checked(
        &w,
        "project_write",
        replacement,
        json!({"/result/isError":false,"/result/structuredContent/drastic_shrink":true}),
        "end_turn",
    )
    .await;
    assert_eq!(
        std::fs::read_to_string(p.0.join(large_path)).unwrap(),
        "replacement\n"
    );

    // A multimodal item defers just the image, contributes no coverage, and keeps text.
    let image = b"\x89PNG\r\n\x1a\n";
    let image_path = "src/batch-coverage.png";
    std::fs::write(p.0.join(image_path), image).unwrap();
    checked(
        &w,
        "read_batch",
        json!({"calls":[{"id":"image","tool":"project_read","arguments":{"path":image_path}},
            {"id":"text","tool":"project_read","arguments":{"path":large_path}}]}),
        json!({"/result/isError":false,"/result/structuredContent/deferred_count":1,
            "/result/structuredContent/results/0/status":"deferred",
            "/result/structuredContent/results/0/reason":"image_requires_individual_read",
            "/result/structuredContent/results/0/result/mime":"image/png",
            "/result/structuredContent/results/0/result/size_bytes":image.len(),
            "/result/structuredContent/results/0/result/sha256":
                format!("{:x}", <sha2::Sha256 as sha2::Digest>::digest(image)),
            "/result/structuredContent/results/1/status":"ok"}),
        "end_turn",
    )
    .await;
    checked(
        &w,
        "project_write",
        json!({"path":image_path,"content":"replacement","expected_sha256":
            format!("{:x}", <sha2::Sha256 as sha2::Digest>::digest(image))}),
        json!({"/result/isError":true,"/result/structuredContent/error":"gateway_complete_read_required"}),
        "end_turn",
    )
    .await;
    assert_eq!(std::fs::read(p.0.join(image_path)).unwrap(), image);
    checked(
        &w,
        "project_read",
        json!({"path":image_path}),
        json!({"/result/isError":false,"/result/content/1/type":"image",
            "/result/structuredContent/read_coverage_complete":true}),
        "end_turn",
    )
    .await;

    // A coordinator-only tool stays a named authority refusal for a worker.
    checked(
        &w,
        "task_get_context",
        json!({}),
        json!({"/error/code":-32001,
        "/error/data/code":"tool_not_offered"}),
        "refusal",
    )
    .await;
    checked(
        &w,
        "project_mkdir",
        json!({"path":"src/new/deep"}),
        json!({"/result/isError":false,
        "/result/structuredContent/created":true}),
        "end_turn",
    )
    .await;
    assert!(p.0.join("src/new/deep").is_dir());
    checked(
        &w,
        "project_mkdir",
        json!({"path":"src/new/deep"}),
        json!({
        "/result/structuredContent/created":true}),
        "end_turn",
    )
    .await;
    checked(&w, "project_mkdir", json!({"path":"src/file.txt/child"}), json!({"/result/isError":true,
        "/result/structuredContent/code":"gateway_path_exists","/result/structuredContent/field":"path"}),
        "end_turn").await;
    checked(
        &w,
        "project_mkdir",
        json!({"path":"src/x","request_key":"mk"}),
        json!({"/result/isError":false}),
        "end_turn",
    )
    .await;
    checked(
        &w,
        "project_mkdir",
        json!({"path":"src/y","request_key":"mk"}),
        json!({"/result/isError":true,
        "/result/structuredContent/code":"request_key_conflict"}),
        "end_turn",
    )
    .await;
    checked(
        &w,
        "project_mkdir",
        json!({"path":".git/hooks"}),
        json!({"/result/isError":true,
        "/result/structuredContent/code":"private_or_invalid_path"}),
        "end_turn",
    )
    .await;
    checked(
        &w,
        "project_delete",
        json!({"path":"src/file.txt","expected_sha256":"0".repeat(64)}),
        json!({"/result/isError":true,"/result/structuredContent/code":"gateway_write_conflict",
            "/result/structuredContent/field":"expected_sha256"}),
        "end_turn",
    )
    .await;
    // Guarded without an owner card: the deletion is not confirmed and nothing is removed;
    // an identical keyless retry reuses that refusal instead of asking again.
    for _ in 0..2 {
        checked(
            &w,
            "project_delete",
            json!({"path":"src/file.txt","expected_sha256":file_sha}),
            json!({"/error/code":-32001,"/error/data/code":"deletion_not_confirmed"}),
            "refusal",
        )
        .await;
    }
    assert!(p.0.join("src/file.txt").is_file());
    // `.claude` is a rule path with no default protection: linking needs only a source.
    checked(
        &w,
        "project_skill_link",
        json!({"action":"link","name":"demo","request_key":"l0"}),
        json!({"/result/isError":true,"/result/structuredContent/code":"skill_source_missing",
            "/result/structuredContent/field":"name"}),
        "end_turn",
    )
    .await;
    std::fs::create_dir_all(p.0.join(".agents/skills/demo")).unwrap();
    std::fs::write(
        p.0.join(".agents/skills/demo/SKILL.md"),
        "---\nname: demo\ndescription: Demo.\n---\n",
    )
    .unwrap();
    checked(
        &w,
        "project_skill_link",
        json!({"action":"link","name":"demo","request_key":"l1"}),
        json!({"/result/isError":false,"/result/structuredContent/changed":true,
            "/result/structuredContent/path":".claude/skills/demo",
            "/result/structuredContent/target":"../../.agents/skills/demo",
            "/result/structuredContent/git/link_ignored":null}),
        "end_turn",
    )
    .await;
    assert_eq!(
        std::fs::read_link(p.0.join(".claude/skills/demo")).unwrap(),
        PathBuf::from("../../.agents/skills/demo")
    );
    checked(
        &w,
        "project_skill_link",
        json!({"action":"link","name":"demo","request_key":"l2"}),
        json!({"/result/structuredContent/changed":false}),
        "end_turn",
    )
    .await;
    std::fs::create_dir_all(p.0.join(".agents/skills/other")).unwrap();
    std::fs::write(p.0.join(".agents/skills/other/SKILL.md"), "# other\n").unwrap();
    std::os::unix::fs::symlink("elsewhere", p.0.join(".claude/skills/other")).unwrap();
    checked(
        &w,
        "project_skill_link",
        json!({"action":"link","name":"other","request_key":"o1"}),
        json!({"/result/isError":true,"/result/structuredContent/code":"skill_link_occupied",
            "/result/structuredContent/field":"replace_symlink_target"}),
        "end_turn",
    )
    .await;
    checked(&w, "project_skill_link", json!({"action":"link","name":"other","request_key":"o2","replace_symlink_target":"elsewhere"}),
        json!({"/error/code":-32001,"/error/data/code":"skill_link_replace_not_confirmed"}), "refusal").await;
    assert_eq!(
        std::fs::read_link(p.0.join(".claude/skills/other")).unwrap(),
        PathBuf::from("elsewhere")
    );
    checked(
        &w,
        "project_skill_link",
        json!({"action":"link","name":"Bad/Name","request_key":"b"}),
        json!({"/result/isError":true,"/result/structuredContent/code":"skill_link_name_invalid"}),
        "end_turn",
    )
    .await;
    checked(
        &w,
        "check_preflight",
        json!({"argv":["cortex-fixture-missing-program"]}),
        json!({"/result/isError":false,"/result/structuredContent/available":false,
            "/result/structuredContent/reason":"program_missing","/result/structuredContent/evidence":false}),
        "end_turn",
    )
    .await;
    // A batched worker question keeps each member's topic label with that question.
    consult_worker_question(&p, &h, &o, "t", checked(
        &w,
        "ask_question",
        json!({"request_key":"topics","questions":[
        {"question":"Run paid checks?","recommended":2,"options":["Yes","No"],"topic":"Paid checks"},
        {"question":"Which size?","recommended":1,"options":["Small","Large"]}]}),
        json!({"/result/isError":false,"/result/structuredContent/questions/0/topic":"Paid checks",
            "/result/structuredContent/questions/0/recommended":2,
            "/result/structuredContent/questions/1/recommended":1,
            "/result/structuredContent/questions/1/question":"Which size?"}),
        "end_turn",
    ))
    .await;
    let topic_kept = s.read(|db| Ok(db.query_row(
        "SELECT count(*) FROM runtime_events WHERE task_id='t' AND payload_json LIKE '%\"topic\":\"Paid checks\"%'", [], |r| r.get::<_, i64>(0))?)).unwrap();
    assert!(topic_kept >= 1, "the wait record keeps the topic");
    w.shutdown().await.unwrap();

    // Auto deletes without asking the owner.
    s.write(|db| {
        db.execute("INSERT INTO runtime_nodes VALUES ('t',1,'n2','worker-backend-dev','More work','[]','[\"src\",\".claude\",\".gitignore\"]','execution','running','b',NULL)", [])?;
        cortex_core::access::switch_tx(db, "t", "auto", "fixture", "acp_set_mode")
    })
    .unwrap();
    let w = h
        .dispatch(
            "t".into(),
            o.clone(),
            SessionRole::Worker {
                assignment: "b".into(),
            },
            p.route(),
        )
        .await
        .unwrap();
    // With no owner client connected the deletion still runs. Replacement cards stay answered by Auto.
    checked(
        &w,
        "project_delete",
        json!({"path":"src/file.txt","expected_sha256":file_sha,"request_key":"del"}),
        json!({"/result/isError":false,"/result/structuredContent/deleted":true}),
        "end_turn",
    )
    .await;
    assert!(!p.0.join("src/file.txt").exists());
    std::fs::write(p.0.join(".gitignore"), "target/\n").unwrap();
    let ignore_sha = format!("{:x}", <sha2::Sha256 as sha2::Digest>::digest(b"target/\n"));
    // Root .gitignore deletion preserves the channel's store exclusion.
    checked(
        &w,
        "project_delete",
        json!({"path":".gitignore","expected_sha256":ignore_sha}),
        json!({"/result/isError":false,"/result/structuredContent/deleted":false,
            "/result/structuredContent/gitignore_guard":true}),
        "end_turn",
    )
    .await;
    assert_eq!(
        std::fs::read_to_string(p.0.join(".gitignore")).unwrap(),
        "/.cortex-dev/\n"
    );
    checked(&w, "project_skill_link", json!({"action":"link","name":"other","request_key":"o3","replace_symlink_target":"elsewhere"}),
        json!({"/result/isError":false,"/result/structuredContent/changed":true,
            "/result/structuredContent/previous/target":"elsewhere"}), "end_turn").await;
    checked(
        &w,
        "project_skill_link",
        json!({"action":"unlink","name":"demo","request_key":"u1"}),
        json!({"/result/structuredContent/changed":true}),
        "end_turn",
    )
    .await;
    assert!(!p.0.join(".claude/skills/demo").exists());
    assert!(p.0.join(".agents/skills/demo/SKILL.md").is_file());
    w.shutdown().await.unwrap();
    close(h).await;
}
async fn linked_checkout_command_journey() {
    let scratch = Project::new();
    let p = Project::new_at(&scratch.0, "logical");
    let trees = Project::new_at(&scratch.0, "checkouts");
    let state = Project::new_at(&scratch.0, "state");
    let home = Project::new_at(&scratch.0, "engine-home");
    std::fs::create_dir(home.0.join(".claude")).unwrap();
    let git = |argv: &[&str]| {
        let out = std::process::Command::new("/usr/bin/git")
            .args(argv)
            .current_dir(&p.0)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{argv:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    git(&["init", "-q"]);
    std::fs::write(p.0.join("fixture.txt"), "checkout bytes\n").unwrap();
    git(&["add", "fixture.txt"]);
    git(&[
        "-c",
        "user.name=Fixture",
        "-c",
        "user.email=fixture@example.invalid",
        "commit",
        "-qm",
        "base",
    ]);
    let store = Store::open(p.key(), OpenMode::Initialize).unwrap();
    store
        .write(|db| {
            db.execute(
                "INSERT INTO workspace_projects VALUES ('p',?,'owner','now',1)",
                [p.0.to_str()],
            )?;
            Ok(())
        })
        .unwrap();
    let make = |id: &str| {
        use cortex_core::workspace::{create_draft, start_native_worktree, worktrees::resolve};
        let draft = create_draft(&store, "p", "owner", &json!({
            "protocol":{"major":1,"minor":8},"requestId":format!("draft-{id}"),"projectId":"p",
            "actorId":"owner","operation":"tasks.create","target":"p","expectedVersion":"0","ownerEpoch":null,
            "payload":{"description":format!("Linked task {id}"),"checkout":{"kind":"worktree"}}
        })).unwrap();
        let started = start_native_worktree(
            &store,
            "p",
            "owner",
            &json!({
                "protocol":{"major":1,"minor":8},"requestId":format!("start-{id}"),"projectId":"p",
                "actorId":"owner","operation":"tasks.start","target":draft.receipt["target"],
                "expectedVersion":"1","ownerEpoch":null,"payload":{}
            }),
            &trees.0,
        )
        .unwrap();
        let task = started["task"].as_str().unwrap().to_owned();
        let owner = cortex_core::ownership::OwnerEpoch {
            owner: "owner".into(),
            epoch: started["owner"]["epoch"].as_i64().unwrap(),
        };
        let checkout = resolve(&store, &task, &owner).unwrap().worktree.unwrap();
        (task, owner, checkout)
    };
    let (task, owner, checkout) = make("writer");
    let (sibling_task, sibling_owner, sibling) = make("sibling");
    let assignment = store.write(|db| {
        db.execute("UPDATE runtime_tasks SET state='EXECUTING', revision=1 WHERE task_id IN (?,?)", (&task,&sibling_task))?;
        for id in [&task, &sibling_task] {
            db.execute("INSERT INTO runtime_nodes VALUES (?,1,'writer','worker-backend-dev','Work','[]','[\"fixture.txt\"]','execution','pending',NULL,NULL)", [id])?;
        }
        let policy = cortex_core::scheduler::policy::NativePolicy::default();
        let first = cortex_core::scheduler::claim_ready_tx(db, &task, &owner, "fixture", &policy)?;
        let second = cortex_core::scheduler::claim_ready_tx(db, &sibling_task, &sibling_owner, "fixture", &policy)?;
        assert_eq!(first.len(), 1);
        assert_eq!(second.len(), 1);
        cortex_core::access::switch_tx(db, &task, "development", "fixture", "acp_set_mode")?;
        Ok(first.into_iter().next().unwrap())
    }).unwrap();
    drop(store);
    std::fs::write(p.0.join("fixture.txt"), "main bytes\n").unwrap();
    std::fs::create_dir_all(p.0.join("docs/tmp")).unwrap();
    std::fs::write(p.0.join("docs/tmp/doc.txt"), "host doc\n").unwrap();
    let subdir = checkout.path.join("sub");
    std::fs::create_dir(&subdir).unwrap();
    let key = p.key();
    let state_path = state.0.clone();
    let host = tokio::task::spawn_blocking(move || {
        NativeHost::open_workspace(key, Default::default(), state_path)
    })
    .await
    .unwrap()
    .unwrap();
    let mut route = p.legacy_route();
    route.launch.native_home = home.0.clone();
    route.launch.credential_directory = home.0.join(".claude");
    route
        .launch
        .base_environment
        .insert("PATH".into(), "/usr/bin:/bin".into());
    let driver = host
        .dispatch(
            task.clone(),
            owner.clone(),
            SessionRole::Worker { assignment },
            route.clone(),
        )
        .await
        .unwrap();
    async fn probe(
        driver: &workspace_service::native_sessions::SessionDriver,
        name: &str,
        args: Value,
        expected: Value,
    ) {
        let key = args["request_key"].as_str().unwrap_or("-").to_owned();
        let prompt = format!(
            "call:{}",
            json!({"name":name,"arguments":args,"__fixture_expect":expected})
        );
        tokio::time::timeout(Duration::from_secs(20), driver.prompt(&prompt))
            .await
            .unwrap_or_else(|_| panic!("{name} {key} did not settle"))
            .unwrap_or_else(|e| panic!("{name} {key}: {e:?}"));
    }
    probe(
        &driver,
        "project_read",
        json!({"path":"fixture.txt","line_numbers":false}),
        json!({"/result/structuredContent/content":"checkout bytes\n"}),
    )
    .await;
    let main_only = p.0.join("main-only");
    std::fs::write(&main_only, "#!/bin/sh\nexit 0\n").unwrap();
    std::fs::set_permissions(
        &main_only,
        std::os::unix::fs::PermissionsExt::from_mode(0o755),
    )
    .unwrap();
    probe(&driver, "check_preflight", json!({"argv":["/usr/bin/git","diff","--check","HEAD"]}),
        json!({"/result/structuredContent/available":true,"/result/structuredContent/evidence":false})).await;
    probe(&driver, "check_preflight", json!({"argv":[main_only]}),
        json!({"/result/structuredContent/available":true,"/result/structuredContent/evidence":false})).await;
    probe(&driver, "check_preflight", json!({"argv":[p.0.join("absent-program")]}),
        json!({"/result/structuredContent/available":false,"/result/structuredContent/reason":"program_missing"})).await;
    probe(&driver, "command_run", json!({"argv":["/usr/bin/pwd"],"request_key":"linked-pwd"}),
        json!({"/result/structuredContent/exit_code":0,"/result/structuredContent/cwd":checkout.path,
            "/result/structuredContent/output":format!("{}\n",checkout.path.display()),
            "/result/structuredContent/checkout/id":checkout.id,"/result/structuredContent/checkout/owner_epoch":owner.epoch,
            "/result/structuredContent/profile":"worktree_read_only"})).await;
    probe(&driver, "command_run", json!({"argv":["/usr/bin/bash","-ec",r#"
        [ "$(pwd -P)" = "$1" ]
        [ "$(cat ../fixture.txt)" = "checkout bytes" ]
        [ "$(cat "$2/docs/tmp/doc.txt")" = "host doc" ] && [ "$(cat "$2/fixture.txt")" = "main bytes" ]
        [ -f "$3/fixture.txt" ] && [ -r /etc/hostname ] && ! (printf bad > "$3/fixture.txt")
        ! (printf bad > "$2/.cortex-dev/probe") && ! (printf bad > "$2/.cortex/probe")
        ! (printf bad > "$2/fixture.txt") && ! (printf bad > "$2/docs/tmp/new.txt")
        ! (printf bad > ../fixture.txt) && ! (printf bad > ../.git)
        printf done > "$TMPDIR/only-here"
    "#,"check",subdir,p.0,sibling.path],"cwd":subdir,"request_key":"linked-boundary"}),
        json!({"/result/structuredContent/exit_code":0,"/result/structuredContent/cwd":subdir,
            "/result/structuredContent/checkout/id":checkout.id})).await;
    for (name, args, error) in [
        (
            "command_run",
            json!({"argv":["/usr/bin/true"],"cwd":p.0,"request_key":"main-cwd"}),
            "worktree_command_cwd_refused",
        ),
        (
            "command_run",
            json!({"argv":["/usr/bin/true"],"cwd":sibling.path,"request_key":"sibling-cwd"}),
            "worktree_command_cwd_refused",
        ),
        (
            "command_run",
            json!({"argv":["sudo","/usr/bin/true"],"request_key":"sudo"}),
            "worktree_host_effect_unavailable",
        ),
        (
            "outside_write",
            json!({"path":p.0.join("docs/tmp/new.txt"),"content":"x","request_key":"outside-write"}),
            "worktree_host_effect_unavailable",
        ),
    ] {
        probe(
            &driver,
            name,
            args,
            json!({"/result/isError":true,"/result/structuredContent/code":error}),
        )
        .await;
    }
    probe(
        &driver,
        "project_read",
        json!({"path":p.0.join("docs/tmp/doc.txt"),"line_numbers":false}),
        json!({"/result/structuredContent/content":"host doc\n"}),
    )
    .await;
    probe(
        &driver,
        "project_read",
        json!({"path":p.0.join("docs/tmp")}),
        json!({"/result/structuredContent/entries/0":"doc.txt"}),
    )
    .await;
    // Auto: the owner's outside command runs on the host as the owner.
    p.store()
        .write(|db| {
            cortex_core::access::switch_tx(db, &task, "auto", "fixture-auto", "acp_set_mode")
        })
        .unwrap();
    probe(&driver, "outside_command", json!({"argv":["/usr/bin/cat","docs/tmp/doc.txt"],"cwd":p.0,"request_key":"outside-read"}),
        json!({"/result/structuredContent/exit_code":0,"/result/structuredContent/output":"host doc\n"})).await;
    // Use a harmless administrative command fixture. It only writes a marker.
    // Auto authorizes it directly. Guarded requests consent for each host command.
    let admin_dir = p.0.join("admin-fixture");
    std::fs::create_dir(&admin_dir).unwrap();
    let marker = admin_dir.join("ran");
    let admin_program = admin_dir.join("systemctl");
    std::fs::write(
        &admin_program,
        format!("#!/bin/sh\nprintf ran > '{}'\n", marker.display()),
    )
    .unwrap();
    std::fs::set_permissions(
        &admin_program,
        std::os::unix::fs::PermissionsExt::from_mode(0o755),
    )
    .unwrap();
    let execution = p
        .store()
        .read(|db| {
            Ok(db.query_row(
                "SELECT execution_id FROM workspace_executions WHERE runtime_task_id=?",
                [&task],
                |r| r.get::<_, String>(0),
            )?)
        })
        .unwrap();
    let session = p
        .store()
        .read(|db| {
            Ok(db.query_row(
                "SELECT session_id FROM acp_host_sessions WHERE task_id=?",
                [&task],
                |r| r.get::<_, String>(0),
            )?)
        })
        .unwrap();
    let admin_store = p.store();
    probe(
        &driver,
        "outside_command",
        json!({
            "argv":[admin_program,"restart","fixture"],"cwd":p.0,"request_key":"admin-auto"
        }),
        json!({"/result/structuredContent/exit_code":0}),
    )
    .await;
    assert_eq!(std::fs::read_to_string(&marker).unwrap(), "ran");
    std::fs::remove_file(&marker).unwrap();
    let settled = admin_store.read(|db| {
        let raw: String = db.query_row(
            "SELECT payload_json FROM runtime_events WHERE task_id=? AND type='NATIVE_OUTSIDE_SETTLED'
             AND json_extract(payload_json,'$.request_key')='admin-auto'",
            [&task], |r| r.get(0),
        )?;
        Ok(serde_json::from_str::<Value>(&raw)?)
    }).unwrap();
    assert_eq!(settled["request_key"], "admin-auto");
    assert_eq!(settled["rule"], "administrative_command");
    assert_eq!(settled["allowed"], true);
    assert_eq!(settled["mode"], "auto");
    assert_eq!(settled["decider"], "mode:auto");
    let items = cortex_core::workspace::control::decisions(
        &admin_store,
        "p",
        "owner",
        &json!({
            "operation":"decisions.list","target":execution,"limit":100,
        }),
    )
    .unwrap();
    assert!(
        items["items"].as_array().unwrap().is_empty(),
        "Auto raised a permission card"
    );
    admin_store
        .write(|db| {
            cortex_core::access::switch_tx(db, &task, "guarded", "fixture-guarded", "acp_set_mode")
        })
        .unwrap();
    async fn answer_admin(
        store: &Store,
        execution: &str,
        session: &str,
        request_id: &str,
        label: &str,
    ) {
        use cortex_core::workspace::control;
        let item = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let items = control::decisions(
                    store,
                    "p",
                    "owner",
                    &json!({
                        "operation":"decisions.list","target":execution,"limit":100,
                    }),
                )
                .unwrap()["items"]
                    .as_array()
                    .cloned()
                    .unwrap_or_default();
                if let Some(item) = items
                    .into_iter()
                    .find(|d| d["status"] == "pending" && d["kind"] == "permission")
                {
                    break item;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap_or_else(|_| {
            panic!(
                "administrative permission card did not open: {:?}",
                control::decisions(
                    store,
                    "p",
                    "owner",
                    &json!({"operation":"decisions.list","target":execution,"limit":100})
                )
            )
        });
        assert_eq!(item["permission"]["operation"], "run");
        assert_eq!(item["permission"]["access"], "guarded");
        assert!(!item["prompt"].as_str().unwrap().is_empty());
        assert_eq!(item["permission"]["rule"], "outside_command");
        let option = item["options"]
            .as_array()
            .unwrap()
            .iter()
            .find(|o| o["label"] == label)
            .unwrap()["optionId"]
            .clone();
        control::answer(store, "p", "owner", &json!({
            "protocol":{"major":1,"minor":8},"projectId":"p","actorId":"owner",
            "requestId":request_id,"operation":"decisions.answer","target":item["decisionId"],
            "expectedVersion":item["version"],"ownerEpoch":item["ownerEpoch"],
            "payload":{"executionId":execution,"acpSessionId":session,"batchId":null,"answers":[{
                "decisionId":item["decisionId"],"questionId":item["questionId"],"expectedVersion":item["version"],"optionId":option,"text":null,
            }]}
        })).unwrap();
    }
    let denied_call = call(
        "outside_command",
        json!({
            "argv":[admin_program,"restart","fixture"],"cwd":p.0,"request_key":"admin-deny"
        }),
    );
    let denied = driver.prompt(&denied_call);
    let deny_answer = answer_admin(
        &admin_store,
        &execution,
        &session,
        "admin-deny-answer",
        "Deny",
    );
    let (denied, ()) = tokio::join!(denied, deny_answer);
    assert_eq!(denied.unwrap().stop_reason, "end_turn");
    assert!(!marker.exists(), "denied administrative command ran");
    let allowed_call = call(
        "outside_command",
        json!({
            "argv":[admin_program,"restart","fixture"],"cwd":p.0,"request_key":"admin-allow"
        }),
    );
    let allowed = driver.prompt(&allowed_call);
    let allow_answer = answer_admin(
        &admin_store,
        &execution,
        &session,
        "admin-allow-answer",
        "Allow once",
    );
    let (allowed, ()) = tokio::join!(allowed, allow_answer);
    assert_eq!(allowed.unwrap().stop_reason, "end_turn");
    assert_eq!(std::fs::read_to_string(&marker).unwrap(), "ran");
    std::fs::remove_file(&marker).unwrap();
    let allowed_again_call = call(
        "outside_command",
        json!({
            "argv":[admin_program,"restart","fixture"],"cwd":p.0,"request_key":"admin-allow-again"
        }),
    );
    let allowed_again = driver.prompt(&allowed_again_call);
    let allow_again_answer = answer_admin(
        &admin_store,
        &execution,
        &session,
        "admin-allow-again-answer",
        "Deny",
    );
    let (allowed_again, ()) = tokio::join!(allowed_again, allow_again_answer);
    assert_eq!(allowed_again.unwrap().stop_reason, "end_turn");
    assert!(!marker.exists(), "Allow once token was reused");
    p.store()
        .write(|db| {
            cortex_core::access::switch_tx(
                db,
                &task,
                "development",
                "fixture-dev-again",
                "acp_set_mode",
            )
        })
        .unwrap();
    probe(&driver, "project_git", json!({"kind":"status","request_key":"linked-git"}),
        json!({"/result/structuredContent/exit_code":0,"/result/structuredContent/cwd":checkout.path,
            "/result/structuredContent/checkout/id":checkout.id})).await;
    for (kind, extra) in [
        ("log", json!({})),
        ("show", json!({"rev":"HEAD"})),
        ("cat_file", json!({"rev":"HEAD","path":"fixture.txt"})),
        ("ls_files", json!({})),
        ("blame", json!({"path":"fixture.txt"})),
    ] {
        let mut a = json!({"kind":kind,"request_key":format!("linked-git-{kind}")});
        a.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        probe(
            &driver,
            "project_git",
            a,
            json!({"/result/structuredContent/exit_code":0,
            "/result/structuredContent/checkout/id":checkout.id}),
        )
        .await;
    }
    // The shell above only inspects the view, so it must not count as a
    // nontrivial check. Use a real Git check to exercise work-set evidence.
    probe(
        &driver,
        "command_run",
        json!({"argv":["/usr/bin/git","diff","--check","HEAD"],
        "cwd":subdir,"request_key":"linked-check"}),
        json!({"/result/structuredContent/exit_code":0,"/result/structuredContent/cwd":subdir,
            "/result/structuredContent/checkout/id":checkout.id}),
    )
    .await;
    let store = p.store();
    let binding = store.read(|db| {
        let raw: String = db.query_row("SELECT result_json FROM runtime_requests WHERE task_id=? AND request_key='linked-check'", [&task], |r|r.get(0))?;
        let run: Value = serde_json::from_str(&raw)?;
        assert_eq!(run["checkout"]["root"], json!(checkout.path));
        assert_eq!(run["cwd"], json!(subdir));
        Ok(run)
    }).unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let record = store
            .read(|db| {
                cortex_core::lifecycle::worker_checks::work_set_record(
                    db,
                    &task,
                    binding["tool_call_ref"].as_str().unwrap(),
                )
            })
            .unwrap();
        if let Some(record) = record {
            assert_eq!(record["checkout"], binding["checkout"]);
            assert_eq!(record["cwd"], binding["cwd"]);
            // Main deliberately has different bytes at the same relative path.
            // Compute the expected work-set witness from the fixture's Git file.
            use sha2::{Digest, Sha256};
            let leaf = Sha256::digest(b"checkout bytes\n");
            let expected = Sha256::digest(format!(
                "cortex-work-set-v1\nfixture.txt\n\0fixture.txt\0file:644:{leaf:x}\n"
            ));
            assert_eq!(record["end_digest"], format!("{expected:x}"));
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "no retained work-set observation"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    driver.shutdown().await.unwrap();
    assert_eq!(
        std::fs::read_to_string(p.0.join("fixture.txt")).unwrap(),
        "main bytes\n"
    );
    assert_eq!(
        std::fs::read_to_string(checkout.path.join("fixture.txt")).unwrap(),
        "checkout bytes\n"
    );
    assert_eq!(
        std::fs::read_to_string(sibling.path.join("fixture.txt")).unwrap(),
        "checkout bytes\n"
    );

    let reader = store
        .write(|db| {
            db.execute(
                "UPDATE runtime_nodes SET role='worker-explorer' WHERE task_id=?",
                [&sibling_task],
            )?;
            cortex_core::access::switch_tx(
                db,
                &sibling_task,
                "auto",
                "fixture-auto",
                "acp_set_mode",
            )?;
            Ok(db.query_row(
                "SELECT assignment_ref FROM runtime_nodes WHERE task_id=?",
                [&sibling_task],
                |r| r.get(0),
            )?)
        })
        .unwrap();
    let reader = host
        .dispatch(
            sibling_task,
            sibling_owner,
            SessionRole::Worker { assignment: reader },
            route,
        )
        .await
        .unwrap();
    // Install a locked local dependency with no registry, credentials or lifecycle scripts.
    let dependency = sibling.path.join("fixture-dep");
    std::fs::create_dir(&dependency).unwrap();
    std::fs::write(
        dependency.join("package.json"),
        r#"{"name":"fixture-dep","version":"1.0.0"}"#,
    )
    .unwrap();
    std::fs::write(
        sibling.path.join("package.json"),
        r#"{"name":"fixture","dependencies":{"fixture-dep":"file:fixture-dep"}}"#,
    )
    .unwrap();
    std::fs::write(sibling.path.join("package-lock.json"), r#"{"name":"fixture","lockfileVersion":3,"packages":{"":{"name":"fixture","dependencies":{"fixture-dep":"file:fixture-dep"}},"fixture-dep":{"version":"1.0.0"},"node_modules/fixture-dep":{"resolved":"fixture-dep","link":true}}}"#).unwrap();
    probe(&reader, "command_run", json!({"argv":["/bin/sh","-ec",
        r#"printf '%s' "$CORTEX_COMMAND_TMPDIR" > scratch-path; npm ci --offline --ignore-scripts --no-audit --no-fund --cache "$CORTEX_COMMAND_TMPDIR/npm" > "$CORTEX_COMMAND_TMPDIR/install.log"; test -f node_modules/fixture-dep/package.json"#],
        "request_key":"reader-install"}), json!({"/result/structuredContent/exit_code":0})).await;
    assert!(sibling
        .path
        .join("node_modules/fixture-dep/package.json")
        .is_file());
    let scratch_path = std::fs::read_to_string(sibling.path.join("scratch-path")).unwrap();
    assert!(!scratch_path.is_empty() && !std::path::Path::new(&scratch_path).exists());
    reader.shutdown().await.unwrap();
}

// The sudo shims use a filesystem socket in XDG_RUNTIME_DIR. Keep it in the
// hermetic runtime directory even when TMPDIR makes its normal address too
// long. The fixture's child processes also need to resolve the short path.
fn short_askpass_runtime() -> Option<std::fs::File> {
    use std::os::fd::AsRawFd;

    let dir = PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR")?);
    if !dir.parent().is_some_and(hermetic::is_private_home)
        || dir
            .join("cw-askpass-0123456789abcdef/socket")
            .as_os_str()
            .len()
            < 108
    {
        return None;
    }
    let runtime = std::fs::File::open(dir).unwrap();
    std::env::set_var(
        "XDG_RUNTIME_DIR",
        format!("/proc/{}/fd/{}", std::process::id(), runtime.as_raw_fd()),
    );
    Some(runtime)
}

fn main() {
    if std::env::args().nth(1).as_deref()
        == Some(workspace_service::native_command_credential::PAYLOAD)
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata("/proc/self/fd/0")
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        std::fs::write(
            "credential-fixture-cgroup",
            std::fs::read("/proc/self/cgroup").unwrap(),
        )
        .unwrap();
        std::process::exit(
            workspace_service::native_command_credential::dispatch_payload(
                &std::env::args().nth(2).unwrap(),
            ),
        );
    }
    // The askpass helper and the sudo shim of host commands are this executable too.
    workspace_service::native_askpass::dispatch();
    if std::env::args().nth(1).as_deref()
        == Some(workspace_service::native_command_supervisor::MODE)
    {
        std::process::exit(
            if workspace_service::native_command_supervisor::run().is_ok() {
                0
            } else {
                1
            },
        );
    }
    // Test-only verification command: succeeds after the given milliseconds.
    if std::env::args().nth(1).as_deref() == Some("sleep-ms") {
        let ms = std::env::args()
            .nth(2)
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);
        std::thread::sleep(Duration::from_millis(ms));
        return;
    }
    if std::env::args().nth(1).as_deref() == Some("external-fixture") {
        external_fixture();
        return;
    }
    // A contained server that refuses to start after its own startup checks.
    if std::env::args().nth(1).as_deref() == Some("external-exit") {
        eprintln!(
            "endpoint refused: {}",
            std::env::var("EXIT_PRIVATE_DETAIL").unwrap()
        );
        std::fs::write(std::env::var("EXIT_MARKER").unwrap(), "exited").unwrap();
        std::process::exit(3);
    }
    let mode = std::env::args().nth(1).unwrap_or_default();
    if ["native-host", "mcp-host", "external-fixture"].contains(&mode.as_str())
        || mode.starts_with('/')
    {
        peer::main();
        return;
    }
    if mode == "bundled-mcp-restart" {
        bundled_mcp_restart::run();
        return;
    }
    if mode == "admission-caller-loss" {
        std::env::set_var(
            "CORTEX_RESOURCE_NAMESPACE",
            format!("admission.{}", std::process::id()),
        );
    }
    let _askpass_runtime = short_askpass_runtime();
    let containment = matches!(
        mode.as_str(),
        "broker-command-acceptance" | "managed-command-acceptance"
    )
    .then(command_acceptance::Inputs::new);
    let mut filter_unmatched = false;
    tokio::runtime::Runtime::new().unwrap().block_on(async {
        if mode == "qa-handoff" {
            tokio::time::timeout(Duration::from_secs(45), qa_handoff::run()).await.expect("QA handoff scenario exceeded deadline");
            println!("QA handoff through scripted ACP peers passed");
            return;
        }
        if mode == "plan-missing-piece" {
            tokio::time::timeout(Duration::from_secs(60), plan_missing_piece_returns_located_refusal_through_gateway()).await.expect("plan missing piece scenario exceeded deadline");
            return;
        }
        if mode == "question-narration" {
            tokio::time::timeout(
                Duration::from_secs(60),
                native_workspace_binding_projects_activity_and_scoped_skills(),
            )
            .await
            .expect("question narration scenario exceeded deadline");
            println!("question publication, post-question progress and recovery passed");
            return;
        }
        #[cfg(feature = "test-observations")]
        if mode == "outside-restart-child" {
            let phase = std::env::args().nth(2).unwrap();
            let base = PathBuf::from(std::env::args_os().nth(3).unwrap());
            outside_restart::child(&phase, &base).await;
            return;
        }
        #[cfg(feature = "test-observations")]
        if mode == "outside-restart" {
            tokio::time::timeout(Duration::from_secs(100), outside_restart::run()).await
                .expect("outside restart scenario exceeded deadline");
            println!("outside restart: dispatch, intent, process, settlement, response and confirmation survived two restarts");
            return;
        }
        if mode == "credential-publication" {
            assert!(tokio::time::timeout(Duration::from_secs(150),plain_folder_work(None)).await.unwrap());
            println!("clean plan, worker report, independent review and verification reached COMPLETED; contaminated submissions refused");
            return;
        }
        if mode == "credential-restart-child" {
            credential_restart_child().await;
            println!("restarted host refused the credential and accepted ordinary fixed and regex searches");
            return;
        }
        if mode == "trusted-credential" {
            tokio::time::timeout(Duration::from_secs(60), trusted_credential_check())
                .await
                .unwrap();
            return;
        }
        if mode == "outside-revoke" {
            tokio::time::timeout(Duration::from_secs(60), outside_command_stops_when_authority_is_lost())
                .await
                .expect("outside revoke scenario exceeded deadline");
            println!("outside command stops when its authority is lost");
            return;
        }
        if mode == "outside-tool-path" {
            tokio::time::timeout(Duration::from_secs(60), outside_tool_path()).await.unwrap();
            println!("outside command tool search path and exec failure passed");
            return;
        }
        if mode == "host-access" {
            tokio::time::timeout(
                Duration::from_secs(60),
                host_access_requires_owner_only_when_mode_requires_it(),
            )
            .await
            .expect("host access scenario exceeded deadline");
            println!("host access: consent and single-execution receipts passed");
            return;
        }
        if mode == "timing" {
            tokio::time::timeout(Duration::from_secs(30), timing_records_native_launch_and_dispatched_planning_turn())
                .await.expect("native timing scenario exceeded deadline");
            return;
        }
        if mode == "linked-checkout-command" {
            tokio::time::timeout(Duration::from_secs(90), linked_checkout_command_journey())
                .await.expect("linked checkout journey exceeded deadline");
            println!("linked checkout: supervised cwd, mounts, work-set receipts and refusals passed");
            return;
        }
        if mode == "owner-decision" || mode.is_empty() {
            let started = std::time::Instant::now();
            let result = tokio::time::timeout(
                Duration::from_secs(60),
                coordinator_owner_decision_tools_bind_the_exact_failed_worker(),
            )
            .await;
            eprintln!(
                "native session case elapsed: owner decision ({} ms)",
                started.elapsed().as_millis()
            );
            result.expect("owner decision fixture exceeded deadline");
            println!("owner decision: authenticated coordinator retry, localized questions and exact owner answers passed");
            if !mode.is_empty() { return; }
        }
        if mode == "coordinator-session-resume" || mode.starts_with("coordinator-session-resume-") {
            async fn bounded(name: &str, case: impl std::future::Future<Output = ()>) {
                let started = std::time::Instant::now();
                eprintln!("coordinator resume {name} started");
                tokio::time::timeout(Duration::from_secs(30), case)
                    .await.unwrap_or_else(|_| panic!("coordinator resume {name} exceeded 30 seconds"));
                eprintln!("coordinator resume {name} finished in {:?}", started.elapsed());
            }
            let selected = mode.strip_prefix("coordinator-session-resume-");
            for name in ["ok", "missing", "transient", "recovery", "results"] {
                if selected.is_some_and(|filter| filter != name) {
                    continue;
                }
                match name {
                    "results" => bounded(name, worker_reports_continue_the_main_session_one_page_at_a_time()).await,
                    "recovery" => bounded(name, technical_recovery_shares_history_but_only_its_decision_is_offered()).await,
                    _ => bounded(name, coordinator_session_after_pause_and_host_restart(name)).await,
                }
            }
            assert!(selected.is_none_or(|name| matches!(name, "ok"|"missing"|"transient"|"recovery"|"results")), "unknown coordinator resume scenario");
            return;
        }
        if mode == "session-resume" {
            tokio::time::timeout(Duration::from_secs(90), worker_attempts_continue_the_saved_engine_session_when_it_is_safe())
                .await.expect("session resume scenario exceeded deadline");
            println!("session resume: retry, repair and next-node continuation, fallbacks and replay safety passed");
            return;
        }
        if mode == "worker-question" {
            tokio::time::timeout(Duration::from_secs(30), worker_question_answer_exact_delivery_and_native_denial())
                .await.expect("worker question fixture exceeded deadline");
            tokio::time::timeout(Duration::from_secs(30), russian_worker_question_falls_back_to_original_batch())
                .await.expect("worker question translation fallback fixture exceeded deadline");
            println!("worker question recommendation, answer delivery and native denial passed");
            return;
        }
        if mode == "prompt-usage" {
            tokio::time::timeout(
                Duration::from_secs(30),
                prompt_usage_follows_real_native_dispatches(),
            )
            .await
            .expect("prompt usage fixture exceeded deadline");
            println!("native prompt usage: dispatch, settle, failure and result teardown passed");
            return;
        }
        if mode == "invalid-launch" {
            tokio::time::timeout(Duration::from_secs(20), launch_refusal_before_spawn_is_a_confirmed_absence())
                .await
                .expect("invalid launch fixture exceeded deadline");
            println!("invalid launch diagnostic and process settlement passed");
            return;
        }
        if mode == "verifier-command-acceptance" {
            let inputs = command_acceptance::VerifierInputs::new();
            tokio::time::timeout(
                Duration::from_secs(120),
                native_plan_review_verification_journey(false, false, false, false, Some(&inputs)),
            )
            .await
            .expect("live verifier acceptance exceeded deadline");
            return;
        }
        if let Some(inputs) = &containment {
            tokio::time::timeout(Duration::from_secs(120), async {
                match mode.as_str() {
                    "broker-command-acceptance" => command_acceptance::contained(inputs, false).await,
                    "managed-command-acceptance" => command_acceptance::contained(inputs, true).await,
                    _ => unreachable!(),
                }
            })
            .await
            .expect("command containment acceptance exceeded deadline");
            return;
        }
        if matches!(
            mode.as_str(),
            "command-role-live" | "command-role-denials"
        ) {
            tokio::time::timeout(
                Duration::from_secs(120),
                command_acceptance::role_mode_matrix(mode == "command-role-live"),
            )
            .await
            .expect("command role/mode matrix exceeded deadline");
            return;
        }
        if mode == "outside-auto-matrix" {
            tokio::time::timeout(
                Duration::from_secs(60),
                command_acceptance::auto_outside_matrix(),
            )
            .await
            .expect("Auto outside-action matrix exceeded deadline");
            return;
        }
        if mode == "outside-command-consent" {
            tokio::time::timeout(Duration::from_secs(30), command_acceptance::consent())
                .await
                .expect("outside command consent acceptance exceeded deadline");
            return;
        }
        if mode == "admission-caller-loss" {
            tokio::time::timeout(Duration::from_secs(40), admission_caller_loss())
                .await.expect("admission caller-loss scenario exceeded deadline");
            return;
        }
        if mode == "pipelined-native-reads" {
            tokio::time::timeout(Duration::from_secs(20), pipelined_native_read_calls())
                .await.expect("pipelined native reads exceeded deadline");
            #[cfg(feature = "test-observations")]
            tokio::time::timeout(Duration::from_secs(25), native_read_overlap_timing())
                .await.expect("pipelined native read overlap exceeded deadline");
            return;
        }
        if mode == "recovery-project-operations" {
            recovery_project_operations_and_structured_tool_errors().await;
            println!("recovery project operations, including batch read coverage, passed");
            return;
        }
        if mode == "read-batch-delivery" {
            tokio::time::timeout(Duration::from_secs(30), read_batch_original_size_and_image_delivery())
                .await.expect("batch delivery scenario exceeded deadline");
            return;
        }
        if mode == "answer-replan" {
            tokio::time::timeout(
                Duration::from_secs(45),
                answer_turn_replan_settles_the_answer_delivery(),
            )
            .await
            .expect("answer replan scenario exceeded deadline");
            println!("answer-turn replan settles the answer delivery");
            return;
        }
        if mode == "verification-drift" {
            verification_drift_blocks_the_pass().await;
            return;
        }
        if mode == "visual-evidence" {
            tokio::time::timeout(Duration::from_secs(60), visual_review_requires_delivered_pixels())
                .await.expect("visual review scenario exceeded deadline");
            println!("visual evidence: PNG prompt binding, missing and corrupt pixels, unsupported engine passed");
            return;
        }
        if mode == "release-verification-choice" || mode.is_empty() {
            tokio::time::timeout(Duration::from_secs(20), release_verification_through_engine_and_relay())
                .await.expect("release verification choice exceeded deadline");
            println!("release verification choice: first bind, second choice refusal, and worker fence passed");
            if !mode.is_empty() { return; }
        }
        if mode == "approved-task-proposals" || mode.is_empty() {
            tokio::time::timeout(Duration::from_secs(45), approved_workspace_drafts_through_engine_and_relay())
                .await.expect("approved task proposals exceeded deadline");
            println!("approved proposals: owner decisions, stale edits, sprint roster, and restart passed");
            if !mode.is_empty() { return; }
        }
        if mode == "approved-task-proposals-attachments" {
            tokio::time::timeout(Duration::from_secs(30), approved_task_proposal_attachments())
                .await.expect("attachment proposal coverage exceeded deadline");
            return;
        }
        if mode == "workspace-reads" || mode.is_empty() {
            tokio::time::timeout(Duration::from_secs(30), related_reports_through_engine_and_relay())
                .await.expect("related read scenario exceeded deadline");
            println!("workspace reads: coordinator, worker and cross-project report isolation passed");
            if !mode.is_empty() { return; }
        }
        if mode == "skill-receipts" {
            tokio::time::timeout(Duration::from_secs(45), async {
                project_skills_read_through_the_channel().await;
                skill_delivery_receipts_bind_exact_responses_and_attempts().await;
            })
                .await.expect("skill receipt scenario exceeded deadline");
            println!("skill delivery receipts passed");
            return;
        }
        if mode == "review-journey" {
            let case = std::env::args().nth(2).expect("review-journey case required");
            let (restart, failing, fix, truncated) = match case.as_str() {
                "ordinary" => (false, false, false, false),
                "restart" => (true, false, false, false),
                "failing" => (false, true, false, false),
                "fix" => (false, false, true, false),
                "truncated" => (false, false, false, true),
                _ => panic!("unknown review-journey case: {case}"),
            };
            tokio::time::timeout(
                Duration::from_secs(45),
                native_plan_review_verification_journey(restart, failing, fix, truncated, None),
            )
            .await
            .expect("review journey exceeded deadline");
            return;
        }
        // The Release journeys report their own pass. One that could not run (the
        // verification sandbox is unavailable) is a non-pass in every invocation: the
        // explicit modes and the aggregate suite share `release_journeys`.
        if matches!(mode.as_str(), "local-handoff" | "failed-writer-terminal" | "review-diagnostic-recovery" | "review-cross-branch" | "review-local-repair" | "review-missing-evidence" | "review-rebind-limit" | "release-journeys") {
            let not_passed = release_journeys(Some(mode.as_str())).await;
            if !not_passed.is_empty() {
                eprintln!("release journeys NOT PASSED (native verification unavailable): {not_passed:?}");
                std::process::exit(3);
            }
            println!("{mode} journey passed");
            return;
        }
        if mode == "shared-checkout" {
            let passed = tokio::time::timeout(
                Duration::from_secs(90),
                shared_checkout_writer_waits_until_review_and_both_verify(),
            )
            .await
            .expect("shared checkout journey exceeded deadline");
            if !passed {
                std::process::exit(3);
            }
            println!("shared checkout writer barrier passed");
            return;
        }
        if mode == "owner-finish" {
            tokio::time::timeout(Duration::from_secs(60), owner_finish_uses_the_runtime_verifier_only_when_needed())
                .await.expect("owner finish journey exceeded deadline");
            println!("Owner finish reused unchanged evidence and ran only verification for edited files");
            return;
        }
        if let Some(changed) = match mode.as_str() {
            "owner-finish-unchanged" => Some(false),
            "owner-finish-drift" => Some(true),
            _ => None,
        } {
            assert!(tokio::time::timeout(Duration::from_secs(60), plain_folder_work(Some(changed)))
                .await.expect("owner finish journey exceeded deadline"), "native verification sandbox unavailable");
            return;
        }
        if mode == "synthesis-feedback" {
            if tokio::time::timeout(Duration::from_secs(60), reopened_synthesis_feedback())
                .await
                .expect("synthesis feedback journey exceeded deadline")
            {
                println!("reopened synthesis feedback: Claude and Codex fixture journeys passed");
            }
            return;
        }
        // `plain-folder`: only the lifecycle of a task in a folder without Git.
        if mode == "document-tools" {
            tokio::time::timeout(Duration::from_secs(90), document_tools_through_engine_and_relay()).await.expect("document tools exceeded deadline");
            println!("document tools passed");
            return;
        }
        if mode == "plain-folder" {
            tokio::time::timeout(
                Duration::from_secs(60),
                plain_folder_task_runs_its_whole_lifecycle(),
            )
            .await
            .expect("plain-folder lifecycle exceeded deadline");
            println!("plain-folder lifecycle passed");
            return;
        }
        if mode.starts_with("uncontained-external") {
            tokio::time::timeout(Duration::from_secs(120), uncontained_external_server_runs_with_owner_authority())
                .await.expect("uncontained external exceeded deadline");
            println!("uncontained external MCP offered identically to Codex and Claude passed");
            return;
        }
        if mode == "external-mcp-handoff" {
            tokio::time::timeout(
                Duration::from_secs(60),
                optional_external_failures_withhold_only_that_server(),
            )
            .await
            .expect("external MCP handoff exceeded deadline");
            return;
        }
        if mode == "external-worker-grants" {
            tokio::time::timeout(Duration::from_secs(90), configured_external_worker_grants())
                .await
                .expect("external worker grants exceeded deadline");
            tokio::time::timeout(Duration::from_secs(45), external_server_added_after_host_open_is_attached_and_called())
                .await
                .expect("server added after host open exceeded deadline");
            println!("external worker grants, including Claude review discovery, passed");
            return;
        }
        if mode == "command-start-latency" {
            tokio::time::timeout(Duration::from_secs(600), command_start_never_waits_for_project_observation())
                .await
                .expect("command start latency scenario exceeded deadline");
            println!("command start without project observation passed");
            return;
        }
        if mode == "sudo-host-route" {
            tokio::time::timeout(Duration::from_secs(90), sudo_prompts_and_host_reroute())
                .await
                .expect("sudo host route scenario exceeded deadline");
            println!("sudo password prompts and host reroute passed");
            return;
        }
        if mode == "real-sudo-prompt-cancel" {
            tokio::time::timeout(Duration::from_secs(90), real_sudo_prompt_cancel())
                .await
                .expect("real sudo prompt scenario exceeded deadline");
            println!("real sudo askpass cancellation passed");
            return;
        }
        // `engine-modes`: only the native permission and engine-mode scenarios.
        if mode == "engine-modes" {
            tokio::time::timeout(Duration::from_secs(90), async {
                claude_permission_requests_follow_runtime_policy().await;
                owner_cards_stay_pending_and_record_the_owner().await;
                desktop_permission_decisions().await;
                read_only_channels_start_restricted_in_every_access_mode().await;
                access_modes_and_outside_routes().await;
            })
            .await
            .expect("engine mode scenarios exceeded deadline");
            println!("engine mode and native permission scenarios passed");
            return;
        }
        if mode == "mcp-transport-and-git-context" {
            tokio::time::timeout(Duration::from_secs(30), async {
                project_git_diff_before_first_commit().await;
                println!("project_git diff before first commit passed");
                initialized_cortex_transport_loss_ends_the_turn().await;
                println!("initialized Cortex transport loss classification passed");
                project_read_accepts_both_returned_continuation_columns().await;
                println!("ordinary and split-line project_read continuation passed");
            })
            .await.expect("focused MCP regression scenarios exceeded deadline");
            return;
        }
        if mode == "shared-file-proposals" {
            tokio::time::timeout(Duration::from_secs(100), shared_file_proposals_reach_the_active_writer_over_mcp())
                .await.expect("shared-file proposal regression exceeded deadline");
            println!("Shared-file proposals reached the active scoped writer and unresolved input reached the coordinator.");
            return;
        }
        if mode == "compile-error-local-correction" {
            tokio::time::timeout(Duration::from_secs(30), compile_error_local_correction())
                .await
                .expect("compile error local correction exceeded deadline");
            println!("compiler diagnostic and local correction passed in one worker turn");
            return;
        }
        if mode == "project-command-tools" {
            tokio::time::timeout(Duration::from_secs(90), channel_source_project_and_commands())
                .await
                .expect("project and command tool scenarios exceeded deadline");
            println!("project and command tool scenarios passed");
            return;
        }
        if matches!(mode.as_str(), "reviewer-capsule" | "reviewer-capsule-baseline") {
            tokio::time::timeout(Duration::from_secs(60), reviewer_capsule_recovery(mode == "reviewer-capsule-baseline"))
                .await.expect("reviewer capsule recovery exceeded deadline");
            return;
        }
        if mode == "review-read-budget" {
            tokio::time::timeout(Duration::from_secs(90), review_read_budget_continues_on_the_same_channel())
                .await.expect("review read budget exceeded deadline");
            println!("Review read budget preserved coverage across 2,002 file pages on one channel");
            return;
        }
        if mode == "review-coverage" {
            tokio::time::timeout(
                Duration::from_secs(30),
                result_failure_and_review_refusal_are_not_acceptance(),
            )
            .await
            .expect("review coverage scenario exceeded deadline");
            return;
        }
        if mode == "result-publication" {
            tokio::time::timeout(Duration::from_secs(45),
                inline_result_is_published_once_bound_to_attempt_and_reconciled_after_restart(),
            ).await.expect("result publication scenario exceeded deadline");
            println!("missing evidence refused and native publication retried without replay");
            return;
        }
        // Cargo forwards its positional test filter to this harness=false binary.
        // Only the intentional empty-argument aggregate may run here.
        if !mode.is_empty() {
            println!("native_sessions: no matching scenario for {mode:?}");
            filter_unmatched = true;
            return;
        }

        // This executable serially exercises all scenarios, including full
        // before/after project observations for evidence-bearing commands. Keep
        // a separate bound for a stuck case and for the complete sequence.
        struct CaseTimer {
            name: &'static str,
            started: std::time::Instant,
        }
        impl Drop for CaseTimer {
            fn drop(&mut self) {
                eprintln!(
                    "native session case elapsed: {} ({} ms)",
                    self.name,
                    self.started.elapsed().as_millis()
                );
            }
        }
        macro_rules! run_case {
            ($case:expr) => {
                run_case!($case, 60)
            };
            ($case:expr, $seconds:expr) => {{
                let name = stringify!($case);
                eprintln!("native session case: {name}");
                let _timer = CaseTimer {
                    name,
                    started: std::time::Instant::now(),
                };
                tokio::time::timeout(Duration::from_secs($seconds), $case)
                    .await
                    .unwrap_or_else(|_| panic!("native session case exceeded {}s: {name}", $seconds))
            }};
        }
        macro_rules! run_group {
            ($name:expr, $body:block) => {{
                eprintln!("native session group: {name}", name = $name);
                tokio::time::timeout(Duration::from_secs(180), async $body)
                    .await
                    .unwrap_or_else(|_| panic!("native session group exceeded 180s: {}", $name));
            }};
        }
        // Keep groups sequential. The aggregate suite is intentionally split so a
        // slow but healthy group cannot consume the deadline for later cases.
        let mut not_passed: Vec<&'static str> = Vec::new();
        tokio::time::timeout(Duration::from_secs(900), async {
            run_group!("project-basics", {
            run_case!(project_git_diff_before_first_commit(), 30);
            run_case!(initialized_cortex_transport_loss_ends_the_turn(), 30);
            run_case!(project_read_accepts_both_returned_continuation_columns(), 30);
            run_case!(compile_error_local_correction(), 30);
            run_case!(channel_source_project_and_commands(), 90);
            run_case!(attachments_reach_the_engine_as_readable_blocks());
            run_case!(host_access_requires_owner_only_when_mode_requires_it());
            run_case!(claude_permission_requests_follow_runtime_policy());
            run_case!(owner_cards_stay_pending_and_record_the_owner());
            run_case!(desktop_permission_decisions());
            });
            run_group!("access-and-host", {
            run_case!(read_only_channels_start_restricted_in_every_access_mode());
            run_case!(reopened_synthesis_feedback());
            if verification_available(std::path::Path::new(".")) {
                run_case!(owner_finish_uses_the_runtime_verifier_only_when_needed());
                run_case!(qa_handoff::run(), 45);
            } else {
                eprintln!("native verification unavailable: owner finish journey not run");
            }
            run_case!(access_modes_and_outside_routes());
            run_case!(command_acceptance::bound_task_outside_command());
            run_case!(sudo_prompts_and_host_reroute(), 90);
            });
            run_group!("sessions-and-relays", {
            run_case!(route_effort_starts_codex_and_claude_coordinators());
            run_case!(document_tools_through_engine_and_relay());
            run_case!(configured_external_worker_grants(), 90);
            run_case!(external_server_added_after_host_open_is_attached_and_called());
            run_case!(optional_external_failures_withhold_only_that_server());
            run_case!(uncontained_external_server_runs_with_owner_authority(), 120);
            run_case!(native_workspace_binding_projects_activity_and_scoped_skills());
            run_case!(project_skills_read_through_the_channel());
            run_case!(skill_delivery_receipts_bind_exact_responses_and_attempts());
            run_case!(recovery_project_operations_and_structured_tool_errors());
            run_case!(reviewer_capsule_recovery(false));
            run_case!(read_batch_original_size_and_image_delivery());
            });
            run_group!("lifecycle-controls", {
            run_case!(legacy_task_admission_and_session_lifetime_fence());
            run_case!(coordinator_tools_not_chat_and_lease());
            run_case!(plan_missing_piece_returns_located_refusal_through_gateway());
            run_case!(engine_model_name_is_recorded_with_the_configured_session());
            run_case!(coordinator_session_after_pause_and_host_restart("ok"));
            run_case!(coordinator_session_after_pause_and_host_restart("missing"));
            run_case!(coordinator_session_after_pause_and_host_restart("transient"));
            run_case!(technical_recovery_shares_history_but_only_its_decision_is_offered());
            run_case!(worker_reports_continue_the_main_session_one_page_at_a_time());
            run_case!(worker_attempts_continue_the_saved_engine_session_when_it_is_safe(), 90);
            run_case!(worker_question_answer_exact_delivery_and_native_denial());
            run_case!(russian_worker_question_falls_back_to_original_batch());
            run_case!(answer_turn_replan_settles_the_answer_delivery());
            run_case!(pause_resume_does_not_revive_old_coordinator_and_cancel_is_not_completion());
            run_case!(startup_failure_settles_only_owned_reaped_process());
            run_case!(launch_refusal_before_spawn_is_a_confirmed_absence());
            run_case!(codex_launcher_sessions_hand_relays_to_app_server_not_acp());
            run_case!(claude_update_behind_session_new_reply_never_fails_configure());
            run_case!(configure_transport_loss_starts_once_more_and_records_both_attempts());
            run_case!(repeated_configure_transport_loss_stops_with_the_roles_blocker());
            });
            run_group!("publication-and-review", {
            run_case!(inline_result_is_published_once_bound_to_attempt_and_reconciled_after_restart());
            run_case!(result_failure_and_review_refusal_are_not_acceptance());
            run_case!(timing_records_native_launch_and_dispatched_planning_turn());
            run_case!(prompt_usage_follows_real_native_dispatches());
            run_case!(native_plan_review_verification_journey(false, false, false, false, None));
            run_case!(native_plan_review_verification_journey(true, false, false, false, None));
            run_case!(native_plan_review_verification_journey(false, true, false, false, None));
            run_case!(native_plan_review_verification_journey(false, false, true, false, None));
            run_case!(native_plan_review_verification_journey(false, false, false, true, None));
            });
            run_group!("completion", {
            run_case!(plain_folder_task_runs_its_whole_lifecycle());
            not_passed.extend(release_journeys(None).await);
            if !run_case!(shared_checkout_writer_waits_until_review_and_both_verify()) {
                not_passed.push("shared-checkout");
            }
            run_case!(verification_drift_blocks_the_pass());
            });
        })
        .await
        .expect("native session scenario groups exceeded deadline");
        if !not_passed.is_empty() {
            // The aggregate suite never reports success for a journey that did not run.
            eprintln!("release journeys NOT PASSED (native verification unavailable): {not_passed:?}");
            std::process::exit(3);
        }
    });
    if filter_unmatched {
        return;
    }
    if ![
        "trusted-credential",
        "credential-restart-child",
        "prompt-usage",
        "recovery-project-operations",
        "answer-replan",
        "verification-drift",
        "shared-checkout",
        "synthesis-feedback",
        "engine-modes",
        "plain-folder",
        "external-worker-grants",
        "sudo-host-route",
        "real-sudo-prompt-cancel",
        "project-command-tools",
        "admission-caller-loss",
        "outside-command-consent",
        "broker-command-acceptance",
        "managed-command-acceptance",
        "verifier-command-acceptance",
    ]
    .contains(&mode.as_str())
    {
        println!("native source/project/command, read-only, Git and access/outside scenarios asserted with existing session regressions (fake ACP/relay processes, disposable stores; unavailable verification is reported above)");
    }
}

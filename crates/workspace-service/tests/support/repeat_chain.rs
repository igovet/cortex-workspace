use super::handoff_pump::{events, wait, DIAGNOSTIC};
use super::main_review_lease::{git, runtime_task, start};
use super::*;
use cortex_core::{lifecycle::event_tx, ownership::OwnerEpoch, workspace::worktrees::assignments};

const SOURCE: &str = "repeat-source";
const NPM_TOOL: &str = "packages/ui/node_modules/@babel/parser/bin/babel-parser.js";
const NPM_BYTES: &[u8] = b"#!/usr/bin/env node\n";
const REQUIRED_CHECK: [&str; 3] = ["/usr/bin/cmp", "android/Native.kt", "expected-native.txt"];

const VENV_FILE: &str = "packages/python/local-env/lib/python3.13/site-packages/pkg.py";
const RUST_FILE: &str = "tools/rust/target/debug/deps/product";

fn source_only_dependencies() -> bool {
    std::env::var_os("CORTEX_TRANSFER_SOURCE_ONLY_DEPS").is_some()
}

fn npm_lock() -> Value {
    json!({"name":"nested-fixture","lockfileVersion":3,"packages":{
        "node_modules/@babel/parser":{"version":"1.0.0",
            "resolved":"https://registry.npmjs.org/@babel/parser/-/parser-1.0.0.tgz",
            "integrity":"sha512-web-fixture"}
    }})
}

fn source_only_fixture(source: &Path) -> CoreResult<()> {
    for name in [VENV_FILE, RUST_FILE, "packages/python/local-env/bin/python"] {
        std::fs::create_dir_all(source.join(name).parent().unwrap())?;
    }
    std::fs::write(source.join(VENV_FILE), "reproducible wheel bytes")?;
    std::fs::write(
        source.join("packages/python/local-env/pyvenv.cfg"),
        "home = /usr/bin\ninclude-system-site-packages = false\n",
    )?;
    std::os::unix::fs::symlink(
        "/usr/bin/python3",
        source.join("packages/python/local-env/bin/python"),
    )?;
    std::fs::write(source.join(RUST_FILE), "reproducible cargo output")?;
    std::fs::write(
        source.join("tools/rust/target/CACHEDIR.TAG"),
        "Signature: 8a477f597d28d172789f06886806bc55\n",
    )?;
    std::fs::write(
        source.join("packages/ui/node_modules/.package-lock.json"),
        npm_lock().to_string(),
    )?;
    Ok(())
}

fn expire_checkout_backoff(store: &Store, task: &str, settled: i64) -> CoreResult<()> {
    store.write(|db| {
        assert_eq!(
            db.execute(
                "UPDATE runtime_events SET created_at=datetime('now','-31 minutes')
               WHERE task_id=? AND id=? AND type='ASSIGNMENT_WORKTREE_CONSULTATION_SETTLED'",
                (task, settled),
            )?,
            1
        );
        Ok(())
    })
}

async fn failed_checkout_attempt(
    store: &Store,
    task: &str,
    request: i64,
    after: i64,
) -> (i64, Value) {
    let result = wait(
        "same checkout obstacle remains parked after invalid coordinator output",
        || {
            events(store, task, "ASSIGNMENT_WORKTREE_CONSULTATION_SETTLED")
                .into_iter()
                .find(|(id, event)| *id > after && event["request_event"] == request)
        },
    )
    .await;
    assert!(!matches!(
        result.1["outcome"].as_str(),
        Some("ask_owner" | "keep_both" | "basis_changed")
    ));
    result
}

async fn list(service: &Service, project: &str, execution: &str) -> CoreResult<Vec<Value>> {
    let page = service
        .workspace(json!({
            "protocol":{"major":1,"minor":8},"projectId":project,"requestId":"repeat-list",
            "operation":"decisions.list","target":execution,"cursor":null,"limit":100
        }))
        .await?;
    Ok(page["items"].as_array().expect("decision cards").clone())
}

fn choose(project: &str, execution: &str, card: &Value, request: &str) -> Value {
    choose_at(project, execution, card, request, 1)
}

fn choose_at(project: &str, execution: &str, card: &Value, request: &str, choice: usize) -> Value {
    let mut answer = command(
        project,
        "decisions.answer",
        card["decisionId"].clone(),
        request,
        json!({"executionId":execution,"acpSessionId":card["acpSessionId"],"batchId":null,"answers":[{
            "decisionId":card["decisionId"],"questionId":card["questionId"],
            "expectedVersion":card["version"],"optionId":card["options"][choice]["optionId"],
            "text":"","attachments":[]
        }]}),
    );
    answer["expectedVersion"] = card["version"].clone();
    answer["ownerEpoch"] = card["ownerEpoch"].clone();
    answer
}

fn evidence(store: &Store, task: &str) -> CoreResult<(Vec<i64>, Vec<i64>, Vec<i64>, Vec<i64>)> {
    let ids = |kind| {
        events(store, task, kind)
            .into_iter()
            .map(|(id, _)| id)
            .collect()
    };
    Ok((
        events(store, task, "USER_QUESTION_REQUESTED")
            .into_iter()
            .filter_map(|(id, event)| {
                (event["assignment_ref"] == SOURCE
                    && event["assignment_checkout_disposition"].is_object())
                .then_some(id)
            })
            .collect(),
        ids("OWNER_DECISION_ANSWERED"),
        ids("ASSIGNMENT_WORKTREE_INTEGRATED"),
        ids("NATIVE_COMMAND_STARTED"),
    ))
}

fn retain_case(
    store: &Store,
    task: &str,
    isolated: &Path,
    failed: bool,
    optional: bool,
) -> CoreResult<PathBuf> {
    let owner = store.write(|db| {
        let owner = db.query_row("SELECT owner_ref,epoch FROM task_owners WHERE task_id=?", [task],
            |r| Ok(OwnerEpoch { owner:r.get(0)?, epoch:r.get(1)? }))?;
        db.execute("UPDATE pending_questions SET status='cancelled' WHERE task_id=? AND status='open'", [task])?;
        db.execute("UPDATE runtime_tasks SET state='EXECUTING',revision=1 WHERE task_id=?", [task])?;
        db.execute("INSERT INTO runtime_nodes VALUES (?,1,'android_glue','worker-general','Prepare native source',
            '[]','[\"android\"]','execution','running',?,NULL)", (task,SOURCE))?;
        event_tx(db, task, "ASSIGNMENT_WORKTREE_SELECTED",
            json!({"revision":1,"node":"android_glue","assignment_ref":SOURCE,"ordinary_isolation":true}))?;
        Ok(owner)
    })?;
    let source = assignments::provision(store, task, &owner, SOURCE, isolated)?;
    let source = source.path().to_path_buf();
    std::fs::remove_file(source.join("android/Legacy.kt"))?;
    std::fs::write(
        source.join("android/Native.kt"),
        "replacement Android source\n",
    )?;
    if optional {
        std::fs::write(
            source.join("android/retained-only.txt"),
            "optional retained bytes\n",
        )?;
    }
    if !failed {
        std::fs::create_dir_all(source.join("node_modules/.cache"))?;
        std::fs::write(
            source.join("node_modules/.cache/CACHEDIR.TAG"),
            "Signature: 8a477f597d28d172789f06886806bc55\n",
        )?;
        std::fs::write(
            source.join("node_modules/.cache/dependency.txt"),
            "preserved dependency bytes\n",
        )?;
    }
    store.write(|db| {
        db.execute("INSERT INTO delegation_provisioning
            (idempotency_key,task_id,attempt_id,role_id,step,status,owner_epoch,created_at,updated_at)
            VALUES (?,?,'retained-attempt','worker-general','ready','terminated',?,'now','now')",
            (SOURCE,task,owner.epoch))?;
        db.execute("INSERT INTO capacity_reservations
            VALUES ('retained-attempt',?, ?,?,'retained-attempt','worker','released','now','now','process_exited')",
            (task,task,SOURCE))?;
        let result = failed.then(|| json!({"status":"failed","summary":"A dependency check failed after preparing the source."}).to_string());
        db.execute("UPDATE runtime_nodes SET status=?,result_json=? WHERE task_id=? AND assignment_ref=?",
            (if failed {"failed"} else {"cancelled"}, result,task,SOURCE))?;
        let plan = json!({"tasks":[{"id":"glue_port","role":"worker-general","scope":["android"]}],
            "verification":[REQUIRED_CHECK]});
        db.execute("UPDATE runtime_tasks SET state='EXECUTING',revision=2,plan_json=? WHERE task_id=?",
            (plan.to_string(),task))?;
        event_tx(db, task, "PLAN_ACCEPTED", json!({"revision":2,"plan":plan}))?;
        db.execute("INSERT INTO runtime_nodes VALUES (?,2,'glue_port','worker-general','Cover remaining host check',
            '[]','[\"android\"]','execution','pending',NULL,NULL)", [task])?;
        Ok(())
    })?;
    assignments::integrate_ready(store, task, &owner)?;
    Ok(source)
}

fn files(target: &Path, source: &Path, failed: bool, transferred: bool) -> CoreResult<()> {
    assert_eq!(
        std::fs::read_to_string(source.join("android/Native.kt"))?,
        "replacement Android source\n"
    );
    assert!(!source.join("android/Legacy.kt").exists());
    if !failed {
        assert_eq!(
            std::fs::read_to_string(source.join("node_modules/.cache/dependency.txt"))?,
            "preserved dependency bytes\n"
        );
    }
    assert!(!target.join("node_modules/.cache").exists());
    if !failed && source_only_dependencies() {
        assert_eq!(std::fs::read(source.join(NPM_TOOL))?, NPM_BYTES);
        assert_eq!(
            std::fs::read_to_string(source.join(VENV_FILE))?,
            "reproducible wheel bytes"
        );
        assert_eq!(
            std::fs::read_to_string(source.join(RUST_FILE))?,
            "reproducible cargo output"
        );
        for name in [NPM_TOOL, VENV_FILE, RUST_FILE] {
            assert!(
                !target.join(name).exists(),
                "unexpected dependency copy: {name}"
            );
        }
    } else if !failed {
        for (root, mode) in [(source, 0o700), (target, 0o755)] {
            let path = root.join(NPM_TOOL);
            assert_eq!(std::fs::read(&path)?, NPM_BYTES);
            assert_eq!(std::fs::metadata(path)?.permissions().mode() & 0o777, mode);
        }
    }
    assert_eq!(
        std::fs::read_to_string(target.join("owner.txt"))?,
        "owner bytes\n"
    );
    if transferred {
        assert_eq!(
            std::fs::read_to_string(target.join("android/Native.kt"))?,
            "replacement Android source\n"
        );
        assert!(!target.join("android/Legacy.kt").exists());
    } else {
        assert_eq!(
            std::fs::read_to_string(target.join("android/Legacy.kt"))?,
            "original Android source\n"
        );
        assert!(!target.join("android/Native.kt").exists());
    }
    Ok(())
}

async fn observe_web(
    service: &Service,
    phase: &str,
    project: &str,
    card: &str,
    execution: &str,
    expected: &str,
) -> CoreResult<()> {
    let driver = std::env::var_os("CORTEX_TRANSFER_WEB_DRIVER")
        .expect("CORTEX_TRANSFER_WEB_DRIVER is required for checkout-web evidence");
    let root = PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").unwrap()).join("../..");
    let status = tokio::process::Command::new("/usr/bin/timeout")
        .args(["--kill-after=3", "105"])
        .arg(driver)
        .arg(service.socket_path())
        .args([phase, project, card, execution, expected])
        .current_dir(root)
        .status()
        .await?;
    assert!(
        status.success(),
        "checkout web observer failed at {phase}: {status}"
    );
    Ok(())
}

pub(super) async fn run(failed: bool) -> CoreResult<()> {
    let optional = std::env::var_os("CORTEX_TRANSFER_OPTIONAL_CUSTODY").is_some();
    assert!(!optional || !failed);
    let older_text = std::env::var_os("CORTEX_TRANSFER_OLDER_TEXT").is_some();
    let technical_start_delay = std::env::var_os("CORTEX_TRANSFER_TECHNICAL_START_DELAY").is_some();
    let automatic = std::env::var_os("CORTEX_TRANSFER_AUTO_KEEP_BOTH").is_some();
    let refused = std::env::var_os("CORTEX_TRANSFER_CONSULTATION_REFUSED").is_some();
    let legacy = std::env::var_os("CORTEX_TRANSFER_LEGACY_CARD").is_some();
    let planning_legacy = std::env::var_os("CORTEX_TRANSFER_LEGACY_PLANNING").is_some();
    let independent_owner_question =
        std::env::var_os("CORTEX_TRANSFER_LEGACY_OWNER_HOLD").is_some();
    assert!(!planning_legacy || legacy);
    assert!(!independent_owner_question || planning_legacy);
    let keep_both =
        automatic || refused || legacy || std::env::var_os("CORTEX_TRANSFER_KEEP_BOTH").is_some();
    let fixture = Fixture::new();
    let root = fixture.0.join("project");
    let isolated = fixture.0.join("isolated");
    std::fs::create_dir(&isolated)?;
    std::fs::set_permissions(&isolated, std::fs::Permissions::from_mode(0o700))?;
    std::fs::create_dir(root.join("android"))?;
    std::fs::create_dir_all(root.join("packages/ui"))?;
    for (path, body) in [
        (
            ".gitignore",
            "/node_modules/\n/packages/ui/node_modules/\n/.workspace-build/\n",
        ),
        (
            "package-lock.json",
            "{\"name\":\"transfer-fixture\",\"lockfileVersion\":3}\n",
        ),
        (
            "packages/ui/package-lock.json",
            "{\"name\":\"nested-fixture\",\"lockfileVersion\":3}\n",
        ),
        (
            "scenario.txt",
            if optional {
                "android-checkout-recovery-optional"
            } else if older_text {
                "android-checkout-recovery-older-text"
            } else if technical_start_delay {
                "android-checkout-recovery-timer"
            } else if automatic {
                "android-checkout-recovery-auto"
            } else if refused {
                "android-checkout-recovery-refused"
            } else {
                "android-checkout-recovery"
            },
        ),
        ("android/Legacy.kt", "original Android source\n"),
        ("expected-native.txt", "replacement Android source\n"),
        ("owner.txt", "owner bytes\n"),
    ] {
        std::fs::write(root.join(path), body)?;
    }
    if source_only_dependencies() {
        assert!(!failed);
        std::fs::write(root.join(".gitignore"),
            "/node_modules/\n/packages/ui/node_modules/\n/.workspace-build/\n/packages/python/local-env/\n/tools/rust/target/\n")?;
        std::fs::write(
            root.join("packages/ui/package-lock.json"),
            npm_lock().to_string(),
        )?;
    }
    if older_text {
        assert!(failed);
        std::fs::write(
            root.join("android/Merge.txt"),
            "common start\nbase choice\ncommon end\n",
        )?;
    }
    git(&root, &["add", "-A"]);
    git(
        &root,
        &[
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.invalid",
            "commit",
            "-qm",
            "Base",
        ],
    );

    let config = fixture.config();
    std::fs::create_dir(&config.state_dir)?;
    std::fs::write(
        config.state_dir.join("machine.json"),
        json!({"worktreeRoot":isolated}).to_string(),
    )?;
    let initial = Service::bind_native(config, Arc::new(Routes)).await?;
    let project = initial.register(&root, "Retained transfer replay").await?["projectId"]
        .as_str()
        .unwrap()
        .to_owned();
    initial.activate(&project).await?;
    let runner = tokio::spawn(initial.clone().serve());
    let card = start(
        &initial,
        &project,
        "Build the native Android platform",
        "transfer-replay",
    )
    .await?;
    let store = fixture.store();
    let task = runtime_task(&store, &card).await;
    *DIAGNOSTIC.lock().unwrap() = Some((root.clone(), task.clone()));
    wait("bootstrap coordinator stops at its question", || {
        events(&store, &task, "NATIVE_TURN_SETTLED")
            .last()
            .and_then(|_| {
                events(&store, &task, "USER_QUESTION_REQUESTED")
                    .last()
                    .cloned()
            })
    })
    .await;
    initial.stop().await?;
    runner.await.unwrap()?;
    drop(initial);
    let source = retain_case(&store, &task, &isolated, failed, optional)?;
    if !failed {
        let installs = if source_only_dependencies() {
            vec![(&source, 0o700)]
        } else {
            vec![(&source, 0o700), (&root, 0o755)]
        };
        for (tree, mode) in installs {
            let path = tree.join(NPM_TOOL);
            std::fs::create_dir_all(path.parent().unwrap())?;
            std::fs::write(&path, NPM_BYTES)?;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))?;
        }
    }
    if source_only_dependencies() {
        source_only_fixture(&source)?;
    }
    const PNG: &str = ".workspace-build/web-dev-evidence/coordinator-auto.png";
    fn png(pixel: [u8; 4]) -> Vec<u8> {
        let mut bytes = Vec::new();
        let mut encoder = png::Encoder::new(&mut bytes, 1, 1);
        encoder.set_color(png::ColorType::Rgba);
        let mut writer = encoder.write_header().unwrap();
        writer.write_image_data(&pixel).unwrap();
        writer.finish().unwrap();
        bytes
    }
    let source_png = png([255, 0, 0, 255]);
    let target_png = png([0, 0, 255, 255]);
    if keep_both {
        assert!(
            failed,
            "the typed ignored-output fixture retains a failed result"
        );
        for (root, bytes) in [(&root, &target_png), (&source, &source_png)] {
            let path = root.join(PNG);
            std::fs::create_dir_all(path.parent().unwrap())?;
            std::fs::write(path, bytes)?;
        }
        for index in 0..9 {
            std::fs::write(
                source.join(format!("android/retained-{index}.txt")),
                format!("retained {index}\n"),
            )?;
        }
    }
    let execution: String = store.read(|db| {
        Ok(db.query_row(
            "SELECT execution_id FROM workspace_tasks WHERE task_id=?",
            [&card],
            |r| r.get(0),
        )?)
    })?;
    files(&root, &source, failed, false)?;

    const LEGACY_OPTIONAL: &str = "pq_optional_legacy";
    if optional {
        let request = events(&store, &task, "ASSIGNMENT_WORKTREE_CONSULTATION_REQUESTED")
            .into_iter()
            .find(|(_, value)| value["subject"]["assignment_ref"] == SOURCE)
            .expect("checkout handling queues coordinator consultation");
        let subject = &request.1["subject"];
        assert_eq!(subject["required"], false);
        assert!(subject["optional_custody"]["changed_paths"]
            .as_array()
            .unwrap()
            .contains(&json!("android/retained-only.txt")));
        store.write(|db| {
            let epoch: i64 = db.query_row("SELECT epoch FROM task_owners WHERE task_id=?", [&task],
                |r| r.get(0))?;
            let options = json!(["Keep the worktree and continue", "Keep integration required"]);
            db.execute("INSERT INTO pending_questions (id,task_id,assignment_ref,dedup_key,text,options_json,status,created_at)
                VALUES (?,?,?,'assignment-checkout-disposition:optional-legacy','Retained checkout',?,'open','now')",
                (LEGACY_OPTIONAL,&task,SOURCE,options.to_string()))?;
            event_tx(db, &task, "USER_QUESTION_REQUESTED", json!({
                "question_id":LEGACY_OPTIONAL,"assignment_ref":SOURCE,"node_question":true,
                "reason":subject["reason"],"required_retry":false,"question":"Retained checkout","options":options,
                "assignment_checkout_disposition":{
                    "revision":1,"current_revision":subject["current_revision"],"current_plan_event":subject["current_plan_event"],
                    "owner_epoch":epoch,"assignment_ref":SOURCE,"checkout_id":subject["checkout_id"],
                    "plan_digest":subject["retained_inputs"]["plan_digest"], "witness_digest":subject["retained_inputs"]["witness_digest"],
                    "source_head":subject["retained_inputs"]["source_head"]
                }
            }))?;
            Ok(())
        })?;
    }
    let held_engine_slot = if technical_start_delay {
        use std::os::linux::net::SocketAddrExt;
        let namespace = std::env::var("CORTEX_RESOURCE_NAMESPACE")
            .expect("the hermetic test alone owns the scoped engine namespace");
        assert!(
            !namespace.is_empty()
                && namespace.len() <= 64
                && namespace
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
        );
        let address = std::os::unix::net::SocketAddr::from_abstract_name(format!(
            "cortex.resource.v1.{}.{namespace}.engine.0",
            unsafe { libc::geteuid() },
        ))?;
        Some(std::os::unix::net::UnixDatagram::bind_addr(&address)?)
    } else {
        None
    };
    let service = Service::bind_native(fixture.config(), Arc::new(Routes)).await?;
    service.activate(&project).await?;
    let runner = tokio::spawn(service.clone().serve());
    let startup_wait = if let Some(slot) = held_engine_slot {
        let checkpoint = wait(
            "scoped coordinator reaches the actual held private engine slot",
            || {
                events(&store, &task, "NATIVE_RESOURCE_WAITING")
                    .into_iter()
                    .find(|(_, value)| value["reason"] == "engine_start_slot")
            },
        )
        .await;
        tokio::time::sleep(Duration::from_millis(2400)).await;
        drop(slot);
        Some(checkpoint)
    } else {
        None
    };
    if optional {
        let retired = wait(
            "coordinator retains the exact cancelled checkout separately",
            || {
                events(&store, &task, "ASSIGNMENT_WORKTREE_RETIRED")
                    .into_iter()
                    .find(|(_, value)| value["reason"] == "coordinator_retained_checkout")
            },
        )
        .await;
        let next = wait(
            "ordinary worker follows optional checkout settlement",
            || {
                events(&store, &task, "ASSIGNMENT_CREATED")
                    .into_iter()
                    .find(|(id, value)| *id > retired.0 && value["node"] == "glue_port")
            },
        )
        .await;
        let verified = wait("required verification still runs", || {
            events(&store, &task, "VERIFICATION_PASSED")
                .into_iter()
                .find(|(id, _)| *id > next.0)
        })
        .await;
        let verify_custody = |store: &Store| -> CoreResult<()> {
            let old: (String, Option<String>) = store.read(|db| {
                Ok(db.query_row(
                    "SELECT status,answer_text FROM pending_questions WHERE id=? AND task_id=?",
                    (LEGACY_OPTIONAL, &task),
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )?)
            })?;
            assert_eq!(old, ("superseded".into(), None));
            let exact = |kind: &str| {
                events(store, &task, kind)
                    .into_iter()
                    .filter(|(_, row)| row["assignment_ref"] == SOURCE)
                    .count()
            };
            assert_eq!(exact("USER_QUESTION_REQUESTED"), 1);
            assert_eq!(exact("ASSIGNMENT_WORKTREE_RETIRED"), 1);
            assert_eq!(exact("ASSIGNMENT_WORKTREE_INTEGRATED"), 0);
            assert_eq!(exact("ASSIGNMENT_WORKTREE_DISPOSITION_SUPERSEDED"), 1);
            assert_eq!(
                std::fs::read_to_string(source.join("android/retained-only.txt"))?,
                "optional retained bytes\n"
            );
            assert!(!root.join("android/retained-only.txt").exists());
            files(&root, &source, false, true)?;
            Ok(())
        };
        verify_custody(&store)?;
        service.stop().await?;
        runner.await.unwrap()?;
        drop(service);
        let resumed = Service::bind_native(fixture.config(), Arc::new(Routes)).await?;
        resumed.activate(&project).await?;
        let runner = tokio::spawn(resumed.clone().serve());
        observe_web(&resumed, "restarted", &project, &card, &execution, "-").await?;
        verify_custody(&store)?;
        resumed.stop().await?;
        runner.await.unwrap()?;
        *DIAGNOSTIC.lock().unwrap() = None;
        println!(
            "optional_checkout_custody {}",
            json!({"task":task,"retirement_event":retired.0,
            "consultation_event":retired.1["consultation_event"],"next_assignment":next.0,"verification":verified.0})
        );
        return Ok(());
    }
    // The initial disposition is also gated by an explicit scoped coordinator decision.
    let first_card = wait(
        "initial checkout owner decision follows the coordinator",
        || {
            events(&store, &task, "USER_QUESTION_REQUESTED")
                .into_iter()
                .find(|(_, value)| {
                    value["assignment_ref"] == SOURCE && value["required_retry"] == false
                })
        },
    )
    .await;
    assert_eq!(first_card.1["asked_by"], "coordinator");
    let recovery_key = &first_card.1["technical_recovery_request"];
    assert!(recovery_key
        .as_str()
        .is_some_and(|key| key.starts_with("checkout:")));
    let approval = events(&store, &task, "TECHNICAL_RECOVERY_DECISION")
        .into_iter()
        .find(|(id, event)| {
            *id < first_card.0
                && event["request"] == *recovery_key
                && event["decision"] == "ask_owner"
        })
        .expect("authenticated coordinator authored the exact checkout decision");
    assert_eq!(approval.1["question"]["text"], first_card.1["question"]);
    assert!(
        events(&store, &task, "ASSIGNMENT_WORKTREE_CONSULTATION_SETTLED")
            .iter()
            .any(|(id, value)| *id > first_card.0
                && value["outcome"] == "ask_owner"
                && value["question_id"] == first_card.1["question_id"])
    );
    if let Some((resource_wait, waiting)) = startup_wait {
        let end = events(&store, &task, "NATIVE_RESOURCE_WAIT_ENDED")
            .into_iter()
            .find(|(id, event)| *id > resource_wait && event["wait_id"] == waiting["wait_id"])
            .expect("actual engine start wait ended");
        let handled = events(&store, &task, "TECHNICAL_RECOVERY_DECISION")
            .into_iter()
            .find(|(id, event)| {
                end.0 < *id && *id < first_card.0 && event["decision"] == "ask_owner"
            })
            .expect("the coordinator records a useful answer after queued launch and prompt");
        let spent: f64 = store.read(|db| {
            Ok(db.query_row(
                "SELECT (julianday(done.created_at)-julianday(wait.created_at))*86400
              FROM runtime_events wait, runtime_events done WHERE wait.task_id=? AND wait.id=?
                AND done.task_id=wait.task_id AND done.id=?",
                (&task, resource_wait, handled.0),
                |r| r.get(0),
            )?)
        })?;
        assert!(
            spent > 6.0,
            "queued launch and useful response must exceed the shared budget: {spent}"
        );
        println!(
            "checkout_technical_start_budget {}",
            json!({"wait":resource_wait,"end":end.0,"decision":handled.0,
                "question":first_card.0,"seconds_after_wait_began":spent})
        );
    }
    let first = list(&service, &project, &execution)
        .await?
        .into_iter()
        .find(|q| {
            q["status"] == "pending" && q["options"][1]["label"] == "Keep integration required"
        })
        .unwrap();
    observe_web(
        &service,
        "initial",
        &project,
        &card,
        &execution,
        "Keep integration required",
    )
    .await?;
    if older_text {
        service.stop().await?;
        runner.await.unwrap()?;
        drop(service);
        std::fs::write(
            root.join("android/Merge.txt"),
            "common start\ncanonical choice\ncommon end\n",
        )?;
        std::fs::write(
            source.join("android/Merge.txt"),
            "common start\nretained choice\ncommon end\n",
        )?;
        let initial_id = first_card.1["question_id"].as_str().unwrap();
        let legacy_id = "pq_older_text_legacy";
        let initial_answer = "Keep integration required";
        let legacy_question = "The retained text needs reconciliation";
        let legacy_event = store.write(|db| {
            assert!(cortex_core::lifecycle::waits::answer_selected_tx(
                db, &task, initial_id, initial_answer, "elicitation", None, Some(1),
            )?);
            let options = json!(["Keep the worktree and continue", "Retry integration after reconciliation"]);
            db.execute("INSERT INTO pending_questions (id,task_id,assignment_ref,dedup_key,text,options_json,status,created_at)
                VALUES (?,?,?,'assignment-checkout-disposition:pq_older_text_legacy',?,?,'open',?)",
                (legacy_id, &task, SOURCE, legacy_question, options.to_string(), cortex_core::now()))?;
            use sha2::{Digest,Sha256};
            let version = |text: &str| json!([0,format!("{:x}",Sha256::digest(text.as_bytes()))]);
            let transfer_conflict = event_tx(db, &task, "ASSIGNMENT_WORKTREE_TRANSFER_CONFLICT", json!({
                "revision":1,"assignment_ref":SOURCE,
                "checkout_id":first_card.1["assignment_checkout_disposition"]["checkout_id"],
                "path":"android/Merge.txt",
                "original":version("common start\nbase choice\ncommon end\n"),
                "actual_target":version("common start\ncanonical choice\ncommon end\n"),
                "proposed":version("common start\nretained choice\ncommon end\n"),
            }))?;
            let mut packet = first_card.1.clone();
            packet["retry_evidence_event"] = json!(transfer_conflict);
            packet["question_id"] = json!(legacy_id);
            packet["question"] = json!(legacy_question);
            packet["description"] = json!("The previous planned revision kept both versions of android/Merge.txt.");
            packet["reason"] = json!("assignment_worktree_conflict");
            packet["required_retry"] = json!(true);
            packet["options"] = options;
            event_tx(db, &task, "USER_QUESTION_REQUESTED", packet)
        })?;
        drop(store);
        let resumed = Service::bind_native(fixture.config(), Arc::new(Routes)).await?;
        resumed.activate(&project).await?;
        let runner = tokio::spawn(resumed.clone().serve());
        let store = fixture.store();
        let conflict = wait(
            "older revision conflict is bound to the current plan",
            || {
                events(&store, &task, "ASSIGNMENT_WORKTREE_CONFLICT")
                    .into_iter()
                    .find(|(id, event)| *id > legacy_event && event["assignment_ref"] == SOURCE)
            },
        )
        .await;
        let resolver = wait("scoped coordinator reaches the actual resolver", || {
            events(&store, &task, "SHARED_CONFLICT_ASSIGNED")
                .into_iter()
                .find(|(id, event)| {
                    *id > conflict.0 && event["conflict_id"] == conflict.1["conflict_id"]
                })
        })
        .await;
        let merge = wait(
            "older conflict applies the resolver result exactly once",
            || {
                events(&store, &task, "ASSIGNMENT_WORKTREE_INTEGRATED")
                    .into_iter()
                    .find(|(id, event)| *id > resolver.0 && event["assignment_ref"] == SOURCE)
            },
        )
        .await;
        let next = wait("ordinary worker follows verified merge apply", || {
            events(&store, &task, "ASSIGNMENT_CREATED")
                .into_iter()
                .find(|(id, event)| *id > merge.0 && event["node"] == "glue_port")
        })
        .await;
        let verified = wait("mandatory verification survives the older conflict", || {
            events(&store, &task, "VERIFICATION_PASSED")
                .into_iter()
                .find(|(id, _)| *id > next.0)
        })
        .await;
        assert_eq!(
            std::fs::read_to_string(source.join("android/Merge.txt"))?,
            "common start\nretained choice\ncommon end\n"
        );
        assert_eq!(
            std::fs::read_to_string(root.join("android/Merge.txt"))?,
            "common start\ncanonical choice\nretained choice\ncommon end\n"
        );
        files(&root, &source, failed, true)?;
        assert_eq!(evidence(&store, &task)?.0, vec![first_card.0, legacy_event]);
        let old: (String, Option<String>) = store.read(|db| {
            Ok(db.query_row(
                "SELECT status,answer_text FROM pending_questions WHERE id=? AND task_id=?",
                (legacy_id, &task),
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?)
        })?;
        assert_eq!(old, ("superseded".into(), None));
        observe_web(&resumed, "restarted", &project, &card, &execution, "-").await?;
        resumed.stop().await?;
        runner.await.unwrap()?;
        *DIAGNOSTIC.lock().unwrap() = None;
        println!(
            "older_text_conflict_web {}",
            json!({"task":task,"legacy_event":legacy_event,
            "conflict":conflict.0,"resolver":resolver.0,"merge":merge.0,"next_assignment":next.0,
            "verified":verified.0,"exact_content":true,"unanswered_legacy_superseded":true})
        );
        return Ok(());
    }
    let question_count_at_answer = evidence(&store, &task)?.0.len();
    if keep_both {
        let exact_pngs = || -> CoreResult<()> {
            assert_eq!(std::fs::read(root.join(PNG))?, target_png);
            assert_eq!(std::fs::read(source.join(PNG))?, source_png);
            Ok(())
        };
        exact_pngs()?;
        service
            .workspace(choose(
                &project,
                &execution,
                &first,
                "keep-transfer-required",
            ))
            .await?;
        if automatic || refused {
            let settled = wait("bound coordinator consultation settled", || {
                let request = events(&store, &task, "ASSIGNMENT_WORKTREE_CONSULTATION_REQUESTED")
                    .into_iter()
                    .find(|(_, event)| {
                        event["subject"]["required"] == true && event["subject"]["pair"].is_object()
                    })?;
                events(&store, &task, "ASSIGNMENT_WORKTREE_CONSULTATION_SETTLED")
                    .into_iter()
                    .find(|(_, event)| event["request_event"] == request.0)
            })
            .await;
            let command = if automatic {
                assert_eq!(settled.1["outcome"], "keep_both");
                let authorization = events(
                    &store,
                    &task,
                    "ASSIGNMENT_WORKTREE_IGNORED_OUTPUT_KEEP_BOTH_AUTO",
                );
                assert_eq!(authorization.len(), 1);
                assert_eq!(authorization[0].1["consultation_event"], settled.0);
                assert!(events(
                    &store,
                    &task,
                    "ASSIGNMENT_WORKTREE_IGNORED_OUTPUT_KEEP_BOTH"
                )
                .is_empty());
                let verified = wait(
                    "automatic transfer preserves mandatory verification",
                    || {
                        events(&store, &task, "VERIFICATION_PASSED")
                            .into_iter()
                            .next()
                    },
                )
                .await;
                assert_eq!(
                    events(&store, &task, "ASSIGNMENT_WORKTREE_INTEGRATED").len(),
                    1
                );
                files(&root, &source, failed, true)?;
                Some(verified.0)
            } else {
                assert_ne!(settled.1["outcome"], "ask_owner");
                assert!(events(
                    &store,
                    &task,
                    "ASSIGNMENT_WORKTREE_IGNORED_OUTPUT_KEEP_BOTH_AUTO"
                )
                .is_empty());
                files(&root, &source, failed, false)?;
                None
            };
            exact_pngs()?;
            let before = evidence(&store, &task)?;
            assert_eq!(before.0.len(), 1);
            assert_eq!(before.1.len(), 1);
            assert_eq!(before.2.len(), usize::from(automatic));
            assert_eq!(before.3.len(), usize::from(automatic));
            let started = events(&store, &task, "ASSIGNMENT_WORKTREE_CONSULTATION_STARTED").len();
            assert_eq!(started, 2);
            service.stop().await?;
            runner.await.unwrap()?;
            drop(service);
            drop(store);
            let resumed = Service::bind_native(fixture.config(), Arc::new(Routes)).await?;
            resumed.activate(&project).await?;
            let runner = tokio::spawn(resumed.clone().serve());
            let store = fixture.store();
            observe_web(&resumed, "restarted", &project, &card, &execution, "-").await?;
            assert_eq!(evidence(&store, &task)?, before);
            let resumed_attempts =
                events(&store, &task, "ASSIGNMENT_WORKTREE_CONSULTATION_STARTED").len();
            assert_eq!(resumed_attempts, started);
            let mut third_outcome = None;
            if refused {
                let request = settled.1["request_event"].as_i64().unwrap();
                expire_checkout_backoff(&store, &task, settled.0)?;
                let second = failed_checkout_attempt(&store, &task, request, settled.0).await;
                assert_eq!(evidence(&store, &task)?, before);
                exact_pngs()?;
                files(&root, &source, failed, false)?;
                std::fs::write(root.join("scenario.txt"), "android-checkout-recovery-auto")?;
                expire_checkout_backoff(&store, &task, second.0)?;
                let verified = wait(
                    "same exact checkout recovers on the third coordinator turn",
                    || {
                        events(&store, &task, "VERIFICATION_PASSED")
                            .into_iter()
                            .next()
                    },
                )
                .await;
                let final_evidence = evidence(&store, &task)?;
                assert_eq!(&final_evidence.0, &before.0);
                assert_eq!(&final_evidence.1, &before.1);
                assert_eq!(final_evidence.2.len(), 1);
                assert_eq!(final_evidence.3.len(), 1);
                let authorization = events(
                    &store,
                    &task,
                    "ASSIGNMENT_WORKTREE_IGNORED_OUTPUT_KEEP_BOTH_AUTO",
                );
                assert_eq!(authorization.len(), 1);
                assert_eq!(authorization[0].1["request_event"], request);
                assert_eq!(
                    events(&store, &task, "ASSIGNMENT_WORKTREE_CONSULTATION_STARTED")
                        .into_iter()
                        .filter(|(_, detail)| detail["request_event"] == request)
                        .count(),
                    3
                );
                third_outcome = Some(verified.0);
            }
            exact_pngs()?;
            files(&root, &source, failed, true)?;
            resumed.stop().await?;
            runner.await.unwrap()?;
            *DIAGNOSTIC.lock().unwrap() = None;
            println!(
                "checkout_consultation_web {}",
                json!({"automatic":automatic,
                "task":task,"consultation_outcome":settled.1["outcome"],"settled":settled.0,
                "verification":command,"third_verification":third_outcome,"before_after":before})
            );
            return Ok(());
        }
        let offered = wait(
            "typed keep-both disposition points to exact PNG blocker",
            || {
                events(&store, &task, "USER_QUESTION_REQUESTED")
                    .into_iter()
                    .find(|(_, q)| {
                        q["assignment_ref"] == SOURCE && q["ignored_output_blocker_event"].is_i64()
                    })
            },
        )
        .await;
        const ACTION: &str = "Keep both file versions and continue the required transfer";
        let decision = list(&service, &project, &execution)
            .await?
            .into_iter()
            .find(|q| q["questionId"] == offered.1["question_id"])
            .expect("typed optionable decision");
        let index = decision["options"]
            .as_array()
            .unwrap()
            .iter()
            .position(|o| o["label"] == ACTION)
            .unwrap();
        observe_web(&service, "settled", &project, &card, &execution, ACTION).await?;
        exact_pngs()?;
        assert!(!root.join("android/Native.kt").exists());
        if legacy {
            // Retain the already-published owner card as it existed before the
            // consultation policy. Only the disposable fixture's consultation
            // records are removed to model that pre-update store.
            service.stop().await?;
            runner.await.unwrap()?;
            drop(service);
            store.write(|db| {
                db.execute("DELETE FROM runtime_events WHERE task_id=?
                    AND type IN ('ASSIGNMENT_WORKTREE_CONSULTATION_REQUESTED',
                        'ASSIGNMENT_WORKTREE_CONSULTATION_STARTED','ASSIGNMENT_WORKTREE_CONSULTATION_SETTLED')", [&task])?;
                if planning_legacy {
                    let old = offered.1["question_id"].as_str().unwrap();
                    assert_eq!(db.execute("UPDATE runtime_events
                         SET payload_json=json_set(payload_json,'$.node_question',json('false'),'$.resume_state','PLANNING')
                         WHERE task_id=? AND type='USER_QUESTION_REQUESTED'
                           AND json_extract(payload_json,'$.question_id')=?",
                         (&task, old))?,1);
                    assert_eq!(db.execute("UPDATE runtime_tasks SET state='WAITING_USER' WHERE task_id=?", [&task])?,1);
                    if independent_owner_question {
                        db.execute("INSERT INTO pending_questions (id,task_id,assignment_ref,dedup_key,text,options_json,status,created_at)
                            VALUES ('separate-owner',?,NULL,'separate-owner','Which independent product option should be used?','[]','open',?)",
                            (&task, cortex_core::now()))?;
                        event_tx(db, &task, "USER_QUESTION_REQUESTED",
                            json!({"question_id":"separate-owner","node_question":false}))?;
                    }
                }
                Ok(())
            })?;
            drop(store);
            std::fs::write(
                root.join("scenario.txt"),
                "android-checkout-recovery-refused",
            )?;
            let resumed = Service::bind_native(fixture.config(), Arc::new(Routes)).await?;
            resumed.activate(&project).await?;
            let runner = tokio::spawn(resumed.clone().serve());
            let store = fixture.store();
            let first_refusal = wait(
                "legacy open card survives unavailable coordinator decision",
                || {
                    events(&store, &task, "ASSIGNMENT_WORKTREE_CONSULTATION_SETTLED")
                        .into_iter()
                        .next()
                },
            )
            .await;
            let request = first_refusal.1["request_event"].as_i64().unwrap();
            let pending = list(&resumed, &project, &execution).await?;
            assert!(pending
                .iter()
                .any(|q| q["questionId"] == offered.1["question_id"] && q["status"] == "pending"));
            expire_checkout_backoff(&store, &task, first_refusal.0)?;
            let second_refusal =
                failed_checkout_attempt(&store, &task, request, first_refusal.0).await;
            assert_eq!(evidence(&store, &task)?.0.len(), 2);
            assert!(events(&store, &task, "ASSIGNMENT_WORKTREE_DISPOSITION_SUPERSEDED").is_empty());
            exact_pngs()?;
            std::fs::write(root.join("scenario.txt"), "android-checkout-recovery-auto")?;
            // Recreate a request made by a pre-upgrade runtime that did not
            // recognize the same two PNG versions. Its expired retry precedes
            // the new request in the durable queue.
            store.write(|db| {
                assert_eq!(db.execute(
                    "UPDATE runtime_events SET payload_json=json_set(payload_json,
                         '$.basis','pre-upgrade-basis','$.subject.pair',null)
                     WHERE task_id=? AND id=? AND type='ASSIGNMENT_WORKTREE_CONSULTATION_REQUESTED'",
                    (&task, request),
                )?, 1);
                Ok(())
            })?;
            expire_checkout_backoff(&store, &task, second_refusal.0)?;
            let superseded = wait(
                "proven integration supersedes old unanswered decision",
                || {
                    events(&store, &task, "ASSIGNMENT_WORKTREE_DISPOSITION_SUPERSEDED")
                        .into_iter()
                        .find(|(_, q)| q["question_id"] == offered.1["question_id"])
                },
            )
            .await;
            assert!(
                events(&store, &task, "ASSIGNMENT_WORKTREE_CONSULTATION_SETTLED")
                    .iter()
                    .any(|(_, event)| event["request_event"] == request
                        && event["outcome"] == "basis_changed")
            );
            if planning_legacy {
                exact_pngs()?;
                files(&root, &source, failed, true)?;
                assert_eq!(
                    events(&store, &task, "ASSIGNMENT_WORKTREE_INTEGRATED").len(),
                    1
                );
                let old = offered.1["question_id"].as_str().unwrap();
                let (status, answer): (String, Option<String>) = store.read(|db| {
                    Ok(db.query_row(
                        "SELECT status,answer_text FROM pending_questions WHERE id=? AND task_id=?",
                        (old, &task),
                        |row| Ok((row.get(0)?, row.get(1)?)),
                    )?)
                })?;
                assert_eq!((status, answer), ("superseded".into(), None));
                if independent_owner_question {
                    assert!(list(&resumed, &project, &execution)
                        .await?
                        .iter()
                        .any(|q| q["questionId"] == "separate-owner" && q["status"] == "pending"));
                    assert_eq!(
                        store
                            .read(|db| cortex_core::lifecycle::domain::task_tx(db, &task))?
                            .0,
                        cortex_core::TaskState::WaitingUser
                    );
                } else {
                    assert!(
                        events(&store, &task, "NATIVE_COORDINATOR_RELAUNCH_REQUIRED")
                            .iter()
                            .any(|(_, detail)| detail["question_id"] == old
                                && detail["resume_state"] == "PLANNING")
                    );
                }
                observe_web(&resumed, "restarted", &project, &card, &execution, "-").await?;
                resumed.stop().await?;
                runner.await.unwrap()?;
                *DIAGNOSTIC.lock().unwrap() = None;
                println!(
                    "checkout_consultation_legacy_plan_web {}",
                    json!({
                        "task":task,"superseded":superseded.0,"independent_owner_preserved":independent_owner_question,
                        "scope_resumed":!independent_owner_question
                    })
                );
                return Ok(());
            }
            let verification = wait("mandatory check survives old-card resolution", || {
                events(&store, &task, "VERIFICATION_PASSED")
                    .into_iter()
                    .next()
            })
            .await;
            let card_status: (String, Option<String>) = store.read(|db| {
                Ok(db.query_row(
                    "SELECT status,answer_text FROM pending_questions WHERE id=? AND task_id=?",
                    (offered.1["question_id"].as_str().unwrap(), &task),
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )?)
            })?;
            assert_eq!(card_status, ("superseded".into(), None));
            let exact = evidence(&store, &task)?;
            assert_eq!(exact.0.len(), 2);
            assert_eq!(exact.1.len(), 1);
            assert_eq!(exact.2.len(), 1);
            assert_eq!(exact.3.len(), 1);
            assert_eq!(
                events(
                    &store,
                    &task,
                    "ASSIGNMENT_WORKTREE_IGNORED_OUTPUT_KEEP_BOTH_AUTO"
                )
                .len(),
                1
            );
            exact_pngs()?;
            files(&root, &source, failed, true)?;
            observe_web(&resumed, "restarted", &project, &card, &execution, "-").await?;
            assert_eq!(evidence(&store, &task)?, exact);
            resumed.stop().await?;
            runner.await.unwrap()?;
            *DIAGNOSTIC.lock().unwrap() = None;
            println!(
                "checkout_consultation_legacy_web {}",
                json!({"task":task,"superseded":superseded.0,
                "question":offered.1["question_id"],"answer_absent":true,"transfer":exact.2[0],
                "command":exact.3[0],"verified":verification.0})
            );
            return Ok(());
        }
        let request = choose_at(
            &project,
            &execution,
            &decision,
            "exact-ignored-keep-both",
            index,
        );
        let receipt = service.workspace(request.clone()).await?;
        let transfer = wait(
            "physical transfer follows the exact owner keep-both",
            || {
                events(&store, &task, "ASSIGNMENT_WORKTREE_INTEGRATED")
                    .into_iter()
                    .find(|(_, q)| q["assignment_ref"] == SOURCE)
            },
        )
        .await;
        let choice = events(
            &store,
            &task,
            "ASSIGNMENT_WORKTREE_IGNORED_OUTPUT_KEEP_BOTH",
        );
        assert_eq!(choice.len(), 1);
        assert!(choice[0].0 < transfer.0);
        assert_eq!(
            choice[0].1["blocker_event"],
            offered.1["ignored_output_blocker_event"]
        );
        exact_pngs()?;
        let next = wait("next eligible owner step is scheduled", || {
            events(&store, &task, "ASSIGNMENT_CREATED")
                .into_iter()
                .find(|(id, q)| *id > transfer.0 && q["node"] == "glue_port")
        })
        .await;
        let verification = wait("mandatory verification passed", || {
            events(&store, &task, "VERIFICATION_PASSED")
                .into_iter()
                .next()
        })
        .await;
        let before = evidence(&store, &task)?;
        assert_eq!(before.0.len(), 2);
        assert_eq!(before.1.len(), 2);
        assert_eq!(before.2.len(), 1);
        assert_eq!(before.3.len(), 1);
        service.stop().await?;
        runner.await.unwrap()?;
        drop(service);
        drop(store);
        let resumed = Service::bind_native(fixture.config(), Arc::new(Routes)).await?;
        resumed.activate(&project).await?;
        let runner = tokio::spawn(resumed.clone().serve());
        let store = fixture.store();
        assert_eq!(resumed.workspace(request).await?, receipt);
        observe_web(&resumed, "restarted", &project, &card, &execution, ACTION).await?;
        assert_eq!(evidence(&store, &task)?, before);
        exact_pngs()?;
        files(&root, &source, failed, true)?;
        for index in 0..9 {
            let path = format!("android/retained-{index}.txt");
            let expected = format!("retained {index}\n");
            assert_eq!(std::fs::read_to_string(source.join(&path))?, expected);
            assert_eq!(std::fs::read_to_string(root.join(path))?, expected);
        }
        resumed.stop().await?;
        runner.await.unwrap()?;
        *DIAGNOSTIC.lock().unwrap() = None;
        println!(
            "keep_both_web {}",
            json!({"task":task,"blocked_question":offered.1["question_id"],
            "keep_both_event":choice[0].0,"physical_transfer":transfer.0,"next_assignment":next.0,
            "verification":verification.0,"restart":before,"source_png_preserved":true,"target_png_preserved":true,"additional_files_verified":9})
        );
        return Ok(());
    }
    if std::env::var_os("CORTEX_TRANSFER_BLOCKED_RETRY").is_some() {
        assert!(
            failed,
            "the concrete conflict fixture retains a failed result"
        );
        let target = root.join("android/Legacy.kt");
        std::fs::write(&target, "owner version\n")?;
        let initial_request = choose(&project, &execution, &first, "repeat-required");
        service.workspace(initial_request).await?;
        wait("genuine conflict was recorded", || {
            events(&store, &task, "USER_QUESTION_REQUESTED")
                .into_iter()
                .find(|(_, q)| {
                    q["assignment_ref"] == SOURCE && q["reason"] == "assignment_worktree_conflict"
                })
        })
        .await;
        let retry = list(&service, &project, &execution)
            .await?
            .into_iter()
            .find(|q| {
                q["status"] == "pending"
                    && q["options"][1]["label"] == "Retry integration after reconciliation"
            })
            .expect("visible exact pending retry");
        observe_web(
            &service,
            "settled",
            &project,
            &card,
            &execution,
            "Retry integration after reconciliation",
        )
        .await?;
        let retry_request = choose(
            &project,
            &execution,
            &retry,
            "retry-with-identical-conflict",
        );
        let receipt = service.workspace(retry_request.clone()).await?;
        let blocked = wait(
            "same observed conflict results in a single actionable status card",
            || {
                events(&store, &task, "USER_QUESTION_REQUESTED")
                    .into_iter()
                    .find(|(_, q)| q["assignment_ref"] == SOURCE && q["retry_blocked"] == true)
            },
        )
        .await;
        assert_eq!(
            blocked.1["options"],
            json!(["Keep the worktree and continue"])
        );
        assert!(blocked.1["description"]
            .as_str()
            .unwrap()
            .contains("android/Legacy.kt"));
        let card_state = list(&service, &project, &execution)
            .await?
            .into_iter()
            .find(|q| q["questionId"] == blocked.1["question_id"])
            .expect("owner can see blocker");
        assert_eq!(card_state["status"], "pending");
        assert_eq!(card_state["options"].as_array().unwrap().len(), 1);
        assert_eq!(std::fs::read_to_string(&target)?, "owner version\n");
        assert_eq!(
            std::fs::read_to_string(source.join("android/Native.kt"))?,
            "replacement Android source\n"
        );
        assert!(!root.join("android/Native.kt").exists());
        assert!(!source.join("android/Legacy.kt").exists());
        observe_web(
            &service,
            "blocked",
            &project,
            &card,
            &execution,
            "The transfer is still blocked",
        )
        .await?;
        let before = evidence(&store, &task)?;
        assert_eq!(before.0.len(), 3);
        assert_eq!(before.1.len(), 2);
        assert!(before.2.is_empty() && before.3.is_empty());
        service.stop().await?;
        runner.await.unwrap()?;
        drop(service);
        drop(store);

        let resumed = Service::bind_native(fixture.config(), Arc::new(Routes)).await?;
        resumed.activate(&project).await?;
        let runner = tokio::spawn(resumed.clone().serve());
        let store = fixture.store();
        assert_eq!(resumed.workspace(retry_request).await?, receipt);
        observe_web(
            &resumed,
            "restarted",
            &project,
            &card,
            &execution,
            "The transfer is still blocked",
        )
        .await?;
        assert_eq!(evidence(&store, &task)?, before);
        assert_eq!(std::fs::read_to_string(&target)?, "owner version\n");
        let visible = list(&resumed, &project, &execution)
            .await?
            .into_iter()
            .find(|q| q["questionId"] == blocked.1["question_id"])
            .expect("same persisted blocker");
        assert_eq!(visible["status"], "pending");
        assert_eq!(visible["options"].as_array().unwrap().len(), 1);

        std::fs::write(&target, "original Android source\n")?;
        wait(
            "physical transfer resumes after the exact owner edit",
            || (evidence(&store, &task).unwrap().2.len() == 1).then_some(()),
        )
        .await;
        wait(
            "required verification retained after changed-input recovery",
            || {
                events(&store, &task, "VERIFICATION_PASSED")
                    .into_iter()
                    .next()
            },
        )
        .await;
        let after = evidence(&store, &task)?;
        assert_eq!(after.0, before.0);
        assert_eq!(after.1, before.1);
        assert_eq!(after.2.len(), 1);
        assert_eq!(after.3.len(), 1);
        files(&root, &source, failed, true)?;
        resumed.stop().await?;
        runner.await.unwrap()?;
        *DIAGNOSTIC.lock().unwrap() = None;
        println!(
            "blocked_retry_web {}",
            json!({"task":task,"blocked_question":blocked.1["question_id"],"restart":before,"completed":after})
        );
        return Ok(());
    }
    let answer = choose(&project, &execution, &first, "repeat-required");
    let receipt = service.workspace(answer.clone()).await?;
    let question = first["questionId"].as_str().unwrap();
    let saved: (String, String) = store.read(|db| {
        Ok(db.query_row(
            "SELECT status,answer_text FROM pending_questions WHERE id=? AND task_id=?",
            (question, &task),
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?)
    })?;
    assert_eq!(
        saved,
        ("answered".into(), "Keep integration required".into())
    );
    assert_eq!(service.workspace(answer.clone()).await?, receipt);
    wait("recovery transfers or records a retry decision", || {
        let state = evidence(&store, &task).unwrap();
        (!state.2.is_empty() || state.0.len() > question_count_at_answer).then_some(())
    })
    .await;
    if !evidence(&store, &task)?.2.is_empty() {
        wait(
            "the compatible next step is assigned after physical transfer",
            || {
                events(&store, &task, "ASSIGNMENT_CREATED")
                    .into_iter()
                    .find(|(_, row)| row["node"] == "glue_port")
            },
        )
        .await;
        wait("mandatory verification reaches a settled pass", || {
            events(&store, &task, "VERIFICATION_PASSED")
                .into_iter()
                .next()
        })
        .await;
        let mandatory: Vec<_> = events(&store, &task, "NATIVE_COMMAND_STARTED")
            .into_iter()
            .filter(|(_, row)| row["argv"] == json!(REQUIRED_CHECK))
            .collect();
        assert_eq!(mandatory.len(), 1, "mandatory check ran once");
    }
    let before = evidence(&store, &task)?;
    let decision = list(&service, &project, &execution)
        .await?
        .into_iter()
        .find(|q| {
            q["status"] == "pending"
                && q["options"][1]["label"] == "Retry integration after reconciliation"
        });
    let transferred = !before.2.is_empty();
    files(&root, &source, failed, transferred)?;
    assert_eq!(before.1.len(), 1);
    assert_eq!(before.2.len(), usize::from(transferred));
    assert_ne!(transferred, decision.is_some(), "open retry or transferred");
    let expected = if transferred {
        "-"
    } else {
        "Retry integration after reconciliation"
    };
    observe_web(&service, "settled", &project, &card, &execution, expected).await?;
    service.stop().await?;
    runner.await.unwrap()?;
    drop(service);
    drop(store);

    let resumed = Service::bind_native(fixture.config(), Arc::new(Routes)).await?;
    resumed.activate(&project).await?;
    let runner = tokio::spawn(resumed.clone().serve());
    let store = fixture.store();
    assert_eq!(resumed.workspace(answer).await?, receipt);
    let reopened = list(&resumed, &project, &execution)
        .await?
        .into_iter()
        .find(|q| {
            q["status"] == "pending"
                && q["options"][1]["label"] == "Retry integration after reconciliation"
        });
    assert_eq!(
        reopened.as_ref().map(|q| &q["questionId"]),
        decision.as_ref().map(|q| &q["questionId"])
    );
    observe_web(&resumed, "restarted", &project, &card, &execution, expected).await?;
    assert_eq!(evidence(&store, &task)?.0, before.0);
    assert_eq!(evidence(&store, &task)?.1, before.1);
    assert_eq!(evidence(&store, &task)?.2, before.2);
    assert_eq!(evidence(&store, &task)?.3, before.3);
    files(&root, &source, failed, transferred)?;
    if let Some(reopened) = reopened {
        let retry = choose(&project, &execution, &reopened, "repeat-open-retry");
        match resumed.workspace(retry.clone()).await {
            Ok(receipt) => {
                assert_eq!(resumed.workspace(retry).await?, receipt);
                wait("unchanged retry settles or opens a new card", || {
                    let snapshot = evidence(&store, &task).unwrap();
                    (snapshot.2.len() > before.2.len() || snapshot.0.len() > before.0.len())
                        .then_some(())
                })
                .await;
            }
            Err(error) => println!("repeat_owner_answer_refused {}", error),
        }
    }
    resumed.stop().await?;
    runner.await.unwrap()?;
    drop(resumed);
    let after = evidence(&store, &task)?;
    let reasons: Vec<_> = events(&store, &task, "USER_QUESTION_REQUESTED")
        .into_iter()
        .filter(|(_, row)| row["assignment_ref"] == SOURCE)
        .map(|(id, row)| json!([id, row["reason"]]))
        .collect();
    let source_only_evidence = if source_only_dependencies() {
        let retained = events(&store, &task, "ASSIGNMENT_WORKTREE_IGNORED_RETAINED");
        assert_eq!(retained.len(), 1);
        assert_eq!(
            retained[0].1["directories"],
            json!([
                "node_modules/.cache",
                "packages/python/local-env",
                "packages/ui/node_modules",
                "tools/rust/target"
            ])
        );
        assert_eq!(
            after.0.len(),
            1,
            "dependencies must not create another question"
        );
        Some(
            json!({"event":retained[0].0,"directories":retained[0].1["directories"],
                   "source_preserved":true,"target_absent":true}),
        )
    } else {
        None
    };
    println!(
        "repeat_chain {}",
        json!({"failed_with_result":failed,"task":task,"initial":before,"after":after,"reasons":reasons,
        "transferred":transferred,"source_files_preserved":true,
        "source_only_dependencies":source_only_evidence,
        "npm_pair":(!failed && !source_only_dependencies()).then(||json!({"assignment_ref":SOURCE,"source_mode":"0700","target_mode_before":"0755",
                                            "target_mode_after":"0755","bytes_identical":true}))})
    );
    *DIAGNOSTIC.lock().unwrap() = None;
    files(&root, &source, failed, transferred)?;
    assert!(
        transferred || after.0 == before.0,
        "unchanged evidence opened a duplicate recovery card"
    );
    assert!(
        transferred,
        "required transfer still blocked on the frozen candidate"
    );
    Ok(())
}

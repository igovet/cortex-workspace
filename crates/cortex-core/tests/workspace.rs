mod support;
use cortex_core::{workspace::create_draft, Store};
use serde_json::{json, Value};
use support::{count, Project};

fn setup() -> (Project, Store) {
    let p = Project::new();
    let s = p.open();
    s.write(|db| {
        db.execute(
            "INSERT INTO workspace_projects VALUES ('p',?,'owner','now',1)",
            [p.0.to_str().unwrap()],
        )?;
        Ok(())
    })
    .unwrap();
    (p, s)
}
fn command() -> Value {
    json!({"protocol":{"major":1,"minor":8},"requestId":"create","projectId":"p","actorId":"owner",
        "operation":"tasks.create","target":"p","expectedVersion":"0","ownerEpoch":null,
        "payload":{"description":"Новая задача\n😀","checkout":{"kind":"main"}}})
}
#[test]
fn workspace_resume_keeps_an_open_question_reachable_after_large_decision_history() {
    use cortex_core::{
        lifecycle::{domain, skill_proposals},
        workspace::{control, start_native},
        TaskState,
    };
    let (p, s) = setup();
    let draft = create_draft(&s, "p", "owner", &command()).unwrap().receipt;
    let started = start_native(
        &s,
        "p",
        "owner",
        &start_command(draft["target"].as_str().unwrap(), "start"),
    )
    .unwrap();
    let task = started["task"].as_str().unwrap();
    let execution = started["receipt"]["target"].as_str().unwrap();
    let answer_text = "é🪶\\\"".repeat(1500);
    let (questions, pending) = s.write(|db| {
        let binding = control::binding(db, p.0.to_str().unwrap(), "p", "owner", execution)?;
        // Retained answers may have come from earlier revisions of a reopened task.
        let mut questions = Vec::new();
        for index in 0..8 {
            let id = format!("historical-{index}");
            db.execute(
                "INSERT INTO pending_questions (id,task_id,dedup_key,text,options_json,status,created_at,
                    answer_text,answer_source,answered_at)
                 VALUES (?1,?2,?1,?3,'[\"Yes\",\"No\"]','answered',?4,?5,'text',?4)",
                (&id, task, format!("Historical question {index}?"), "2026-01-01T00:00:00Z", &answer_text),
            )?;
            questions.push(id);
        }
        let question = skill_proposals::request(db, &p.0, task, "coordinator", "pending-question",
            &json!({"question":"Choose the subtitle","recommended":1,"options":["Use the short subtitle","Keep the full subtitle"]}))?;
        let pending = question["question_id"].as_str().unwrap().to_owned();
        let version = domain::pause_version_tx(db, task)?;
        domain::owner_pause_tx(db, task, &binding.owner, "pause", false, version)?;
        assert_eq!(domain::task_tx(db, task)?.0, TaskState::Paused);
        Ok((questions, pending))
    }).unwrap();

    let read = |limit: u64, cursor: Value| {
        control::decisions(
            &s,
            "p",
            "owner",
            &json!({"operation":"decisions.list","target":execution,"limit":limit,"cursor":cursor}),
        )
    };
    // A one-item page already worked; this is not a malformed decision.
    let small = read(1, Value::Null).unwrap();
    assert_eq!(small["items"][0]["questionId"], questions[0]);
    assert_eq!(small["items"][0]["answerText"], answer_text);

    s.write(|db| {
        let binding = control::binding(db, p.0.to_str().unwrap(), "p", "owner", execution)?;
        let version = domain::pause_version_tx(db, task)?;
        domain::owner_pause_tx(db, task, &binding.owner, "resume", true, version)?;
        assert_eq!(domain::task_tx(db, task)?.0, TaskState::WaitingUser);
        Ok(())
    })
    .unwrap();

    let first = read(100, Value::Null).unwrap();
    assert!(first["nextCursor"].is_string());
    let revision = first["decisionRevision"].clone();
    let mut cards = first["items"].as_array().unwrap().clone();
    let mut cursor = first["nextCursor"].clone();
    while !cursor.is_null() {
        let page = read(100, cursor.clone()).unwrap();
        assert_eq!(page["decisionRevision"], revision);
        assert_ne!(page["nextCursor"], cursor);
        let items = page["items"].as_array().unwrap();
        assert!(!items.is_empty());
        cards.extend_from_slice(items);
        cursor = page["nextCursor"].clone();
    }
    assert_eq!(cards.len(), questions.len() + 1);
    for (card, question) in cards.iter().zip(&questions) {
        assert_eq!(card["questionId"], *question);
        assert_eq!(card["answerText"], answer_text);
    }
    let card = cards.last().unwrap();
    assert_eq!(card["questionId"], pending);
    assert_eq!(card["status"], "pending");
    assert_eq!(card["allowedOperations"], json!(["decisions.answer"]));
    control::answer(&s, "p", "owner", &json!({
        "requestId":"answer-final","target":card["decisionId"],"expectedVersion":card["version"],"ownerEpoch":card["ownerEpoch"],
        "payload":{"executionId":execution,"acpSessionId":card["acpSessionId"],"batchId":null,"answers":[{
            "decisionId":card["decisionId"],"questionId":pending,"expectedVersion":card["version"],
            "optionId":card["options"][0]["optionId"],"text":""
        }]}
    })).unwrap();
    assert_eq!(
        s.read(|db| domain::task_tx(db, task)).unwrap().0,
        TaskState::Planning
    );
    assert_eq!(
        read(100, first["nextCursor"].clone()).unwrap_err().code(),
        "invalid_cursor"
    );

    // If even one card cannot fit, keep the genuine refusal instead of hiding it
    // or handing out an empty page that can never advance.
    s.write(|db| {
        db.execute(
            "UPDATE pending_questions SET answer_text=? WHERE id=?",
            (
                "x".repeat(workspace_protocol::PAGE_CONTENT_BYTES),
                &questions[0],
            ),
        )?;
        Ok(())
    })
    .unwrap();
    assert_eq!(
        read(100, Value::Null).unwrap_err().code(),
        "native_decision_page_unavailable"
    );
}

#[test]
fn native_draft_commits_options_receipt_and_outbox_without_a_runtime_task() {
    let (_p, s) = setup();
    let c = command();
    let first = create_draft(&s, "p", "owner", &c).unwrap();
    assert!(first.fresh);
    assert_eq!(first.receipt["outcome"], "recorded");
    workspace_protocol::validate("Receipt", &first.receipt).unwrap();
    assert_eq!(count(&s, "workspace_tasks"), 1);
    assert_eq!(count(&s, "workspace_requests"), 1);
    assert_eq!(count(&s, "workspace_outbox"), 2);
    assert_eq!(count(&s, "runtime_tasks"), 0);
    let replay = create_draft(&s, "p", "owner", &c).unwrap();
    assert!(!replay.fresh);
    assert_eq!(replay.receipt, first.receipt);
    assert_eq!(count(&s, "workspace_outbox"), 2);
    s.read(|db| {
        let options: String =
            db.query_row("SELECT options_json FROM workspace_task_options", [], |r| {
                r.get(0)
            })?;
        assert_eq!(
            serde_json::from_str::<Value>(&options)?,
            json!({"checkout":{"kind":"main"}})
        );
        Ok(())
    })
    .unwrap();
    let mut changed = c.clone();
    changed["payload"]["description"] = json!("different");
    assert_eq!(
        create_draft(&s, "p", "owner", &changed).unwrap().receipt["outcome"],
        "payload_conflict"
    );
    assert_eq!(count(&s, "workspace_tasks"), 1);
}
#[test]
fn unauthorized_or_unsupported_writes_never_fall_through_or_change_data() {
    let (_p, s) = setup();
    assert!(create_draft(&s, "p", "forged", &command()).is_err());
    let mut c = command();
    c["payload"]["description"] = json!(" \n ");
    assert!(create_draft(&s, "p", "owner", &c).is_err());
    // A file that breaks a wire limit or rule is refused before anything is stored.
    for (n, bad) in [
        json!([{"name":"../a.txt","mimeType":"text/plain","data":"YQ=="}]),
        json!([{"name":"a\\b.txt","mimeType":"text/plain","data":"YQ=="}]),
        json!([{"name":"a.txt","mimeType":"text","data":"YQ=="}]),
        json!([{"name":"a.txt","mimeType":"text/plain","data":"YQ"}]),
        json!([{"name":"a.txt","mimeType":"text/plain","data":"YR=="}]),
        json!((0..9).map(|i| json!({"name":format!("{i}.txt"),"mimeType":"text/plain","data":"YQ=="})).collect::<Vec<_>>()),
        json!([{"name":"big.bin","mimeType":"application/octet-stream","data":"A".repeat(5_592_408)}]),
    ]
    .into_iter()
    .enumerate()
    {
        c = command();
        c["requestId"] = json!(format!("bad-{n}"));
        c["payload"]["attachments"] = bad;
        let refused = create_draft(&s, "p", "owner", &c).err().map(|e| e.code());
        // The count rule is also in the wire schema, which refuses first.
        assert!(matches!(refused, Some("invalid_attachments" | "invalid_workspace_request")), "case {n}: {refused:?}");
    }
    assert_eq!(count(&s, "workspace_tasks"), 0);
    assert_eq!(count(&s, "workspace_requests"), 0);
    assert_eq!(count(&s, "workspace_outbox"), 0);
}
#[test]
fn request_failure_rolls_back_draft_options_and_public_events() {
    let (_p, s) = setup();
    s.write(|db| {
        db.execute_batch("CREATE TRIGGER fail_receipt BEFORE INSERT ON workspace_requests BEGIN SELECT RAISE(ABORT,'injected'); END;")?;
        Ok(())
    }).unwrap();
    assert!(create_draft(&s, "p", "owner", &command()).is_err());
    for table in [
        "workspace_tasks",
        "workspace_task_options",
        "workspace_requests",
        "workspace_outbox",
    ] {
        assert_eq!(count(&s, table), 0);
    }
    s.read(|db| {
        assert_eq!(
            db.query_row("SELECT version FROM workspace_projects", [], |r| r
                .get::<_, i64>(0))?,
            1
        );
        Ok(())
    })
    .unwrap();
}
#[test]
fn concurrent_duplicate_requests_have_one_draft_and_identical_receipts() {
    let (_p, s) = setup();
    let s = std::sync::Arc::new(s);
    let joins: Vec<_> = (0..8)
        .map(|_| {
            let s = s.clone();
            std::thread::spawn(move || create_draft(&s, "p", "owner", &command()).unwrap().receipt)
        })
        .collect();
    let receipts: Vec<_> = joins.into_iter().map(|j| j.join().unwrap()).collect();
    assert!(receipts.iter().all(|r| r == &receipts[0]));
    assert_eq!(count(&s, "workspace_tasks"), 1);
    assert_eq!(count(&s, "workspace_requests"), 1);
}
#[test]
fn receipts_are_digest_compatible_with_the_frozen_adapter_digest() {
    let (_p, s) = setup();
    let c = command();
    create_draft(&s, "p", "owner", &c).unwrap();
    // Frozen once from the retired adapter's canonical JSON digest
    // (sorted keys, compact separators, non-ASCII preserved) of `command()`.
    let frozen = "cb643fa70f8c2e0e5b1c3dbc5e5554043b159176aa54b2995d68d09099bff7b0";
    s.read(|db| {
        let digest: String =
            db.query_row("SELECT digest FROM workspace_requests", [], |r| r.get(0))?;
        assert_eq!(digest, frozen);
        Ok(())
    })
    .unwrap();
    // A pre-existing adapter receipt replays unchanged rather than creating a draft.
    let prior = json!({"requestId":"prior","outcome":"recorded","target":"old-task","entityVersion":"1","recordedAt":"now"});
    s.write(|db| {
        let mut old = c.clone();
        old["requestId"] = json!("prior");
        use sha2::{Digest, Sha256};
        let digest = format!("{:x}", Sha256::digest(serde_json::to_vec(&old)?));
        db.execute(
            "INSERT INTO workspace_requests VALUES ('p','owner','prior','tasks.create',?,?)",
            (digest, prior.to_string()),
        )?;
        Ok(())
    })
    .unwrap();
    let mut old = c;
    old["requestId"] = json!("prior");
    assert_eq!(create_draft(&s, "p", "owner", &old).unwrap().receipt, prior);
    assert_eq!(count(&s, "workspace_tasks"), 1);
}
#[test]
fn invalid_target_is_receipted_without_creating_a_task() {
    let (_p, s) = setup();
    let mut c = command();
    c["target"] = json!("another-project");
    assert_eq!(
        create_draft(&s, "p", "owner", &c).unwrap().receipt["outcome"],
        "invalid_request"
    );
    assert_eq!(
        create_draft(&s, "p", "owner", &c).unwrap().receipt["target"],
        "another-project"
    );
    assert_eq!(count(&s, "workspace_tasks"), 0);
    assert_eq!(count(&s, "workspace_requests"), 1);
}

fn native_task(s: &Store, task: &str) -> cortex_core::ownership::OwnerEpoch {
    let owner = cortex_core::lifecycle::TaskMachine::new(s)
        .create(task, "Goal", "runtime-owner")
        .unwrap();
    s.write(|db| {
        cortex_core::lifecycle::event_tx(
            db,
            task,
            "TASK_CREATED",
            json!({"execution_host":"rust"}),
        )?;
        Ok(())
    })
    .unwrap();
    owner
}
#[test]
fn native_binding_is_idempotent_projects_state_and_rejects_wrong_identities() {
    use cortex_core::{projections::ProjectionReader, workspace::bind_native_execution, OpenMode};
    use workspace_protocol::{
        core::{CoreQuery, Target},
        read::QueryReply,
    };
    let (p, s) = setup();
    let draft = create_draft(&s, "p", "owner", &command()).unwrap().receipt["target"]
        .as_str()
        .unwrap()
        .to_owned();
    let owner = native_task(&s, "runtime");
    assert!(bind_native_execution(&s, "p", "other", &draft, "runtime", &owner).is_err());
    let execution = bind_native_execution(&s, "p", "owner", &draft, "runtime", &owner).unwrap();
    assert_eq!(
        bind_native_execution(&s, "p", "owner", &draft, "runtime", &owner).unwrap(),
        execution
    );
    assert_eq!(count(&s, "workspace_executions"), 1);
    assert_eq!(count(&s, "acp_host_sessions"), 1);
    let r = ProjectionReader::new(
        cortex_core::Store::open(p.key(), OpenMode::LiveReadOnly).unwrap(),
        "p".into(),
        "owner".into(),
    )
    .unwrap();
    let QueryReply::Task(t) = r
        .query(CoreQuery::TaskGet(Target { id: draft.clone() }))
        .unwrap()
        .data
    else {
        panic!()
    };
    assert_eq!(t.execution_id.as_deref(), Some(execution.as_str()));
    assert_ne!(t.execution_state, "unknown");
    let mut stale = owner.clone();
    stale.epoch += 1;
    assert!(bind_native_execution(&s, "p", "owner", &draft, "runtime", &stale).is_err());
    let mut second = command();
    second["requestId"] = json!("second");
    let other = create_draft(&s, "p", "owner", &second).unwrap().receipt["target"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(bind_native_execution(&s, "p", "owner", &other, "runtime", &owner).is_err());
    let legacy = cortex_core::lifecycle::TaskMachine::new(&s)
        .create("legacy", "Legacy", "runtime-owner")
        .unwrap();
    assert_eq!(
        bind_native_execution(&s, "p", "owner", &other, "legacy", &legacy)
            .unwrap_err()
            .code(),
        "native_binding_evidence_invalid"
    );
}
/// Live D3 regression: every draft saved with a chosen model was refused with
/// `native_start_options_unavailable`. Saved settings now start, as in Python
/// `_dispatch_workspace_start`, and reach the coordinator as initial settings.
#[test]
fn saved_model_settings_start_and_record_initial_settings_and_access_mode() {
    use cortex_core::{
        workspace::{draft_settings, start_native},
        OpenMode,
    };
    let (p, s) = setup();
    let start = |target: &str, request: &str| {
        json!({"protocol":{"major":1,"minor":8},"requestId":request,"projectId":"p","actorId":"owner",
            "operation":"tasks.start","target":target,"expectedVersion":"1","ownerEpoch":null,"payload":{}})
    };
    for (n, settings) in [
        json!({"model":"xr_b067806096f03b639ac4fcf2","effort":"high","mode":"auto","language":"ru"}),
        json!({"model":"gpt-6.1-sol","effort":"high","mode":"auto","language":"ru"}),
        json!({"model":"","effort":"","mode":"auto","language":"ru"}),
        json!({"model":"","effort":"","mode":"guarded","language":"ru",
            "coordinator":{"mode":"auto","strategy":"balanced","adaptiveEscalation":true}}),
    ]
    .into_iter()
    .enumerate()
    {
        let mut c = command();
        c["requestId"] = json!(format!("create-{n}"));
        c["payload"]["settings"] = settings.clone();
        let draft = create_draft(&s, "p", "owner", &c).unwrap().receipt["target"]
            .as_str()
            .unwrap()
            .to_owned();
        assert_eq!(
            draft_settings(&s, "p", "owner", &draft).unwrap(),
            Some(settings.clone())
        );
        let started = start_native(&s, "p", "owner", &start(&draft, &format!("start-{n}")))
            .unwrap_or_else(|e| panic!("saved settings refused: {}", e.code()));
        assert_eq!(started["receipt"]["outcome"], "recorded");
        let task = started["task"].as_str().unwrap().to_owned();
        let reopened = Store::open(p.key(), OpenMode::LiveReadOnly).unwrap();
        reopened.read(|db| {
            let recorded: String = db.query_row("SELECT payload_json FROM runtime_events WHERE task_id=? AND type='NATIVE_TASK_SETTINGS'",
                [&task], |r| r.get(0))?;
            assert_eq!(
                serde_json::from_str::<Value>(&recorded)?,
                json!({"settings":settings,"activation":"initial"})
            );
            assert_eq!(cortex_core::access::current(db, &task)?, settings["mode"]);
            let (origin, session): (String, String) = db.query_row(
                "SELECT json_extract(payload_json,'$.origin'),json_extract(payload_json,'$.session_id') FROM runtime_events
                 WHERE task_id=? AND type='NATIVE_ACCESS_SWITCHED'", [&task], |r| Ok((r.get(0)?, r.get(1)?)))?;
            assert_eq!(origin, "acp_pre_task_selection");
            let bound: String = db.query_row("SELECT e.acp_session_id FROM workspace_executions e WHERE e.runtime_task_id=?",
                [&task], |r| r.get(0))?;
            assert_eq!(session, bound);
            Ok(())
        })
        .unwrap();
    }
    // A malformed saved choice is refused with its own reason before any effect.
    let mut c = command();
    c["requestId"] = json!("create-bad");
    let draft = create_draft(&s, "p", "owner", &c).unwrap().receipt["target"]
        .as_str()
        .unwrap()
        .to_owned();
    s.write(|db| {
        db.execute("UPDATE workspace_task_options SET options_json=? WHERE task_id=?",
            (json!({"checkout":{"kind":"main"},"settings":{"model":"gpt-6.1-sol","effort":"high","mode":"root","language":"ru"}}).to_string(), &draft))?;
        Ok(())
    })
    .unwrap();
    let tasks = count(&s, "runtime_tasks");
    assert_eq!(
        draft_settings(&s, "p", "owner", &draft).unwrap_err().code(),
        "native_task_settings_invalid"
    );
    assert_eq!(
        start_native(&s, "p", "owner", &start(&draft, "start-bad"))
            .unwrap_err()
            .code(),
        "native_task_settings_invalid"
    );
    assert_eq!(count(&s, "runtime_tasks"), tasks);
    assert_eq!(draft_settings(&s, "p", "owner", "missing").unwrap(), None);
}
fn start_command(target: &str, request: &str) -> Value {
    json!({"protocol":{"major":1,"minor":8},"requestId":request,"projectId":"p","actorId":"owner",
        "operation":"tasks.start","target":target,"expectedVersion":"1","ownerEpoch":null,"payload":{}})
}
/// Live D3 remainder: a draft saved with a separate worktree is refused with its
/// own reason (the native host runs sessions only in the project folder), before
/// any runtime task, binding or event exists.
#[test]
fn worktree_draft_is_refused_with_its_own_reason_before_any_effect() {
    use cortex_core::workspace::start_native;
    let (_p, s) = setup();
    let mut c = command();
    c["payload"]["checkout"] = json!({"kind":"worktree"});
    let draft = create_draft(&s, "p", "owner", &c).unwrap().receipt["target"]
        .as_str()
        .unwrap()
        .to_owned();
    let outbox = count(&s, "workspace_outbox");
    assert_eq!(
        start_native(&s, "p", "owner", &start_command(&draft, "start-worktree"))
            .unwrap_err()
            .code(),
        "native_worktree_unavailable"
    );
    for table in ["runtime_tasks", "workspace_executions", "runtime_events"] {
        assert_eq!(count(&s, table), 0, "{table}");
    }
    assert_eq!(count(&s, "workspace_outbox"), outbox);
}
fn git(root: &std::path::Path, args: &[&str]) -> String {
    let out = std::process::Command::new("git")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .args([
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
            "-C",
        ])
        .arg(root)
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap().trim().into()
}

fn worktree_draft(s: &Store) -> String {
    let mut c = command();
    c["payload"]["description"] = json!("Worktree // run");
    c["payload"]["checkout"] = json!({"kind":"worktree"});
    create_draft(s, "p", "owner", &c).unwrap().receipt["target"]
        .as_str()
        .unwrap()
        .into()
}

#[test]
fn automatic_isolated_sprint_starts_bind_distinct_worktrees() {
    use cortex_core::workspace::{
        start_native_worktree_with_policy, worktrees::resolve, NativeExecutionPolicy,
    };
    let (project, store) = setup();
    let machine = Project::new();
    git(&project.0, &["init"]);
    git(&project.0, &["commit", "--allow-empty", "-m", "base"]);

    let mut paths = Vec::new();
    for member in ["first", "second"] {
        let mut create = command();
        create["requestId"] = json!(format!("isolated-create-{member}"));
        create["payload"]["checkout"] = json!({"kind":"worktree"});
        let draft = create_draft(&store, "p", "owner", &create).unwrap().receipt["target"]
            .as_str()
            .unwrap()
            .to_owned();
        let start = start_command(&draft, &format!("isolated-start-{member}"));
        let policy = Some(NativeExecutionPolicy::AutomaticContinuation);
        let first = start_native_worktree_with_policy(
            &store, "p", "owner", &start, &machine.0, policy, true,
        )
        .unwrap();
        let owner = cortex_core::ownership::OwnerEpoch {
            owner: "owner".into(),
            epoch: first["owner"]["epoch"].as_i64().unwrap(),
        };
        let checkout = resolve(&store, first["task"].as_str().unwrap(), &owner).unwrap();
        paths.push(checkout.worktree.unwrap().path);
        let replay = start_native_worktree_with_policy(
            &store, "p", "owner", &start, &machine.0, policy, true,
        )
        .unwrap();
        assert_eq!(replay["fresh"], false);
        assert_eq!(replay["receipt"], first["receipt"]);
    }
    assert_ne!(paths[0], paths[1]);
    assert_eq!(count(&store, "task_workspaces"), 2);
}

#[test]
fn worktree_start_materializes_only_committed_head_and_replays_exactly() {
    use cortex_core::workspace::{start_native_worktree, worktrees::resolve};
    use std::fs;
    let (p, s) = setup();
    let machine = Project::new();
    git(&p.0, &["init"]);
    fs::write(p.0.join("file"), "committed").unwrap();
    fs::write(p.0.join(".gitattributes"), "file filter=external\n").unwrap();
    git(&p.0, &["add", "file", ".gitattributes"]);
    git(&p.0, &["commit", "-m", "base"]);
    let base = git(&p.0, &["rev-parse", "HEAD"]);
    fs::write(p.0.join("file"), "staged").unwrap();
    git(&p.0, &["add", "file"]);
    fs::write(p.0.join("file"), "unstaged").unwrap();
    fs::write(p.0.join("untracked"), "local only").unwrap();

    // A required and broken smudge demonstrates that checkout doesn't run filters.
    git(&p.0, &["config", "filter.external.smudge", "false"]);
    git(&p.0, &["config", "filter.external.required", "true"]);
    let draft = worktree_draft(&s);
    let cmd = start_command(&draft, "worktree");
    let first = start_native_worktree(&s, "p", "owner", &cmd, &machine.0).unwrap();
    let task = first["task"].as_str().unwrap();
    let owner = cortex_core::ownership::OwnerEpoch {
        owner: "owner".into(),
        epoch: first["owner"]["epoch"].as_i64().unwrap(),
    };
    let checkout = resolve(&s, task, &owner).unwrap();
    let w = checkout.worktree.as_ref().unwrap();
    assert_eq!(checkout.logical.root(), p.0);
    assert!(w.path.starts_with(&machine.0));
    assert!(w.branch.starts_with("cw/worktree-run-"));
    assert_eq!(w.branch.rsplit('-').next().unwrap().len(), 12);
    assert_eq!(w.base_sha, base);
    assert_eq!(
        fs::read_to_string(w.path.join("file")).unwrap(),
        "committed"
    );
    assert!(!w.path.join("untracked").exists());
    assert_eq!(fs::read_to_string(p.0.join("file")).unwrap(), "unstaged");
    assert_eq!(git(&p.0, &["show", ":file"]), "staged");
    let outbox = count(&s, "workspace_outbox");
    let replay = start_native_worktree(&s, "p", "owner", &cmd, &p.0).unwrap();
    assert_eq!(replay["fresh"], false);
    assert_eq!(first["receipt"], replay["receipt"]);
    assert_eq!(count(&s, "workspace_outbox"), outbox);
    assert_eq!(count(&s, "task_workspaces"), 1);
    let mut changed = cmd;
    changed["expectedVersion"] = json!("2");
    assert_eq!(
        start_native_worktree(&s, "p", "owner", &changed, &machine.0)
            .unwrap_err()
            .code(),
        "payload_conflict"
    );
    assert_eq!(
        resolve(
            &s,
            task,
            &cortex_core::ownership::OwnerEpoch {
                owner: "owner".into(),
                epoch: owner.epoch + 1
            }
        )
        .unwrap_err()
        .code(),
        "stale_owner"
    );
    git(&w.path, &["update-ref", "--no-deref", "HEAD", &base]);
    assert_eq!(
        resolve(&s, task, &owner).unwrap_err().code(),
        "worktree_unavailable"
    );
}

#[test]
fn project_branch_witness_refuses_checkout_drift_until_the_draft_is_resaved() {
    use cortex_core::workspace::{
        edits::{change, Change},
        start_native,
    };

    let (project, store) = setup();
    git(&project.0, &["init", "-b", "main"]);
    git(&project.0, &["commit", "--allow-empty", "-m", "initial"]);
    git(&project.0, &["branch", "dev"]);
    let mut create = command();
    create["protocol"]["minor"] = json!(21);
    create["payload"]["checkout"] = json!({"kind":"main","existingBranch":"main"});
    let draft = create_draft(&store, "p", "owner", &create).unwrap().receipt["target"]
        .as_str()
        .unwrap()
        .to_owned();

    let outbox = count(&store, "workspace_outbox");
    git(&project.0, &["checkout", "--detach"]);
    assert_eq!(
        start_native(&store, "p", "owner", &start_command(&draft, "detached"))
            .unwrap_err()
            .code(),
        "project_branch_changed"
    );
    git(&project.0, &["switch", "dev"]);
    let mut start = start_command(&draft, "start");
    assert_eq!(
        start_native(&store, "p", "owner", &start)
            .unwrap_err()
            .code(),
        "project_branch_changed"
    );
    for table in ["runtime_tasks", "workspace_executions", "runtime_events"] {
        assert_eq!(count(&store, table), 0, "{table}");
    }
    assert_eq!(count(&store, "workspace_outbox"), outbox);
    assert_eq!(git(&project.0, &["symbolic-ref", "HEAD"]), "refs/heads/dev");

    let version = change(
        &store,
        "p",
        &draft,
        Change::Edit {
            expected: "1",
            payload: &json!({"checkout":{"kind":"main","existingBranch":"dev"}}),
        },
    )
    .unwrap()
    .unwrap();
    start["expectedVersion"] = json!(version);
    let started = start_native(&store, "p", "owner", &start).unwrap();
    assert_eq!(started["fresh"], true);
    assert_eq!(git(&project.0, &["symbolic-ref", "HEAD"]), "refs/heads/dev");
    assert_eq!(count(&store, "task_workspaces"), 0);

    git(&project.0, &["switch", "main"]);
    let replay = start_native(&store, "p", "owner", &start).unwrap();
    assert_eq!(replay["fresh"], false);
    assert_eq!(replay["receipt"], started["receipt"]);
}

#[test]
fn existing_branch_worktree_start_binds_the_named_branch_and_preserves_owner_checkouts() {
    use cortex_core::workspace::{start_native_worktree, worktrees::resolve};
    use std::fs;

    let (project, store) = setup();
    let occupied = Project::new();
    let machine = Project::new();
    git(&project.0, &["init", "-b", "main"]);
    fs::write(project.0.join("file"), "main").unwrap();
    git(&project.0, &["add", "file"]);
    git(&project.0, &["commit", "-m", "main"]);
    let main = git(&project.0, &["rev-parse", "HEAD"]);
    git(&project.0, &["tag", "dev"]);
    git(&project.0, &["branch", "dev"]);
    git(
        &project.0,
        &["worktree", "add", occupied.0.to_str().unwrap(), "dev"],
    );
    fs::write(occupied.0.join("file"), "dev").unwrap();
    git(&occupied.0, &["commit", "-am", "dev"]);
    let dev = git(&occupied.0, &["rev-parse", "HEAD"]);
    git(&project.0, &["update-ref", "refs/remotes/origin/dev", &dev]);
    fs::write(project.0.join("file"), "owner unstaged").unwrap();
    fs::write(project.0.join("private"), "owner untracked").unwrap();

    let mut create = command();
    create["protocol"]["minor"] = json!(21);
    create["payload"]["checkout"] = json!({"kind":"worktree","existingBranch":"dev"});
    let draft = create_draft(&store, "p", "owner", &create).unwrap().receipt["target"]
        .as_str()
        .unwrap()
        .to_owned();
    let blocked = start_command(&draft, "selected-occupied");
    assert_eq!(
        start_native_worktree(&store, "p", "owner", &blocked, &machine.0)
            .unwrap_err()
            .code(),
        "worktree_branch_occupied"
    );
    assert_eq!(count(&store, "runtime_tasks"), 0);
    assert!(fs::read_dir(&machine.0).unwrap().next().is_none());
    assert_eq!(
        git(&occupied.0, &["symbolic-ref", "HEAD"]),
        "refs/heads/dev"
    );
    git(
        &project.0,
        &["worktree", "remove", occupied.0.to_str().unwrap()],
    );

    assert_eq!(
        start_native_worktree(&store, "p", "owner", &blocked, &machine.0)
            .unwrap_err()
            .code(),
        "worktree_branch_occupied"
    );
    let started = start_native_worktree(
        &store,
        "p",
        "owner",
        &start_command(&draft, "selected-free"),
        &machine.0,
    )
    .unwrap();
    let task = started["task"].as_str().unwrap();
    let owner = cortex_core::ownership::OwnerEpoch {
        owner: "owner".into(),
        epoch: started["owner"]["epoch"].as_i64().unwrap(),
    };
    let checkout = resolve(&store, task, &owner).unwrap().worktree.unwrap();
    assert_eq!(checkout.branch, "dev");
    assert_eq!(checkout.base_sha, dev);
    assert_eq!(
        git(&checkout.path, &["symbolic-ref", "HEAD"]),
        "refs/heads/dev"
    );
    assert_eq!(git(&checkout.path, &["rev-parse", "HEAD"]), dev);
    assert_eq!(
        fs::read_to_string(checkout.path.join("file")).unwrap(),
        "dev"
    );
    assert!(!checkout.path.join("private").exists());
    assert_eq!(
        fs::read_to_string(project.0.join("file")).unwrap(),
        "owner unstaged"
    );
    assert_eq!(
        fs::read_to_string(project.0.join("private")).unwrap(),
        "owner untracked"
    );
    assert_eq!(git(&project.0, &["show", ":file"]), "main");
    assert_eq!(
        git(&project.0, &["symbolic-ref", "HEAD"]),
        "refs/heads/main"
    );
    assert_eq!(git(&project.0, &["rev-parse", "HEAD"]), main);
    assert_eq!(
        git(
            &project.0,
            &["for-each-ref", "--format=%(refname)", "refs/heads"]
        ),
        "refs/heads/dev\nrefs/heads/main"
    );

    use cortex_core::workspace::worktrees::{finish_cleanup, queue_close_tx, Cleanup};
    store
        .write(|db| {
            db.execute(
                "UPDATE runtime_tasks SET state='CANCELLED' WHERE task_id=?",
                [task],
            )?;
            queue_close_tx(db, "p", &draft)
        })
        .unwrap();
    let result = finish_cleanup(&store, "p", &draft, Cleanup::Close)
        .unwrap()
        .unwrap();
    assert_eq!(result["status"], "removed");
    assert!(!checkout.path.exists());
    assert_eq!(git(&project.0, &["rev-parse", "refs/heads/dev"]), dev);
    assert_eq!(
        git(&project.0, &["rev-parse", "refs/remotes/origin/dev"]),
        dev
    );
}

#[test]
fn worktree_start_refuses_no_git_unborn_and_existing_path_without_main_fallback() {
    use cortex_core::workspace::start_native_worktree;
    use std::fs;
    let (p, s) = setup();
    let machine = Project::new();
    let draft = worktree_draft(&s);
    let start = |request: &str| {
        start_native_worktree(
            &s,
            "p",
            "owner",
            &start_command(&draft, request),
            &machine.0,
        )
    };
    assert_eq!(
        start("not-git").unwrap_err().code(),
        "worktree_git_required"
    );
    git(&p.0, &["init"]);
    assert_eq!(start("unborn").unwrap_err().code(), "worktree_head_unborn");
    git(&p.0, &["commit", "--allow-empty", "-m", "base"]);
    assert_eq!(
        start("not-git").unwrap_err().code(),
        "worktree_git_required"
    );

    use sha2::{Digest, Sha256};
    let hex = |v: &[u8]| format!("{:x}", Sha256::digest(v));
    let repo = hex(p.0.join(".git").as_os_str().as_encoded_bytes());
    let suffix = hex(draft.as_bytes());
    let collision = machine
        .0
        .join(&repo[..16])
        .join(format!("worktree-run-{}", &suffix[..12]));
    fs::create_dir_all(&collision).unwrap();
    fs::write(collision.join("keep"), "untouched").unwrap();
    assert_eq!(start("collision").unwrap_err().code(), "worktree_collision");
    assert_eq!(
        fs::read_to_string(collision.join("keep")).unwrap(),
        "untouched"
    );
    assert_eq!(count(&s, "runtime_tasks"), 0);
    assert_eq!(count(&s, "task_workspaces"), 0);
}

#[test]
fn a_witnessed_worktree_survives_failed_admission_and_retries_without_new_git_effects() {
    use cortex_core::workspace::start_native_worktree;
    let (p, s) = setup();
    let machine = Project::new();
    git(&p.0, &["init"]);
    git(&p.0, &["commit", "--allow-empty", "-m", "base"]);
    let draft = worktree_draft(&s);
    let cmd = start_command(&draft, "one-start");
    s.write(|db| {
        db.execute_batch(
            "CREATE TRIGGER fixture_fail_admit BEFORE INSERT ON workspace_executions
            BEGIN SELECT RAISE(ABORT, 'fixture injection'); END;",
        )?;
        Ok(())
    })
    .unwrap();
    assert!(start_native_worktree(&s, "p", "owner", &cmd, &machine.0).is_err());
    assert_eq!(count(&s, "runtime_tasks"), 0);
    assert_eq!(count(&s, "task_workspaces"), 0);
    let witness = git(&p.0, &["worktree", "list", "--porcelain"]);
    assert_eq!(
        witness
            .lines()
            .filter(|l| l.starts_with("worktree "))
            .count(),
        2
    );
    assert_eq!(
        start_native_worktree(
            &s,
            "p",
            "owner",
            &start_command(&draft, "second-start"),
            &machine.0
        )
        .unwrap_err()
        .code(),
        "worktree_uncertain"
    );
    s.write(|db| {
        db.execute_batch("DROP TRIGGER fixture_fail_admit;")?;
        Ok(())
    })
    .unwrap();
    let result = start_native_worktree(&s, "p", "owner", &cmd, &p.0).unwrap();
    assert_eq!(result["fresh"], true);
    assert_eq!(git(&p.0, &["worktree", "list", "--porcelain"]), witness);
    assert_eq!(count(&s, "runtime_tasks"), 1);
    assert_eq!(count(&s, "task_workspaces"), 1);
}

/// Live N3: Request changes on a finished native task failed with
/// `task_not_resumable`. As in Python `policy.apply_steering`, an owner message
/// reopens a COMPLETED/FAILED task for a fresh plan; cancelled or owner-closed
/// tasks stay ended.
#[test]
fn owner_message_reopens_a_finished_task_but_not_a_cancelled_or_closed_one() {
    use cortex_core::workspace::{control, start_native};
    let (_p, s) = setup();
    let mut executions = Vec::new();
    for n in 0..3 {
        let mut c = command();
        c["requestId"] = json!(format!("create-{n}"));
        let draft = create_draft(&s, "p", "owner", &c).unwrap().receipt["target"]
            .as_str()
            .unwrap()
            .to_owned();
        let started = start_native(
            &s,
            "p",
            "owner",
            &start_command(&draft, &format!("start-{n}")),
        )
        .unwrap();
        executions.push((
            started["task"].as_str().unwrap().to_owned(),
            started["receipt"]["target"].as_str().unwrap().to_owned(),
        ));
    }
    let finish = |task: &str, state: &str| {
        s.write(|db| {
            db.execute(
                "UPDATE runtime_tasks SET state=?,synthesis='Done.',blocker=? WHERE task_id=?",
                (state, (state == "CANCELLED").then_some("owner"), task),
            )?;
            Ok(())
        })
        .unwrap()
    };
    let prompt = |execution: &str, key: &str| {
        let request = control::canonical_request(
            json!({"projectId":"p","executionId":execution,"requestId":key,"action":"prompt",
                "text":"Please add a docstring"}),
            None,
        )
        .unwrap();
        control::admit_input(&s, "p", "owner", &request, None)
            .map(|_| control::finish(&s, "p", "owner", &request, true).unwrap())
    };
    let (completed, execution) = &executions[0];
    finish(completed, "COMPLETED");
    let receipt = prompt(execution, "changes").unwrap_or_else(|e| panic!("{}", e.code()));
    assert_eq!(receipt["state"], "PLANNING");
    s.read(|db| {
        let (synthesis, blocker): (Option<String>, Option<String>) = db.query_row(
            "SELECT synthesis,blocker FROM runtime_tasks WHERE task_id=?",
            [completed],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        assert_eq!((synthesis, blocker), (None, None));
        let reopened: String = db.query_row(
            "SELECT payload_json FROM runtime_events WHERE task_id=? AND type='TASK_REOPENED'",
            [completed],
            |r| r.get(0),
        )?;
        assert_eq!(
            serde_json::from_str::<Value>(&reopened)?,
            json!({"previous":"COMPLETED","revision":0})
        );
        let steering: i64 = db.query_row(
            "SELECT count(*) FROM runtime_events WHERE task_id=? AND type='USER_STEERING'",
            [completed],
            |r| r.get(0),
        )?;
        assert_eq!(steering, 1);
        Ok(())
    })
    .unwrap();
    let (cancelled, execution) = &executions[1];
    finish(cancelled, "CANCELLED");
    assert_eq!(
        prompt(execution, "cancelled").unwrap_err().code(),
        "task_not_resumable"
    );
    // A completed task the owner already closed is not reopened by a late message.
    let (closed, execution) = &executions[2];
    finish(closed, "COMPLETED");
    s.write(|db| {
        cortex_core::lifecycle::event_tx(
            db,
            closed,
            "OWNER_TASK_RESOLVED",
            json!({"certified":true}),
        )?;
        Ok(())
    })
    .unwrap();
    assert_eq!(
        prompt(execution, "closed").unwrap_err().code(),
        "task_not_resumable"
    );
    s.read(|db| {
        for task in [cancelled, closed] {
            let reopened: i64 = db.query_row(
                "SELECT count(*) FROM runtime_events WHERE task_id=? AND type IN ('TASK_REOPENED','USER_STEERING')",
                [task],
                |r| r.get(0),
            )?;
            assert_eq!(reopened, 0);
        }
        Ok(())
    })
    .unwrap();
}
#[test]
fn explicit_owner_rework_is_versioned_and_keeps_the_closed_history() {
    use cortex_core::workspace::{control, start_native};
    let (p, s) = setup();
    for (index, state) in ["COMPLETED", "CANCELLED", "FAILED"].into_iter().enumerate() {
        let mut create = command();
        create["requestId"] = json!(format!("rework-draft-{index}"));
        let draft = create_draft(&s, "p", "owner", &create).unwrap().receipt["target"]
            .as_str()
            .unwrap()
            .to_owned();
        let start = start_native(
            &s,
            "p",
            "owner",
            &start_command(&draft, &format!("rework-start-{index}")),
        )
        .unwrap();
        let task = start["task"].as_str().unwrap();
        let execution = start["receipt"]["target"].as_str().unwrap();
        s.write(|db| {
            db.execute(
                "UPDATE runtime_tasks SET state=?,revision=4,synthesis='Earlier result',
                blocker=? WHERE task_id=?",
                (
                    state,
                    if state == "COMPLETED" {
                        None
                    } else {
                        Some("earlier blocker")
                    },
                    task,
                ),
            )?;
            if state == "CANCELLED" {
                db.execute("INSERT INTO task_stopped VALUES (?,?)", (task, "now"))?;
            }
            cortex_core::lifecycle::event_tx(
                db,
                task,
                "OWNER_TASK_RESOLVED",
                json!({"certified": state == "COMPLETED"}),
            )?;
            Ok(())
        })
        .unwrap();
        let b = s
            .read(|db| control::binding(db, p.0.to_str().unwrap(), "p", "owner", execution))
            .unwrap();
        let request = json!({"action":"rework","projectId":"p","taskId":draft,"executionId":execution,
            "requestId":"rework","text":"Please make a fresh plan.","expectedVersion":b.version.to_string(),
            "ownerEpoch":b.owner.epoch.to_string()});
        let run = |request: &Value, archived| {
            control::rework(
                &s,
                "p",
                "owner",
                request,
                None,
                control::ReworkDisposition {
                    archived,
                    closed: false,
                    integrated: false,
                    target: None,
                    history: json!({"acceptance":{"version":"previous"}}),
                    worktree_root: &p.0,
                },
            )
        };
        let late = json!({"action":"prompt","executionId":execution,"requestId":"late","text":"Ordinary message"});
        assert_eq!(
            control::admit(&s, "p", "owner", &late)
                .err()
                .unwrap()
                .code(),
            "task_not_resumable"
        );
        assert_eq!(run(&request, true).unwrap_err().code(), "task_archived");
        let mut stale = request.clone();
        stale["expectedVersion"] = json!("0");
        assert_eq!(run(&stale, false).unwrap_err().code(), "stale_version");
        stale = request.clone();
        stale["ownerEpoch"] = json!("0");
        assert_eq!(run(&stale, false).unwrap_err().code(), "stale_epoch");
        let mut empty = request.clone();
        empty["text"] = json!("  ");
        assert_eq!(run(&empty, false).unwrap_err().code(), "invalid_message");
        let result = run(&request, false).unwrap();
        assert_eq!(result["state"], "PLANNING");
        assert_eq!(run(&request, false).unwrap(), result);
        assert_eq!(run(&empty, false).unwrap_err().code(), "payload_conflict");
        s.read(|db| {
            let (state_now, revision, synthesis, blocker): (
                String,
                i64,
                Option<String>,
                Option<String>,
            ) = db.query_row(
                "SELECT state,revision,synthesis,blocker FROM runtime_tasks WHERE task_id=?",
                [task],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )?;
            assert_eq!(
                (state_now.as_str(), revision, synthesis, blocker),
                ("PLANNING", 4, None, None)
            );
            let raw: String = db.query_row(
                "SELECT payload_json FROM runtime_events
                WHERE task_id=? AND type='TASK_REOPENED'",
                [task],
                |r| r.get(0),
            )?;
            let event: Value = serde_json::from_str(&raw)?;
            assert_eq!(event["previous"], state);
            assert_eq!(event["origin"], "owner_rework");
            assert_eq!(event["closed"]["acceptance"]["version"], "previous");
            assert_eq!(event["closed"]["synthesis"], "Earlier result");
            assert!(!cortex_core::lifecycle::reconciliation::direct_answer_allowed(db, task)?);
            let count = |kind: &str| {
                db.query_row(
                    "SELECT count(*) FROM runtime_events WHERE task_id=? AND type=?",
                    (task, kind),
                    |r| r.get::<_, i64>(0),
                )
            };
            assert_eq!(count("OWNER_TASK_RESOLVED")?, 1);
            assert_eq!(count("TASK_REOPENED")?, 1);
            assert_eq!(count("USER_STEERING")?, 1);
            assert!(!control::owner_resolution_current(db, task)?);
            let (seq, raw): (i64, String) = db.query_row(
                "SELECT seq,text FROM host_transcript WHERE session_id=? AND kind='user_message'
                ORDER BY seq DESC LIMIT 1",
                [&b.session],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            let saved = cortex_core::store::journal::resolve(db, &b.session, seq, "text", raw)?;
            assert_eq!(saved, request["text"]);
            Ok(())
        })
        .unwrap();
    }
}

#[test]
fn unconfirmed_close_does_not_authorize_rework_until_the_exact_execution_is_reconciled() {
    use cortex_core::workspace::{control, start_native};
    let (p, s) = setup();
    let draft = create_draft(&s, "p", "owner", &command()).unwrap().receipt["target"]
        .as_str()
        .unwrap()
        .to_owned();
    let start = start_native(&s, "p", "owner", &start_command(&draft, "start")).unwrap();
    let task = start["task"].as_str().unwrap();
    let execution = start["receipt"]["target"].as_str().unwrap();
    s.write(|db| {
        db.execute(
            "UPDATE runtime_tasks SET state='COMPLETED' WHERE task_id=?",
            [task],
        )?;
        db.execute(
            "UPDATE workspace_starts SET state='unknown' WHERE execution_id=?",
            [execution],
        )?;
        Ok(())
    })
    .unwrap();
    let root = p.0.to_str().unwrap();
    let project = || {
        s.read(|db| cortex_core::projections::task_records(db, "p", root, &draft))
            .unwrap()
            .unwrap()
    };
    control::close_unconfirmed(&s, "p", "owner", &draft, execution, project().version).unwrap();
    let mut request = json!({"action":"rework","projectId":"p","taskId":draft,"executionId":execution,
        "requestId":"repair","text":"Please do this again.","expectedVersion":project().version,
        "ownerEpoch":start["owner"]["epoch"].as_i64().unwrap().to_string()});
    let run = |request: &Value| {
        control::rework(
            &s,
            "p",
            "owner",
            request,
            None,
            control::ReworkDisposition {
                archived: false,
                closed: false,
                integrated: false,
                target: None,
                history: json!({}),
                worktree_root: &p.0,
            },
        )
    };
    assert_eq!(
        run(&request).unwrap_err().code(),
        "native_execution_binding_invalid"
    );
    s.write(|db| {
        db.execute(
            "UPDATE workspace_starts SET state='claimed' WHERE execution_id=?",
            [execution],
        )?;
        Ok(())
    })
    .unwrap();
    assert!(project()
        .warnings
        .iter()
        .any(|w| w == "owner_closed_unconfirmed"));
    request["expectedVersion"] = json!(project().version);
    assert_eq!(run(&request).unwrap()["state"], "PLANNING");
    assert_eq!(project().phase, "planning");
    assert!(!project()
        .warnings
        .iter()
        .any(|w| w == "owner_closed_unconfirmed"));
    s.read(|db| {
        let history: i64 = db.query_row(
            "SELECT count(*) FROM workspace_requests WHERE operation='tasks.close_unconfirmed'",
            [],
            |r| r.get(0),
        )?;
        assert_eq!(history, 1);
        Ok(())
    })
    .unwrap();
}

/// Live N2: owner steering and Request changes text must read back as user
/// turns of the task conversation, in order, through the desktop history page.
#[test]
fn owner_messages_read_back_as_user_turns_in_the_task_history() {
    use cortex_core::{
        projections::ProjectionReader,
        workspace::{control, start_native},
        OpenMode,
    };
    use workspace_protocol::{
        core::{CoreQuery, Page},
        read::QueryReply,
    };
    let (p, s) = setup();
    let draft = create_draft(&s, "p", "owner", &command()).unwrap().receipt["target"]
        .as_str()
        .unwrap()
        .to_owned();
    let started = start_native(&s, "p", "owner", &start_command(&draft, "start")).unwrap();
    let (task, execution) = (
        started["task"].as_str().unwrap().to_owned(),
        started["receipt"]["target"].as_str().unwrap().to_owned(),
    );
    let prompt = |key: &str, text: &str| {
        let request = control::canonical_request(
            json!({"projectId":"p","executionId":execution,"requestId":key,"action":"prompt","text":text}),
            None,
        )
        .unwrap();
        control::admit_input(&s, "p", "owner", &request, None)
            .unwrap_or_else(|e| panic!("{}", e.code()));
        control::finish(&s, "p", "owner", &request, true).unwrap();
    };
    prompt("steer", "Also add a docstring");
    s.write(|db| {
        db.execute(
            "UPDATE runtime_tasks SET state='COMPLETED',synthesis='Done.' WHERE task_id=?",
            [&task],
        )?;
        Ok(())
    })
    .unwrap();
    prompt("changes", "Please rename the helper");
    let reader = ProjectionReader::new(
        Store::open(p.key(), OpenMode::LiveReadOnly).unwrap(),
        "p".into(),
        "owner".into(),
    )
    .unwrap();
    let reply = reader
        .query(CoreQuery::History(Page {
            target: draft.clone(),
            cursor: None,
            limit: 100,
        }))
        .unwrap_or_else(|e| panic!("{}", e.code()));
    let QueryReply::History(page) = reply.data else {
        panic!("not a history page")
    };
    let said: Vec<_> = page
        .items
        .iter()
        .filter(|r| r.kind == "user")
        .filter_map(|r| r.text.clone())
        .collect();
    assert_eq!(said, ["Also add a docstring", "Please rename the helper"]);
}

#[test]
fn result_history_survives_reopen_and_paginates_versions() {
    use cortex_core::{lifecycle, projections::ProjectionReader, OpenMode};
    use workspace_protocol::{
        core::{CoreQuery, Page},
        read::QueryReply,
    };
    let (p, s) = setup();
    let draft = create_draft(&s, "p", "owner", &command()).unwrap().receipt["target"]
        .as_str()
        .unwrap()
        .to_owned();
    let started =
        cortex_core::workspace::start_native(&s, "p", "owner", &start_command(&draft, "start"))
            .unwrap();
    let task = started["task"].as_str().unwrap().to_owned();
    s.write(|db| {
        // A pre-upgrade completion still has its exact displayed result in the task
        // row. The first owner prompt after upgrade must capture it before clearing it.
        db.execute("UPDATE runtime_tasks SET revision=1,state='COMPLETED',synthesis='v1 final' WHERE task_id=?", [&task])?;
        lifecycle::event_tx(db, &task, "SYNTHESIS_SUBMITTED", json!({"text":"v1 final","revision":1}))?;
        db.execute("INSERT INTO runtime_events(task_id,type,actor,payload_json,created_at)
            VALUES (?,'TASK_STATE_CHANGED','runtime',?,?)",
            (&task, json!({"state":"COMPLETED","previous":"RECONCILING"}).to_string(), cortex_core::now()))?;
        assert!(lifecycle::domain::reopen_tx(db, &task)?);
        db.execute("UPDATE runtime_tasks SET revision=2 WHERE task_id=?", [&task])?;
        db.execute("UPDATE runtime_tasks SET state='COMPLETED',synthesis='v2 final' WHERE task_id=?", [&task])?;
        lifecycle::event_tx(db, &task, "SYNTHESIS_SUBMITTED", json!({"text":"v2 final","revision":2}))?;
        lifecycle::event_tx(db, &task, "TASK_STATE_CHANGED", json!({"state":"COMPLETED","previous":"RECOVERING"}))?;
        Ok(())
    }).unwrap();
    let reader = ProjectionReader::new(
        Store::open(p.key(), OpenMode::LiveReadOnly).unwrap(),
        "p".into(),
        "owner".into(),
    )
    .unwrap();
    let mut cursor = None;
    let mut rows = Vec::new();
    loop {
        let QueryReply::History(page) = reader
            .query(CoreQuery::History(Page {
                target: draft.clone(),
                cursor: cursor.clone(),
                limit: 1,
            }))
            .unwrap()
            .data
        else {
            panic!("not history")
        };
        rows.extend(
            page.items
                .into_iter()
                .filter(|row| row.result_snapshot.is_some()),
        );
        cursor = page.next_cursor;
        if cursor.is_none() {
            break;
        }
    }
    assert_eq!(rows.len(), 2, "one immutable row per completed generation");
    let snapshots: Vec<_> = rows
        .iter()
        .map(|row| {
            let snapshot = row.result_snapshot.as_ref().unwrap();
            (
                snapshot.source_event_id.clone(),
                snapshot.version.clone(),
                row.text.clone(),
            )
        })
        .collect();
    assert_eq!(
        snapshots[0].1,
        workspace_protocol::core::Version::new(1).unwrap()
    );
    assert_eq!(
        snapshots[1].1,
        workspace_protocol::core::Version::new(2).unwrap()
    );
    assert_eq!(snapshots[0].2.as_deref(), Some("v1 final"));
    assert_eq!(snapshots[1].2.as_deref(), Some("v2 final"));
    assert_ne!(
        snapshots[0].0, snapshots[1].0,
        "reopen must bind a new source event"
    );
}

/// A store upgraded from before `workspace_result_snapshot` still exposes the
/// exact published synthesis once, bound to its completion cycle. Reopening
/// creates a second version without duplicating either legacy result.
#[test]
fn legacy_result_history_survives_reopen_without_snapshot_markers() {
    use cortex_core::{lifecycle, projections::ProjectionReader, OpenMode};
    use workspace_protocol::{
        core::{CoreQuery, Page},
        read::QueryReply,
    };
    let (p, s) = setup();
    let draft = create_draft(&s, "p", "owner", &command()).unwrap().receipt["target"]
        .as_str()
        .unwrap()
        .to_owned();
    let started =
        cortex_core::workspace::start_native(&s, "p", "owner", &start_command(&draft, "legacy"))
            .unwrap();
    let task = started["task"].as_str().unwrap().to_owned();
    s.write(|db| {
        let session: String = db.query_row("SELECT acp_session_id FROM workspace_executions WHERE runtime_task_id=?", [&task], |r| r.get(0))?;
        db.execute("UPDATE runtime_tasks SET revision=1,state='COMPLETED',synthesis='legacy one' WHERE task_id=?", [&task])?;
        lifecycle::event_tx(db, &task, "SYNTHESIS_SUBMITTED", json!({"text":"legacy one","revision":1}))?;
        lifecycle::event_tx(db, &task, "TASK_STATE_CHANGED", json!({"state":"COMPLETED","previous":"RECONCILING"}))?;
        db.execute("UPDATE runtime_tasks SET revision=2,state='RECOVERING',synthesis=NULL WHERE task_id=?", [&task])?;
        lifecycle::event_tx(db, &task, "TASK_REOPENED", json!({"revision":2}))?;
        db.execute("UPDATE runtime_tasks SET state='COMPLETED',synthesis='legacy two' WHERE task_id=?", [&task])?;
        lifecycle::event_tx(db, &task, "SYNTHESIS_SUBMITTED", json!({"text":"legacy two","revision":2}))?;
        lifecycle::event_tx(db, &task, "TASK_STATE_CHANGED", json!({"state":"COMPLETED","previous":"RECOVERING"}))?;
        db.execute("INSERT INTO host_transcript(session_id,seq,kind,text,message_id,created_at) VALUES (?,?, 'agent_message', ?, ?, '9999')",
            (&session, 1000_i64, "legacy one", "legacy-message-1"))?;
        db.execute("INSERT INTO host_transcript(session_id,seq,kind,text,message_id,created_at) VALUES (?,?, 'agent_message', ?, ?, '9999')",
            (&session, 1001_i64, "legacy two", "legacy-message-2"))?;
        // Simulate a pre-upgrade store: lifecycle events and transcript text
        // exist, but the newer explicit snapshot updates do not.
        db.execute("DELETE FROM host_updates WHERE json_extract(update_json,'$.sessionUpdate')='workspace_result_snapshot'", [])?;
        Ok(())
    }).unwrap();
    let reader = ProjectionReader::new(
        Store::open(p.key(), OpenMode::LiveReadOnly).unwrap(),
        "p".into(),
        "owner".into(),
    )
    .unwrap();
    let mut cursor = None;
    let mut rows = Vec::new();
    loop {
        let QueryReply::History(page) = reader
            .query(CoreQuery::History(Page {
                target: draft.clone(),
                cursor: cursor.clone(),
                limit: 1,
            }))
            .unwrap()
            .data
        else {
            panic!("not history")
        };
        rows.extend(
            page.items
                .into_iter()
                .filter(|row| row.result_snapshot.is_some()),
        );
        cursor = page.next_cursor;
        if cursor.is_none() {
            break;
        }
    }
    assert_eq!(rows.len(), 2);
    assert_eq!(
        rows.iter()
            .filter_map(|row| row.text.as_deref())
            .collect::<Vec<_>>(),
        ["legacy one", "\n\nlegacy two"]
    );
    assert_eq!(
        rows[0].result_snapshot.as_ref().unwrap().version,
        workspace_protocol::core::Version::new(1).unwrap()
    );
    assert_eq!(
        rows[1].result_snapshot.as_ref().unwrap().version,
        workspace_protocol::core::Version::new(2).unwrap()
    );
}
#[test]
fn native_binding_failure_rolls_back_every_identity_and_event() {
    use cortex_core::workspace::bind_native_execution;
    let (_p, s) = setup();
    let draft = create_draft(&s, "p", "owner", &command()).unwrap().receipt["target"]
        .as_str()
        .unwrap()
        .to_owned();
    let owner = native_task(&s, "runtime");
    let outbox = count(&s, "workspace_outbox");
    s.write(|db| { db.execute_batch("CREATE TRIGGER fail_binding BEFORE INSERT ON workspace_executions BEGIN SELECT RAISE(ABORT,'injected'); END;")?; Ok(()) }).unwrap();
    assert!(bind_native_execution(&s, "p", "owner", &draft, "runtime", &owner).is_err());
    assert_eq!(count(&s, "acp_host_sessions"), 0);
    assert_eq!(count(&s, "workspace_executions"), 0);
    assert_eq!(count(&s, "workspace_outbox"), outbox);
    s.read(|db| {
        assert_eq!(
            db.query_row("SELECT execution_id FROM workspace_tasks", [], |r| r
                .get::<_, Option<String>>(0))?,
            None
        );
        Ok(())
    })
    .unwrap();
}
const PNG: &[u8] = b"\x89PNG\r\n\x1a\nfixture";
fn b64(bytes: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for c in bytes.chunks(3) {
        let n = (c[0] as u32) << 16
            | (*c.get(1).unwrap_or(&0) as u32) << 8
            | *c.get(2).unwrap_or(&0) as u32;
        for i in 0..4 {
            if i <= c.len() {
                out.push(T[(n >> (18 - 6 * i) & 63) as usize] as char)
            } else {
                out.push('=')
            }
        }
    }
    out
}
/// Draft files are checked, retained once as private bodies of the started task's
/// first source revision, and never copied into the public admission event.
#[test]
fn draft_attachments_are_retained_privately_with_the_started_task() {
    use cortex_core::{input::capture_from_wire, workspace::start_native};
    use std::os::unix::fs::PermissionsExt;
    let (p, s) = setup();
    let files = json!([
        {"name":"shot.png","mimeType":"image/png","data":b64(PNG)},
        {"name":"notes.txt","mimeType":"text/plain","data":b64(b"read me")},
    ]);
    let decoded = capture_from_wire(&files).unwrap();
    assert_eq!(decoded.blocks.len(), 2);
    assert_eq!(decoded.blocks[0].kind, "image");
    assert_eq!(decoded.blocks[0].body.as_deref(), Some(PNG));
    assert_eq!(decoded.blocks[1].body.as_deref(), Some(&b"read me"[..]));
    let mut c = command();
    c["payload"]["attachments"] = files;
    let draft = create_draft(&s, "p", "owner", &c).unwrap().receipt["target"]
        .as_str()
        .unwrap()
        .to_owned();
    let started = start_native(&s, "p", "owner", &start_command(&draft, "start")).unwrap();
    let task = started["task"].as_str().unwrap().to_owned();
    s.read(|db| {
        let rows: Vec<(String, Option<String>, Option<String>, String, i64, String)> = db
            .prepare("SELECT kind,mime,name,sha256,size_bytes,body_ref FROM source_blocks WHERE task_id=? AND availability='stored' ORDER BY block_index")?
            .query_map([&task], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)))?
            .collect::<Result<_, _>>()?;
        assert_eq!(rows.len(), 2);
        assert_eq!((rows[0].0.as_str(), rows[0].1.as_deref(), rows[0].2.as_deref()), ("image", Some("image/png"), Some("shot.png")));
        assert_eq!(rows[0].3, sha256(PNG));
        assert_eq!(rows[0].4, PNG.len() as i64);
        let body = p.0.join(".cortex").join(&task).join(".source_blocks").join(&rows[0].5);
        let body = if body.exists() { body } else { p.0.join(".cortex-dev").join(&task).join(".source_blocks").join(&rows[0].5) };
        assert_eq!(std::fs::read(&body).unwrap(), PNG);
        assert_eq!(std::fs::metadata(&body).unwrap().permissions().mode() & 0o777, 0o600);
        let revisions: i64 = db.query_row("SELECT count(*) FROM source_revisions WHERE task_id=?", [&task], |r| r.get(0))?;
        assert_eq!(revisions, 1);
        let event: String = db.query_row("SELECT payload_json FROM runtime_events WHERE task_id=? AND type='NATIVE_START_ADMITTED'", [&task], |r| r.get(0))?;
        assert!(!event.contains("attachments") && !event.contains(&b64(PNG)), "file bytes reached an event: {event}");
        Ok(())
    })
    .unwrap();
    // Replaying the same Start retains nothing twice.
    let again = start_native(&s, "p", "owner", &start_command(&draft, "start")).unwrap();
    assert_eq!(again["fresh"], false);
    assert_eq!(count(&s, "source_revisions"), 1);
}
/// An owner message with files retains them as the next source revision in the
/// message's own admission; the replayed message does not retain them again.
#[test]
fn owner_prompt_files_are_one_source_revision_bound_to_the_request() {
    use cortex_core::{
        input::capture_from_wire,
        workspace::{control, start_native},
    };
    let (_p, s) = setup();
    let draft = create_draft(&s, "p", "owner", &command()).unwrap().receipt["target"]
        .as_str()
        .unwrap()
        .to_owned();
    let started = start_native(&s, "p", "owner", &start_command(&draft, "start")).unwrap();
    let (task, execution) = (
        started["task"].as_str().unwrap().to_owned(),
        started["receipt"]["target"].as_str().unwrap().to_owned(),
    );
    let capture =
        capture_from_wire(&json!([{"name":"shot.png","mimeType":"image/png","data":b64(PNG)}]))
            .unwrap();
    let request = control::canonical_request(
        json!({"projectId":"p","executionId":execution,"requestId":"files","action":"prompt","text":"Look at this","attachments":[]}),
        Some(&capture),
    )
    .unwrap();
    // Core binds the exact files: a request without the capture is refused, not stored bare.
    assert_eq!(
        control::admit_input(&s, "p", "owner", &request, None)
            .err()
            .unwrap()
            .code(),
        "invalid_input_capture"
    );
    control::admit_input(&s, "p", "owner", &request, Some(&capture)).unwrap();
    s.read(|db| {
        let (kind, sha): (String, String) = db.query_row(
            "SELECT kind,sha256 FROM source_blocks WHERE task_id=? AND availability='stored'", [&task], |r| Ok((r.get(0)?, r.get(1)?)))?;
        assert_eq!((kind.as_str(), sha), ("image", sha256(PNG)));
        let revisions: i64 = db.query_row("SELECT count(*) FROM source_revisions WHERE task_id=?", [&task], |r| r.get(0))?;
        assert_eq!(revisions, 1);
        let attached: String = db.query_row("SELECT attachments_json FROM host_transcript WHERE kind='user_message' ORDER BY seq DESC LIMIT 1", [], |r| r.get(0))?;
        assert!(attached.contains("shot.png") && !attached.contains(&b64(PNG)));
        Ok(())
    })
    .unwrap();
    control::finish(&s, "p", "owner", &request, true).unwrap();
    assert!(control::admit_input(&s, "p", "owner", &request, Some(&capture)).is_err());
    assert_eq!(count(&s, "source_revisions"), 1);
    // The request's own `attachments` field still never carries bytes.
    let mut inline = json!({"projectId":"p","executionId":execution,"requestId":"inline","action":"prompt","text":"x",
        "attachments":[{"name":"a.txt","mimeType":"text/plain","data":"YQ=="}]});
    inline = control::canonical_request(inline, None).unwrap();
    assert_eq!(
        control::admit_input(&s, "p", "owner", &inline, None)
            .err()
            .unwrap()
            .code(),
        "native_attachments_unavailable"
    );
}
fn sha256(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    format!("{:x}", Sha256::digest(bytes))
}

/// Marks a saved draft as a member of a sprint that shares one worktree, the way the
/// sprint materialization saves it.
fn share_with_sprint(s: &Store, draft: &str, sprint: &str, title: &str) {
    s.write(|db| {
        db.execute(
            "UPDATE workspace_task_options SET options_json=json_set(options_json,'$.sprintWorktree',json(?)) WHERE task_id=?",
            (json!({"sprintId":sprint,"title":title}).to_string(), draft),
        )?;
        Ok(())
    })
    .unwrap();
}

#[test]
fn shared_sprint_rework_uses_one_witnessed_checkout_in_each_round() {
    use cortex_core::workspace::{control, start_native_worktree, worktrees};
    let (project, store) = setup();
    let machine = Project::new();
    git(&project.0, &["init", "-b", "main"]);
    git(&project.0, &["commit", "--allow-empty", "-m", "base"]);
    let mut members = Vec::new();
    for i in 0..2 {
        let mut create = command();
        create["requestId"] = json!(format!("member-{i}"));
        create["payload"]["description"] = json!(format!("Sprint member {i}"));
        create["payload"]["checkout"] = json!({"kind":"worktree"});
        let draft = create_draft(&store, "p", "owner", &create).unwrap().receipt["target"]
            .as_str()
            .unwrap()
            .to_owned();
        share_with_sprint(&store, &draft, "sp_shared", "Shared");
        let start = start_native_worktree(
            &store,
            "p",
            "owner",
            &start_command(&draft, &format!("start-{i}")),
            &machine.0,
        )
        .unwrap();
        members.push((draft, start));
    }
    let complete = |i: usize| {
        let task = members[i].1["task"].as_str().unwrap();
        store
            .write(|db| {
                db.execute(
                    "UPDATE runtime_tasks SET state='COMPLETED',synthesis='Done' WHERE task_id=?",
                    [task],
                )?;
                Ok(())
            })
            .unwrap();
    };
    let checkout = |i: usize| {
        worktrees::owned(&store, "p", &members[i].0)
            .unwrap()
            .unwrap()
    };
    let reopen = |i: usize, landed: bool, target: &str| {
        let (draft, start) = &members[i];
        let execution = start["receipt"]["target"].as_str().unwrap();
        let b = store
            .read(|db| {
                control::rework_binding_for_execution(
                    db,
                    project.0.to_str().unwrap(),
                    "p",
                    "owner",
                    execution,
                )
            })
            .unwrap();
        let request = json!({"action":"rework","projectId":"p","taskId":draft,
            "executionId":execution,"requestId":format!("rework-{i}-{landed}"),
            "text":"Review the revised description.","expectedVersion":b.version.to_string(),
            "ownerEpoch":b.owner.epoch.to_string()});
        control::rework(
            &store,
            "p",
            "owner",
            &request,
            None,
            control::ReworkDisposition {
                archived: false,
                closed: true,
                integrated: landed,
                target: Some(target),
                history: json!({"status":"done"}),
                worktree_root: &machine.0,
            },
        )
        .unwrap();
    };
    let initial = checkout(0);
    git(&initial.path, &["commit", "--allow-empty", "-m", "Member"]);
    complete(1);
    reopen(1, false, &initial.branch);
    assert_eq!(checkout(1).path, initial.path);
    assert_eq!(checkout(1).branch, initial.branch);
    for i in 0..2 {
        complete(i);
        let draft = &members[i].0;
        store
            .write(|db| worktrees::queue_merge_cleanup_tx(db, "p", draft))
            .unwrap();
        worktrees::finish_cleanup(&store, "p", draft, worktrees::Cleanup::Close).unwrap();
    }
    assert!(!initial.path.exists());
    git(
        &project.0,
        &["commit", "--allow-empty", "-m", "Landed sprint"],
    );
    reopen(1, true, "main");
    let next = checkout(1);
    assert_ne!(next.branch, initial.branch);
    assert_eq!(next.base_sha, git(&project.0, &["rev-parse", "main"]));
    git(
        &project.0,
        &["commit", "--allow-empty", "-m", "Unrelated target update"],
    );
    reopen(0, true, "main");
    assert_eq!(checkout(0).base_sha, next.base_sha);
    assert_eq!(checkout(0).path, next.path);
    assert_eq!(checkout(0).branch, next.branch);
}

#[test]
fn sprint_members_share_one_worktree_and_per_task_drafts_keep_their_own() {
    use cortex_core::workspace::{start_native_worktree, worktrees::resolve};
    use std::fs;
    let (p, s) = setup();
    let machine = Project::new();
    git(&p.0, &["init"]);
    fs::write(p.0.join("file"), "committed").unwrap();
    git(&p.0, &["add", "file"]);
    git(&p.0, &["commit", "-m", "base"]);
    let mut drafts = Vec::new();
    for n in 0..3 {
        let mut c = command();
        c["requestId"] = json!(format!("create-{n}"));
        c["payload"]["description"] = json!(format!("Member {n}"));
        c["payload"]["checkout"] = json!({"kind":"worktree"});
        drafts.push(
            create_draft(&s, "p", "owner", &c).unwrap().receipt["target"]
                .as_str()
                .unwrap()
                .to_owned(),
        );
    }
    let (a, b, c) = (drafts[0].clone(), drafts[1].clone(), drafts[2].clone());
    share_with_sprint(&s, &a, "sp_1", "Ship it");
    share_with_sprint(&s, &b, "sp_1", "Ship it");
    let started: Vec<_> = [(&a, "a"), (&b, "b"), (&c, "c")]
        .into_iter()
        .map(|(draft, request)| {
            let first =
                start_native_worktree(&s, "p", "owner", &start_command(draft, request), &machine.0)
                    .unwrap_or_else(|e| panic!("{request}: {e:?}"));
            let task = first["task"].as_str().unwrap().to_owned();
            let owner = cortex_core::ownership::OwnerEpoch {
                owner: "owner".into(),
                epoch: first["owner"]["epoch"].as_i64().unwrap(),
            };
            let w = resolve(&s, &task, &owner).unwrap().worktree.unwrap();
            (w.id, w.path, w.branch)
        })
        .collect();
    assert_eq!(
        started[0], started[1],
        "two members of one sprint use one worktree, path and branch"
    );
    assert!(started[0].2.starts_with("cw/ship-it-"), "{}", started[0].2);
    assert_ne!(
        started[0].1, started[2].1,
        "a task without the sprint marker keeps its own worktree"
    );
    assert_ne!(started[0].2, started[2].2);
    assert_eq!(count(&s, "task_workspaces"), 3);
    // One checkout, one registration: the repository lists the main folder, the sprint worktree and the loose one.
    assert_eq!(
        git(&p.0, &["worktree", "list", "--porcelain"])
            .matches("worktree ")
            .count(),
        3
    );
    let options: String = s
        .read(|db| {
            Ok(db.query_row(
                "SELECT options_json FROM workspace_task_options WHERE task_id=?",
                [&b],
                |r| r.get(0),
            )?)
        })
        .unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&options).unwrap()["checkout"]["shared"],
        true
    );
}

#[test]
fn legacy_mediation_card_restores_the_bound_worker_question() {
    use cortex_core::{
        lifecycle::{event_tx, waits},
        workspace::{control, start_native},
        CoreError,
    };
    let (_project, store) = setup();
    let draft = create_draft(&store, "p", "owner", &command())
        .unwrap()
        .receipt;
    let started = start_native(
        &store,
        "p",
        "owner",
        &start_command(draft["target"].as_str().unwrap(), "start"),
    )
    .unwrap();
    let task = started["task"].as_str().unwrap();
    let execution = started["receipt"]["target"].as_str().unwrap();
    let options = json!([
        "Continue only with work already authorized",
        "Skip the blocked action and report what remains"
    ]);
    let (old, source) = store.write(|db| {
        db.execute("UPDATE runtime_tasks SET state='EXECUTING',revision=1 WHERE task_id=?", [task])?;
        db.execute("INSERT INTO runtime_nodes VALUES (?,1,'work','worker-backend-dev','Work','[]','[]','execution','failed','a',NULL)", [task])?;
        let original = json!({
            "question":"Use the existing token?",
            "description":"Inspect `./settings.toml`.",
            "topic":"Token",
            "options":[{"label":"Use the token","detail":"Keeps the configuration","recommended":true},
                       "Replace the token"]
        });
        let source = event_tx(db, task, "WORKER_QUESTION_MEDIATION_FAILED", json!({
            "mediation_ref":"mq_bound","assignment_ref":"a","revision":1,
            "worker_role":"worker-backend-dev","original_questions":[original]
        }))?;
        // A later failure for the same assignment must never replace the exact source.
        event_tx(db, task, "WORKER_QUESTION_MEDIATION_FAILED", json!({
            "mediation_ref":"mq_other","assignment_ref":"a","revision":1,
            "worker_role":"worker-backend-dev","original_questions":[{"question":"Unrelated?"}]
        }))?;
        event_tx(db, task, "OWNER_DECISION_REQUIRED", json!({
            "id":"od","assignment_ref":"a","revision":1,"mediation_ref":"mq_bound"
        }))?;
        db.execute(
            "INSERT INTO pending_questions (id,task_id,assignment_ref,dedup_key,text,options_json,created_at)
             VALUES ('q',?,'a','obstacle:od','How should this work continue?',?,'now')",
            (task, options.to_string()),
        )?;
        let historical = json!({
            "question_id":"q","obstacle":"od","assignment_ref":"a",
            "question":"How should this work continue?","options":options,
            "asked_by":"runtime","node_question":true,"fallback_reason":"turn_failed"
        });
        db.execute("INSERT INTO runtime_events(task_id,type,actor,payload_json,created_at)
            VALUES (?,'USER_QUESTION_REQUESTED','runtime',?,?)",
            (task,historical.to_string(),cortex_core::now()))?;
        Ok((db.last_insert_rowid(), source))
    }).unwrap();

    let read = || {
        control::decisions(
            &store,
            "p",
            "owner",
            &json!({"operation":"decisions.list","target":execution,"limit":100}),
        )
        .unwrap()["items"][0]
            .clone()
    };
    let card = read();
    assert_eq!(card["questionId"], "q");
    assert_eq!(card["decisionId"], "wd_q");
    assert_eq!(card["version"], source.to_string());
    assert_ne!(card["version"], old.to_string());
    assert_eq!(card["status"], "pending");
    assert_eq!(card["prompt"], "Use the existing token?");
    assert_eq!(card["description"], "Inspect `./settings.toml`.");
    assert_eq!(card["topic"], "Token");
    assert_eq!(card["askedBy"], "backend-dev");
    assert_eq!(card["options"][0]["label"], "Use the token");
    assert_eq!(card["options"][0]["detail"], "Keeps the configuration");
    assert_eq!(card["options"][0]["recommended"], true);

    let submit = |key: &str, version: &Value, option: &Value, text: Value| {
        control::answer(
            &store,
            "p",
            "owner",
            &json!({
                "requestId":key,"target":card["decisionId"],"expectedVersion":version,"ownerEpoch":card["ownerEpoch"],
                "payload":{"executionId":execution,"acpSessionId":card["acpSessionId"],"batchId":null,"answers":[{
                    "decisionId":card["decisionId"],"questionId":card["questionId"],"expectedVersion":version,
                    "optionId":option,"text":text
                }]}
            }),
        )
    };
    assert!(matches!(
        submit(
            "stale-card",
            &json!(old.to_string()),
            &Value::Null,
            json!("My answer")
        ),
        Err(CoreError::Refused("stale_version")),
    ));
    assert!(matches!(
        store.write(|db| waits::answer_tx(
            db,
            task,
            "q",
            options[0].as_str().unwrap(),
            "text",
            None
        )),
        Err(CoreError::Refused("stale_version")),
    ));
    store
        .read(|db| {
            let raw: String = db.query_row(
                "SELECT options_json FROM pending_questions WHERE id='q' AND status='open'",
                [],
                |row| row.get(0),
            )?;
            assert_eq!(raw, options.to_string());
            Ok(())
        })
        .unwrap();
    assert_eq!(
        submit(
            "bound-answer",
            &card["version"],
            &card["options"][1]["optionId"],
            Value::Null
        )
        .unwrap()["outcome"],
        "recorded"
    );
    let answered = read();
    assert_eq!(answered["status"], "answered");
    assert_eq!(answered["prompt"], "Use the existing token?");
    assert_eq!(answered["answerText"], "Replace the token");
    store
        .read(|db| {
            let saved: (String, String) = db.query_row(
                "SELECT text,answer_text FROM pending_questions WHERE id='q' AND status='answered'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?;
            assert_eq!(
                saved,
                ("Use the existing token?".into(), "Replace the token".into())
            );
            Ok(())
        })
        .unwrap();
}

#[test]
fn active_execution_and_reports_recover_after_format13_cutover() -> cortex_core::CoreResult<()> {
    use cortex_core::{
        lifecycle::{domain, skill_proposals},
        store::{
            documents::{Publication, Publisher},
            executor::StoreExecutor,
            journal,
        },
        workspace::{control, start_native},
        OpenMode, TaskState,
    };

    let (project, old) = setup();
    let draft = create_draft(&old, "p", "owner", &command())?.receipt;
    let start = start_command(draft["target"].as_str().unwrap(), "start");
    let started = start_native(&old, "p", "owner", &start)?;
    let task = started["task"].as_str().unwrap();
    let execution = started["receipt"]["target"].as_str().unwrap();
    let binding = |store: &Store| {
        store.read(|db| control::binding(db, project.0.to_str().unwrap(), "p", "owner", execution))
    };
    let decisions = |store: &Store| {
        control::decisions(
            store,
            "p",
            "owner",
            &json!({"operation":"decisions.list","target":execution}),
        )
    };
    let api = Publisher::new(&old);
    let source = api.create_draft(task, "owner", "general", "report")?;
    let markdown = format!(
        "Cortex draft ID: `{}`\n\n# Findings\n\nПример 🪶",
        source.draft_id
    );
    api.write_draft(task, "owner", &source.draft_id, &markdown)?;
    let report = api.publish(
        task,
        "owner",
        &source.draft_id,
        "report",
        Publication {
            title: "Findings",
            summary: "First pass",
            author: "worker",
            source_revision: 0,
            artifacts: json!([]),
        },
    )?;
    let prefix = api.read_report(task, &report.report_id, None, 12)?;
    let cursor = prefix.next_cursor.as_deref().unwrap();

    // An older writer saved this message directly in SQLite. Keep an
    // unanswered decision open across the change of storage authority.
    let session = binding(&old)?.session;
    let legacy = "Already checked the first page.";
    let (seq, question) = old.write(|db| {
        assert_eq!(
            db.pragma_query_value(None, "user_version", |r| r.get::<_, i64>(0))?,
            12
        );
        let seq: i64 = db.query_row(
            "SELECT 1+max(coalesce((SELECT max(seq) FROM host_transcript WHERE session_id=?1),-1),
                          coalesce((SELECT max(seq) FROM host_updates WHERE session_id=?1),-1))",
            [&session],
            |row| row.get(0),
        )?;
        db.execute(
            "INSERT INTO host_transcript(session_id,seq,kind,text,created_at)
             VALUES (?,?,'agent_message',?,?)",
            (&session, seq, legacy, cortex_core::now()),
        )?;
        let question = skill_proposals::request(
            db,
            &project.0,
            task,
            "coordinator",
            "choose-title",
            &json!({"question":"Choose a title","recommended":1,"options":["Short","Long"]}),
        )?;
        Ok((seq, question))
    })?;
    let previous = binding(&old)?;
    let pending = decisions(&old)?;
    let card = &pending["items"][0];
    assert_eq!(card["questionId"], question["question_id"]);
    assert_eq!(card["status"], "pending");
    let active = old.read(|db| domain::task_tx(db, task))?;
    assert_eq!(active.0, TaskState::WaitingUser);
    drop(old);

    // Drop the executor as well so the next open has to replay the files.
    drop(StoreExecutor::open_workspace(project.key())?);
    {
        let selector = rusqlite::Connection::open_with_flags(
            project.key().database(),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )?;
        assert_eq!(
            selector.pragma_query_value(None, "user_version", |r| r.get::<_, i64>(0))?,
            13
        );
        assert!(!selector.prepare(
            "SELECT 1 FROM sqlite_schema WHERE name IN ('runtime_tasks','reports','workspace_executions')",
        )?.exists([])?);
    }
    let recovered = Store::open(project.key(), OpenMode::RuntimeValidate)?;
    let current = binding(&recovered)?;
    assert_eq!(current.task, task);
    assert_eq!(current.draft, previous.draft);
    assert_eq!(current.session, session);
    assert_eq!(current.owner, previous.owner);
    assert_eq!(current.execution_version, previous.execution_version);
    assert_eq!(current.version, previous.version);
    assert_eq!(decisions(&recovered)?, pending);
    recovered.read(|db| {
        assert_eq!(domain::task_tx(db, task)?, active);
        let reference: String = db.query_row(
            "SELECT text FROM host_transcript WHERE session_id=? AND seq=?",
            (&session, seq),
            |row| row.get(0),
        )?;
        assert!(journal::is_reference("text", &reference));
        assert_eq!(
            journal::resolve(db, &session, seq, "text", reference)?,
            legacy
        );
        Ok(())
    })?;
    let suffix =
        Publisher::new(&recovered).read_report(task, &report.report_id, Some(cursor), 4000)?;
    assert_eq!(suffix.sha256, report.sha256);
    assert_eq!(prefix.markdown + &suffix.markdown, markdown);
    let replay = start_native(&recovered, "p", "owner", &start)?;
    assert_eq!(replay["fresh"], false);
    assert_eq!(replay["receipt"], started["receipt"]);

    // The pre-upgrade decision and owner epoch still authorize one answer.
    control::answer(
        &recovered,
        "p",
        "owner",
        &json!({
            "requestId":"answer-after-cutover","target":card["decisionId"],
            "expectedVersion":card["version"],"ownerEpoch":card["ownerEpoch"],
            "payload":{"executionId":execution,"acpSessionId":session,"batchId":null,"answers":[{
                "decisionId":card["decisionId"],"questionId":card["questionId"],"expectedVersion":card["version"],
                "optionId":card["options"][0]["optionId"],"text":""
            }]}
        }),
    )?;
    drop(recovered);
    let reader = Store::open(project.key(), OpenMode::LiveReadOnly)?;
    assert_eq!(
        reader.read(|db| domain::task_tx(db, task))?.0,
        TaskState::Planning
    );
    assert_eq!(decisions(&reader)?["items"][0]["answerText"], "Short");
    assert_eq!(count(&reader, "workspace_executions"), 1);
    assert_eq!(count(&reader, "reports"), 1);
    Ok(())
}

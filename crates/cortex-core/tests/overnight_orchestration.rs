//! No-paid regression across tasks in one disposable Git project.
//! Engine observations enter at the Core boundary. No provider usage is measured.
mod support;

use cortex_core::{
    channels::{self, Credential, Principal},
    lifecycle::{
        self, admission, completion, domain, plan, scheduling_watchdog, waits, FoundationGuards,
        TaskMachine,
    },
    ownership::OwnerEpoch,
    ports::{CommandObservation, ProcessObservation},
    scheduler::{self, retry, SchedulingPolicy},
    store::documents::{Publication, Publisher},
    workspace::worktrees::assignments,
    CoreResult, OpenMode, ProjectKey, Store, StoreChannel, TaskState,
};
use rusqlite::Transaction;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{fs, os::unix::fs::PermissionsExt, path::Path, process::Command, time::Instant};
use support::{with_goal, Project};

const CHECK: [&str; 4] = ["/usr/bin/grep", "-q", "expected-text", "verify.txt"];

struct Host;
impl SchedulingPolicy for Host {
    fn may_claim(&self, _: &Transaction<'_>, _: &str, _: &str) -> CoreResult<bool> {
        Ok(true)
    }

    fn supports_review_worktrees(&self) -> bool {
        true
    }
}

fn git(root: &Path, args: &[&str]) -> String {
    let output = Command::new("/usr/bin/git")
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .current_dir(root)
        .args([
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "commit.gpgsign=false",
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.invalid",
        ])
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap().trim().into()
}

fn observe(root: &Path) -> completion::EvidenceSnapshot {
    let mut snapshot = completion::EvidenceSnapshot {
        head: Some(git(root, &["rev-parse", "HEAD"])),
        ignored_digest: Some(format!(
            "{:x}",
            Sha256::digest(
                git(
                    root,
                    &["ls-files", "--others", "--ignored", "--exclude-standard"]
                )
                .as_bytes()
            )
        )),
        ..Default::default()
    };
    for path in ["shared.txt", "foreign.txt", "verify.txt"] {
        let bytes = fs::read(root.join(path)).unwrap();
        let mode = fs::metadata(root.join(path)).unwrap().permissions().mode() & 0o777;
        snapshot.task_files.insert(
            path.to_owned(),
            format!("file:{mode:o}:{:x}", Sha256::digest(bytes)),
        );
    }
    let entries = serde_json::to_vec(&snapshot.task_files).unwrap();
    snapshot.project_digest = Some(format!("{:x}", Sha256::digest(entries)));
    snapshot
}

fn start(
    store: &Store,
    task: &str,
    nodes: &[(&str, &str, &[&str])],
    read_only: bool,
    snapshot: &completion::EvidenceSnapshot,
) -> OwnerEpoch {
    let machine = TaskMachine::new(store);
    let owner = machine
        .create(
            task,
            "Update or inspect the assigned files",
            "fixture-owner",
        )
        .unwrap();
    machine
        .transition(
            task,
            &owner,
            "planning",
            TaskState::Planning,
            None,
            &FoundationGuards,
        )
        .unwrap();
    let nodes: Vec<_> = nodes
        .iter()
        .map(|(id, path, deps)| {
            json!({
                "id":id,"role":if *id == "foreign" { "frontend-dev" } else { "backend-dev" },"objective":format!("Work on {path}"),
                "scope":[path],"dependencies":deps,"read_only":read_only,
            })
        })
        .collect();
    store
        .write(|db| {
            plan::accept_tx(
                db,
                task,
                "coordinator",
                "plan",
                &with_goal(&json!({"tasks":nodes,"verification":[CHECK]})),
            )?;
            completion::execution_baseline_tx(db, task, snapshot)
        })
        .unwrap();
    owner
}

fn claims(store: &Store, task: &str, owner: &OwnerEpoch) -> Vec<String> {
    scheduler::claim_ready(store, task, owner, "fixture-host", &Host).unwrap()
}

fn only_claim(store: &Store, task: &str, owner: &OwnerEpoch) -> String {
    let claims = claims(store, task, owner);
    assert_eq!(claims.len(), 1, "{task}: {claims:?}");
    claims.into_iter().next().unwrap()
}

fn connect(store: &Store, task: &str, owner: &OwnerEpoch, assignment: &str) -> Credential {
    store
        .write(|db| {
            let channel = channels::issue_tx(db, task, owner, Principal::Worker { assignment })?;
            channels::bind_session_tx(db, &channel, assignment)?;
            Ok(channel)
        })
        .unwrap()
}

fn report(
    store: &Store,
    task: &str,
    assignment: &str,
    worker: &Credential,
    root: &Path,
    summary: &str,
) -> String {
    let channel = &worker.channel_id;
    let publisher = Publisher::new(store);
    let draft = publisher
        .create_draft(task, channel, "general", "draft")
        .unwrap();
    publisher
        .write_draft(
            task,
            channel,
            &draft.draft_id,
            &format!("Cortex draft ID: `{}`\n\n{summary}", draft.draft_id),
        )
        .unwrap();
    let published = publisher
        .publish(
            task,
            channel,
            &draft.draft_id,
            "publish",
            Publication {
                title: "Observed execution",
                summary,
                author: "worker",
                source_revision: 0,
                artifacts: json!([]),
            },
        )
        .unwrap();
    let result = json!({"report_ref":published.report_id,"summary":summary,"checks":[]});
    let mut snapshot = observe(root);
    snapshot
        .artifacts
        .insert(published.report_id.clone(), published.sha256);
    store.write(|db| {
        db.execute("INSERT INTO task_events(task_id,event_type,assignment_ref,dedup_key,payload_json,origin,created_at)
            VALUES (?,'worker_result',?,?,?,'runtime',?)", (task,assignment,format!("result:{assignment}"),
            result.to_string(), cortex_core::now()))?;
        completion::record_result_tx(db, task, assignment, &result, &snapshot)?;
        channels::revoke_tx(db, channel)?;
        db.execute("UPDATE delegation_provisioning SET status='terminated' WHERE channel_id=?", [channel])?;
        lifecycle::event_tx(db, task, "WORKER_RELEASED", json!({"assignment_ref":assignment}))?;
        Ok(())
    }).unwrap();
    published.report_id
}

fn event_count(store: &Store, task: &str, kind: &str) -> i64 {
    store
        .read(|db| {
            Ok(db.query_row(
                "SELECT count(*) FROM runtime_events WHERE task_id=? AND type=?",
                (task, kind),
                |row| row.get(0),
            )?)
        })
        .unwrap()
}

#[test]
fn overnight_tasks_preserve_independent_work_during_question_session_loss_and_verifier_interruption(
) {
    let fixture = Project::new();
    let root = fixture.0.join("project");
    let worktrees = fixture.0.join("worktrees");
    fs::create_dir(&root).unwrap();
    fs::create_dir(&worktrees).unwrap();
    fs::set_permissions(&worktrees, fs::Permissions::from_mode(0o700)).unwrap();
    git(&root, &["init", "-q"]);
    fs::write(root.join(".gitignore"), "/.cortex-dev/\n").unwrap();
    for file in ["shared.txt", "foreign.txt", "verify.txt"] {
        fs::write(root.join(file), "base\n").unwrap();
    }
    git(&root, &["add", "."]);
    git(&root, &["commit", "-qm", "Base"]);
    let key = ProjectKey::new(&root, StoreChannel::Dev).unwrap();
    let store = Store::open(key, OpenMode::Initialize).unwrap();
    let baseline = observe(&root);
    let owner = start(
        &store,
        "writer",
        &[("edit", "shared.txt", &[])],
        false,
        &baseline,
    );
    let first = only_claim(&store, "writer", &owner);
    let writer = connect(&store, "writer", &owner, &first);
    let peer = start(
        &store,
        "peer",
        &[
            ("shared", "shared.txt", &[]),
            ("foreign", "foreign.txt", &["shared"]),
        ],
        false,
        &baseline,
    );

    let (question, question_since, peer_since) = store
        .write(|db| {
            let effect = json!({"complete":false,"path":"shared.txt","settled":false});
            lifecycle::request_tx(
                db,
                "writer",
                &writer.channel_id,
                "edit-in-flight",
                "project_write",
                &effect,
                || Ok(effect.clone()),
            )?;
            let q = waits::request_tx_bound(
                db,
                "writer",
                &writer.channel_id,
                "question",
                &[waits::QuestionForm {
                    question: "Keep the two independent additions?".into(),
                    description: None,
                    options: vec!["Keep both".into(), "Stop".into()],
                }],
            )?;
            let question_since = Instant::now();
            let blocker = admission::write_blocker_tx(db, "peer")?.unwrap();
            assert_eq!(blocker["holder_task"], "writer");
            assert_eq!(blocker["holder_assignment"], first);
            let notice = lifecycle::event_tx(db, "peer", "NATIVE_WRITE_CONFLICT_WAITING", blocker)?;
            let peer_since = Instant::now();
            let started: i64 = db.query_row(
                "SELECT CAST(strftime('%s',created_at) AS INTEGER) FROM runtime_events WHERE id=?",
                [notice],
                |row| row.get(0),
            )?;
            let deadline = started + scheduling_watchdog::IDLE_SECS;
            assert!(!scheduling_watchdog::wait_recheck(db, "peer", deadline - 1)?.1);
            scheduling_watchdog::record_wait_tx(db, "peer", deadline)?;
            let stale: String = db.query_row(
                "SELECT payload_json FROM runtime_events WHERE task_id='peer' AND type=?",
                [scheduling_watchdog::STALE_WAIT_EVENT],
                |row| row.get(0),
            )?;
            let stale: Value = serde_json::from_str(&stale)?;
            assert_eq!(stale["blocker"]["holder_assignment"], first);
            assert_eq!(stale["wait_seconds"], scheduling_watchdog::IDLE_SECS);
            Ok((q, question_since, peer_since))
        })
        .unwrap();
    assert!(claims(&store, "peer", &peer).is_empty());
    let before_peer = fs::read(root.join("shared.txt")).unwrap();
    store
        .write(|db| {
            let wait = waits::current_tx(db, "writer", &first)?.unwrap();
            assert!(waits::poll_question_scope_tx(db, &wait)?);
            assert!(admission::write_blocker_tx(db, "peer")?.is_some());
            // Complete the adapter's in-flight operation at the observation boundary.
            // Core owns the decision to release scope, while the adapter settles its receipt.
            fs::write(root.join("shared.txt"), "base\n").unwrap();
            let settled =
                json!({"complete":true,"settled":true,"outcome":"applied","path":"shared.txt"});
            assert_eq!(
                db.execute(
                    "UPDATE runtime_requests SET result_json=? WHERE task_id='writer'
                 AND actor=? AND request_key='edit-in-flight' AND operation='project_write'",
                    (settled.to_string(), &writer.channel_id)
                )?,
                1
            );
            assert!(!waits::poll_question_scope_tx(db, &wait)?);
            Ok(())
        })
        .unwrap();
    assert_eq!(
        event_count(&store, "writer", "WORKER_WRITE_SCOPE_YIELDED"),
        1
    );
    let peer_shared = only_claim(&store, "peer", &peer);
    let peer_wait = peer_since.elapsed();
    let peer_worker = connect(&store, "peer", &peer, &peer_shared);
    let question_id = question["question_id"].as_str().unwrap();
    store
        .write(|db| {
            assert!(waits::answer_tx(
                db,
                "writer",
                question_id,
                "Keep both",
                "text",
                None
            )?);
            assert!(waits::claim_tx(db, "writer", &first, &first)?.is_none());
            Ok(())
        })
        .unwrap();
    let answered = Instant::now();
    fs::write(root.join("shared.txt"), "base\npeer\n").unwrap();
    let peer_report = report(
        &store,
        "peer",
        &peer_shared,
        &peer_worker,
        &root,
        "Added the peer line",
    );
    let foreign = only_claim(&store, "peer", &peer);
    let foreign_worker = connect(&store, "peer", &peer, &foreign);
    store
        .write(|db| {
            let claim = waits::claim_tx(db, "writer", &first, &first)?.unwrap();
            assert_eq!(claim["answer"], "Keep both");
            let wait = &claim["wait"];
            assert!(waits::finish_tx(
                db,
                "writer",
                wait["wait_id"].as_str().unwrap(),
                wait["delivery_id"].as_str().unwrap(),
                None
            )?);
            assert!(waits::claim_tx(db, "writer", &first, &first)?.is_none());
            Ok(())
        })
        .unwrap();
    assert_eq!(
        event_count(&store, "writer", "WORKER_WRITE_SCOPE_RECLAIMED"),
        1
    );
    eprintln!(
        "Observed peer wait to claim {peer_wait:?}, writer question to answer {:?}, answer to reclaimed write scope {:?}. Watchdog age injected at {} s.",
        answered.duration_since(question_since),
        answered.elapsed(),
        scheduling_watchdog::IDLE_SECS
    );
    let updated = fs::read_to_string(root.join("shared.txt")).unwrap();
    assert_ne!(before_peer, updated.as_bytes());
    fs::write(root.join("shared.txt"), format!("{updated}writer\n")).unwrap();
    let writer_report = report(
        &store,
        "writer",
        &first,
        &writer,
        &root,
        "Preserved both lines",
    );
    let measured = observe(&root);
    store
        .write(|db| {
            lifecycle::event_tx(
                db,
                "writer",
                "NATIVE_PROJECT_WRITTEN",
                json!({"path":"shared.txt"}),
            )?;
            completion::add_review_tx(db, "writer", &measured)
        })
        .unwrap();
    let review_started = Instant::now();
    let review = only_claim(&store, "writer", &owner);
    let copy =
        assignments::provision_review(&store, "writer", &owner, &review, &worktrees).unwrap();
    let review_digest = || {
        store
            .read(|db| assignments::review_source_digest(db, "writer", &review))
            .unwrap()
            .unwrap()
    };
    let frozen = review_digest();
    eprintln!(
        "Review claim to isolated copy observation {:?}",
        review_started.elapsed()
    );

    let verifier = start(
        &store,
        "verification",
        &[("inspect", "verify.txt", &[])],
        true,
        &measured,
    );
    let stale = only_claim(&store, "verification", &verifier);
    let stale_worker = connect(&store, "verification", &verifier, &stale);
    let attempt = store
        .read(|db| {
            Ok(
                channels::authenticate(db, &stale_worker.channel_id, stale_worker.secret(), true)?
                    .attempt,
            )
        })
        .unwrap();
    let now = (chrono::Utc::now().timestamp() - 10) as f64;
    let retry_observation = |process| retry::RetryObservation {
        assignment: &stale,
        attempt: Some(&attempt),
        process,
        now,
        window: retry::RetryWindow::default(),
    };
    assert_eq!(
        store
            .write(|db| channels::issue_tx(
                db,
                "verification",
                &verifier,
                Principal::Worker { assignment: &stale }
            ))
            .err()
            .unwrap()
            .code(),
        "session_already_provisioned"
    );
    let recovery_started = Instant::now();
    assert_eq!(
        store
            .write(|db| retry::retry_lost_tx(
                db,
                "verification",
                &retry_observation(ProcessObservation::Unknown)
            ))
            .unwrap_err()
            .code(),
        "lost_worker_termination_unconfirmed"
    );
    assert!(claims(&store, "verification", &verifier).is_empty());
    store
        .write(|db| {
            retry::retry_lost_tx(
                db,
                "verification",
                &retry_observation(ProcessObservation::ConfirmedExited),
            )
        })
        .unwrap();
    assert!(claims(&store, "verification", &verifier).is_empty());
    store
        .write(|db| {
            assert!(domain::return_to_coordinator_tx(
                db,
                "verification",
                "worker_attempt_lost"
            )?);
            Ok(())
        })
        .unwrap();
    TaskMachine::new(&store)
        .transition(
            "verification",
            &verifier,
            "recover-planning",
            TaskState::Planning,
            None,
            &FoundationGuards,
        )
        .unwrap();
    store.write(|db| {
        plan::accept_tx(db, "verification", "coordinator", "recovery-plan", &with_goal(&json!({
            "tasks": [{"id":"inspect","role":"backend-dev","objective":"Inspect current verification evidence after the lost worker",
                "scope":["verify.txt"],"dependencies":[],"read_only":true}],
            "verification":[CHECK]
        })))?;
        completion::execution_baseline_tx(db, "verification", &measured)
    }).unwrap();
    let replacement = only_claim(&store, "verification", &verifier);
    assert_ne!(replacement, stale);
    let replacement_worker = connect(&store, "verification", &verifier, &replacement);
    eprintln!(
        "Unconfirmed exit to coordinator-approved connection {:?}",
        recovery_started.elapsed()
    );
    let verification_report = report(
        &store,
        "verification",
        &replacement,
        &replacement_worker,
        &root,
        "Inspected verification input",
    );
    store
        .write(|db| {
            completion::add_review_tx(db, "verification", &measured)?;
            let (state, revision) = domain::task_tx(db, "verification")?;
            assert_eq!(state, TaskState::Verifying);
            let intent = json!({"revision":revision,"argv":[CHECK]});
            lifecycle::request_tx(
                db,
                "verification",
                "native-verifier",
                "interrupted-verifier",
                "native_verification_intent",
                &intent,
                || Ok(intent.clone()),
            )?;
            assert_eq!(
                completion::interrupted_verification_runs(db, "verification")?,
                vec![("interrupted-verifier".to_owned(), intent)]
            );
            assert_eq!(
                completion::settle_interrupted_verification_tx(db, "verification")?,
                1
            );
            assert_eq!(
                completion::settle_interrupted_verification_tx(db, "verification")?,
                0
            );
            let rerun: String = db.query_row(
                "SELECT payload_json FROM runtime_events WHERE task_id='verification' AND type='VERIFICATION_RERUN'",
                [],
                |row| row.get(0),
            )?;
            let rerun: Value = serde_json::from_str(&rerun)?;
            assert_eq!(rerun["revision"], revision);
            assert_eq!(rerun["intent"], "interrupted-verifier");
            assert_eq!(rerun["outcome"], "unknown");
            assert_eq!(rerun["argv"], json!([CHECK]));
            assert_eq!(domain::task_tx(db, "verification")?.0, TaskState::Verifying);
            Ok(())
        })
        .unwrap();
    assert_eq!(
        event_count(&store, "verification", "VERIFICATION_FAILED"),
        0
    );
    let rerun_started = Instant::now();
    let status = Command::new(CHECK[0])
        .args(&CHECK[1..])
        .current_dir(&root)
        .status()
        .unwrap();
    assert_eq!(status.code(), Some(1));
    let argv = CHECK.map(str::to_owned);
    store
        .write(|db| {
            let key = "observed-failed-grep";
            completion::retain_check_tx(
                db,
                "verification",
                &verifier,
                key,
                &argv,
                &CommandObservation {
                    complete: true,
                    exit_code: status.code(),
                    receipt_ref: key.into(),
                },
                &measured,
            )?;
            assert!(!completion::record_verification_tx(
                db,
                "verification",
                &[key.into()],
                &measured
            )?);
            Ok(())
        })
        .unwrap();
    assert_eq!(
        event_count(&store, "verification", "VERIFICATION_FAILED"),
        1
    );
    let retries = event_count(&store, "verification", "ASSIGNMENT_RETRIED");
    let reruns = event_count(&store, "verification", "VERIFICATION_RERUN");
    assert_eq!((retries, reruns), (0, 1));
    eprintln!(
        "Worker retries {retries}, verification reruns {reruns}, check start to failure record {:?}",
        rerun_started.elapsed()
    );
    assert_eq!(
        event_count(&store, "verification", "VERIFICATION_PASSED"),
        0
    );

    fs::write(root.join("foreign.txt"), "base\nforeign\n").unwrap();
    let foreign_report = report(
        &store,
        "peer",
        &foreign,
        &foreign_worker,
        &root,
        "Finished dependent work",
    );
    assert_eq!(
        fs::read(copy.path().join("foreign.txt")).unwrap(),
        b"base\n"
    );
    assert_eq!(
        fs::read(copy.path().join("shared.txt")).unwrap(),
        b"base\npeer\nwriter\n"
    );
    assert_eq!(review_digest(), frozen);

    store.read(|db| {
        let mut results = db.prepare("SELECT json_extract(result_json,'$.report_ref') FROM runtime_nodes
            WHERE status='completed' ORDER BY task_id,node_id")?;
        let reports = results.query_map([], |row| row.get::<_, String>(0))?
            .collect::<Result<std::collections::BTreeSet<_>, _>>()?;
        assert_eq!(reports, [peer_report, foreign_report, writer_report, verification_report].into_iter().collect());
        let mut events = db.prepare("SELECT task_id,type,created_at FROM runtime_events WHERE type IN
            ('TASK_SCHEDULING_WAIT_STALE','WORKER_WRITE_SCOPE_YIELDED','WORKER_WRITE_SCOPE_RECLAIMED','WORKER_COMPLETED','REVIEW_WORKTREE_SELECTED','WORKER_FAILED','RETURNED_TO_COORDINATOR','VERIFICATION_RERUN','VERIFICATION_FAILED') ORDER BY id")?;
        let timeline = events.query_map([], |row| Ok((row.get::<_,String>(0)?,row.get::<_,String>(1)?,row.get::<_,String>(2)?)))?
            .collect::<Result<Vec<_>, _>>()?;
        assert!(timeline.iter().all(|(_,_,time)| chrono::DateTime::parse_from_rfc3339(time).is_ok()));
        for (task, expected) in [
            ("writer", &["WORKER_WRITE_SCOPE_YIELDED", "WORKER_WRITE_SCOPE_RECLAIMED", "WORKER_COMPLETED", "REVIEW_WORKTREE_SELECTED"][..]),
            ("peer", &["TASK_SCHEDULING_WAIT_STALE", "WORKER_COMPLETED", "WORKER_COMPLETED"][..]),
            ("verification", &["WORKER_FAILED", "RETURNED_TO_COORDINATOR", "WORKER_COMPLETED", "VERIFICATION_RERUN", "VERIFICATION_FAILED"][..]),
        ] {
            let observed: Vec<_> = timeline.iter().filter(|(id, _, _)| id == task)
                .map(|(_, kind, _)| kind.as_str()).collect();
            assert_eq!(observed, expected, "{task}");
        }
        let (state, _) = domain::task_tx(db, "verification")?;
        assert_ne!(state, TaskState::Completed);
        let usage: i64 = db.query_row("SELECT count(*) FROM usage_records", [], |row| row.get(0))?;
        assert_eq!(usage, 0);
        eprintln!("Timeline (task, transition, observed UTC timestamp): {timeline:?}. Provider usage unobserved (no provider launched).");
        Ok(())
    }).unwrap();
}

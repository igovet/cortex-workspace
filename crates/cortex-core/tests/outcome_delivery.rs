//! Acceptance of independent issue delivery against a local scripted provider.
mod support;

use cortex_core::{
    lifecycle::{
        completion::{self, EvidenceSnapshot},
        event_tx, outcome_readiness, outcome_review, plan, review, worker_checks, TaskMachine,
    },
    store::documents::{Publication, Publisher},
    CoreResult, Store,
};
use rusqlite::{Connection, OptionalExtension, Transaction};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap, fs, os::unix::fs::PermissionsExt, path::Path, process::Command,
    time::Instant,
};
use support::Project;

const TASK: &str = "deliver-three-issues";
const REPOSITORY: &str = "fixture/independent-delivery";
const ISSUES: [i64; 3] = [38, 40, 41];

fn node(issue: i64) -> String {
    format!("issue-{issue}")
}

fn required_check(issue: i64) -> [String; 4] {
    [
        "/usr/bin/grep".into(),
        "-qx".into(),
        "fixed".into(),
        format!("issue-{issue}.fixed"),
    ]
}

fn accept_plan(store: &Store) {
    TaskMachine::new(store)
        .create(
            TASK,
            "Verify and close three independently fixed issues",
            "owner",
        )
        .unwrap();
    let outcomes: Vec<_> = ISSUES
        .iter()
        .map(|&issue| {
            json!({
                "id": node(issue),
                "statement": format!("Close verified issue {issue}"),
                "ready_action": {"repository": REPOSITORY, "issue": issue},
            })
        })
        .collect();
    let tasks: Vec<_> = ISSUES
        .iter()
        .map(|&issue| {
            json!({
                "id": node(issue),
                "role": "backend-dev",
                "objective": format!("Retain the fixed code and verify issue {issue}"),
                "dependencies": [],
                "scope": [format!("issue-{issue}.fixed")],
                "delivers": [node(issue)],
            })
        })
        .collect();
    let verification: Vec<_> = ISSUES.iter().map(|&issue| required_check(issue)).collect();
    let verification_outcomes: Vec<_> = ISSUES
        .iter()
        .map(|&issue| {
            json!({
                "argv": required_check(issue), "outcomes": [node(issue)]
            })
        })
        .collect();
    let mut plan = json!({
        "review_policy":{"intermediate":true},
        "outcomes": outcomes, "tasks": tasks, "verification": verification,
        "verification_outcomes_by_command": verification_outcomes,
    });
    support::fixture_choices::fill_plan_choices(&mut plan);
    store
        .write(|db| {
            event_tx(
                db,
                TASK,
                "USER_STEERING",
                json!({"text":"Close issues #38, #40, #41", "request":"owner-delivery"}),
            )?;
            db.execute(
                "UPDATE runtime_tasks SET state='PLANNING' WHERE task_id=?",
                [TASK],
            )?;
            plan::accept_routed_tx(db, TASK, "coordinator", "initial-plan", &plan, &json!([]))?;
            Ok(())
        })
        .unwrap();
}

fn event_count(store: &Store, kind: &str) -> i64 {
    store
        .read(|db| {
            Ok(db.query_row(
                "SELECT count(*) FROM runtime_events WHERE task_id=? AND type=?",
                (TASK, kind),
                |row| row.get(0),
            )?)
        })
        .unwrap()
}

fn recursive_collectors(store: &Store) -> CoreResult<i64> {
    store.read(|db| {
        Ok(db.query_row(
            "SELECT count(*) FROM runtime_nodes WHERE task_id=? AND instr(node_id,'_evidence_')=1",
            [TASK],
            |row| row.get(0),
        )?)
    })
}

fn observe_project(root: &Path) -> EvidenceSnapshot {
    let mut digest = Sha256::new();
    let mut snapshot = EvidenceSnapshot::default();
    for issue in ISSUES {
        let name = format!("issue-{issue}.fixed");
        let path = root.join(&name);
        let bytes = fs::read(&path).unwrap();
        let mode = fs::metadata(path).unwrap().permissions().mode() & 0o777;
        digest.update(issue.to_be_bytes());
        digest.update((bytes.len() as u64).to_be_bytes());
        digest.update(&bytes);
        snapshot
            .task_files
            .insert(name, format!("file:{mode:o}:{:x}", Sha256::digest(bytes)));
    }
    snapshot.project_digest = Some(format!("{:x}", digest.finalize()));
    snapshot
}

fn run_check(
    store: &Store,
    root: &Path,
    issue: i64,
    assignment: &str,
    snapshot: &EvidenceSnapshot,
) -> Vec<Value> {
    let argv = required_check(issue);
    let output = Command::new(&argv[0])
        .args(&argv[1..])
        .current_dir(root)
        .output()
        .unwrap();
    assert!(output.status.success(), "fixture check failed for #{issue}");
    assert!(output.stdout.is_empty() && output.stderr.is_empty());
    assert_eq!(
        observe_project(root).project_digest,
        snapshot.project_digest
    );
    let reference = format!("native-command:check-{assignment}");
    let receipt = json!({
        "argv": argv, "cwd": root, "profile": "project-check", "tool_call_ref": reference,
        "complete": true, "exit_code": output.status.code(), "revision_digest": snapshot.project_digest,
    });
    store.write(|db| {
        db.execute(
            "INSERT INTO runtime_requests VALUES (?, 'required-check', ?, 'command_run', ?, ?)",
            (TASK, format!("channel-{assignment}"), format!("{:x}", Sha256::digest(json!(argv).to_string())), receipt.to_string()),
        )?;
        let checks = worker_checks::evaluate(
            &[json!({"name":format!("check issue {issue}"),"outcome":"passed","tool_call_ref":reference})],
            &[worker_checks::Run { operation: "command_run".into(), receipt, order: 1,
                output_verified: true, work_set: None }],
            snapshot.project_digest.as_deref(),
        )?;
        assert_eq!(checks[0]["evidence_strength"], "verified");
        Ok(checks)
    }).unwrap()
}

fn bind_attempt(db: &Transaction<'_>, node: &str, assignment: &str, role: &str) -> CoreResult<()> {
    let attempt = format!("attempt-{assignment}");
    let channel = format!("channel-{assignment}");
    assert_eq!(
        db.execute(
            "UPDATE runtime_nodes SET status='running',assignment_ref=?
         WHERE task_id=? AND node_id=? AND status='pending'",
            (assignment, TASK, node),
        )?,
        1,
        "expected pending node {node}"
    );
    db.execute(
        "INSERT INTO delegation_provisioning
         (idempotency_key,task_id,attempt_id,role_id,step,status,channel_id,engine_session_ref,owner_epoch,created_at,updated_at)
         VALUES (?,?,?,?,'ready','ready',?,?,1,'now','now')",
        (assignment, TASK, &attempt, role, &channel, format!("session-{assignment}")),
    )?;
    db.execute(
        "INSERT INTO trusted_channels
         (channel_id,secret_hash,task_id,principal_thread_id,role,assignment_id,attempt_id,owner_epoch,issued_at)
         VALUES (?,'fixture',?,'thread','worker',?,?,1,'now')",
        (&channel, TASK, assignment, &attempt),
    )?;
    let model = if role == "worker-code-reviewer" {
        "reviewer"
    } else {
        "executor"
    };
    event_tx(
        db,
        TASK,
        "ASSIGNMENT_CREATED",
        json!({
            "node":node,"assignment_ref":assignment,"revision":1,
        }),
    )?;
    event_tx(
        db,
        TASK,
        "NATIVE_ROUTE_SELECTED",
        json!({
            "assignment_ref": assignment, "node": node, "revision": 1,
            "route_engine": "fixture", "model": model, "decision": {},
        }),
    )?;
    Ok(())
}

fn submit_result(
    store: &Store,
    assignment: &str,
    snapshot: &mut EvidenceSnapshot,
    mut result: Value,
) -> String {
    let channel = format!("channel-{assignment}");
    let summary = result["summary"].as_str().unwrap();
    let publisher = Publisher::new(store);
    let draft = publisher
        .create_draft(TASK, &channel, "general", "write-report")
        .unwrap();
    publisher
        .write_draft(
            TASK,
            &channel,
            &draft.draft_id,
            &format!("Cortex draft ID: `{}`\n\n{summary}", draft.draft_id),
        )
        .unwrap();
    let report = publisher
        .publish(
            TASK,
            &channel,
            &draft.draft_id,
            "publish-report",
            Publication {
                title: "Issue delivery evidence",
                summary,
                author: "worker",
                source_revision: 0,
                artifacts: json!([]),
            },
        )
        .unwrap();
    snapshot
        .artifacts
        .insert(report.report_id.clone(), report.sha256);
    result["report_ref"] = json!(report.report_id);
    store.write(|db| {
        db.execute(
            "INSERT INTO task_events(task_id,event_type,assignment_ref,dedup_key,payload_json,origin,created_at)
             VALUES (?,'worker_result',?,?,?,'runtime','now')",
            (TASK, assignment, format!("result:{assignment}"), json!({"report_ref":report.report_id}).to_string()),
        )?;
        completion::record_result_tx(db, TASK, assignment, &result, snapshot)?;
        db.execute("UPDATE delegation_provisioning SET status='terminated' WHERE idempotency_key=?", [assignment])?;
        db.execute("UPDATE trusted_channels SET revoked_at='now' WHERE channel_id=?", [&channel])?;
        db.execute(
            "INSERT INTO capacity_reservations VALUES (?,'fixture',?,?,?,'worker','released','now','now','process_exited')",
            (format!("capacity-{assignment}"), TASK, assignment, format!("attempt-{assignment}")),
        )?;
        event_tx(db, TASK, "WORKER_RELEASED", json!({"assignment_ref":assignment}))?;
        Ok(())
    }).unwrap();
    report.report_id
}

struct IssueProvider(Connection);

impl IssueProvider {
    fn open(path: &Path) -> Self {
        let db = Connection::open(path).unwrap();
        db.execute_batch(
            "PRAGMA foreign_keys=ON;
             CREATE TABLE IF NOT EXISTS issues (number INTEGER PRIMARY KEY);
             CREATE TABLE IF NOT EXISTS closures (
                 number INTEGER PRIMARY KEY REFERENCES issues(number),
                 request TEXT NOT NULL UNIQUE,
                 observed_micros INTEGER NOT NULL
             );
             INSERT OR IGNORE INTO issues VALUES (38), (40), (41);",
        )
        .unwrap();
        Self(db)
    }

    fn close(&self, issue: i64, request: &str, started: Instant) {
        // A duplicate invocation fails, even with the same request key. This
        // keeps the fixture from passing by silently deduplicating on behalf of Cortex.
        self.0
            .execute(
                "INSERT INTO closures VALUES (?, ?, ?)",
                (
                    issue,
                    request,
                    i64::try_from(started.elapsed().as_micros()).unwrap(),
                ),
            )
            .unwrap();
    }

    fn issue_body(&self, issue: i64) -> String {
        json!({
            "number": issue,
            "state": if self.observed(issue).is_some() { "CLOSED" } else { "OPEN" },
            "url": format!("https://github.com/{REPOSITORY}/issues/{issue}"),
        })
        .to_string()
    }

    fn observed(&self, issue: i64) -> Option<(String, i64)> {
        self.0
            .query_row(
                "SELECT request, observed_micros FROM closures WHERE number=?",
                [issue],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .unwrap()
    }
}

const DELIVERY_CHANNEL: &str = "fixture-provider-channel";

fn readiness(store: &Store, issue: i64, snapshot: &EvidenceSnapshot) -> Value {
    store
        .read(|db| outcome_readiness::status(db, TASK, &node(issue), snapshot, &Default::default()))
        .unwrap()
}

fn dispatch_close(
    store: &Store,
    provider: &IssueProvider,
    issue: i64,
    snapshot: &EvidenceSnapshot,
    started: Instant,
) -> (String, String) {
    let readiness = readiness(store, issue, snapshot);
    assert_eq!(readiness["state"], "ready", "issue #{issue}: {readiness}");
    let binding = readiness["binding"].as_str().unwrap().to_owned();
    let key = format!("close-{issue}");
    let action = store
        .write(|db| {
            let spec = outcome_readiness::specs(db, TASK)?
                .into_iter()
                .find(|spec| spec.id == node(issue))
                .unwrap();
            let decision = outcome_readiness::owner_directive(db, TASK, issue as u64)?.unwrap();
            outcome_readiness::authorize_tx(
                db,
                TASK,
                &node(issue),
                &binding,
                &key,
                DELIVERY_CHANNEL,
                decision,
                snapshot,
                &Default::default(),
            )?;
            Ok(spec)
        })
        .unwrap();
    assert_eq!(
        (action.repository.as_str(), action.issue),
        (REPOSITORY, issue as u64)
    );
    provider.close(issue, &key, started);
    store.write(|db| {
        let receipt = json!({"argv":action.close_argv(),"settled":true,"complete":true,"exit_code":0});
        db.execute("INSERT INTO runtime_requests VALUES (?, ?, ?, 'outside_command', 'fixture-close', ?)",
            (TASK, &key, DELIVERY_CHANNEL, receipt.to_string()))?;
        event_tx(db, TASK, "NATIVE_OUTSIDE_SETTLED", json!({
            "channel_id":DELIVERY_CHANNEL,"request_key":key,"allowed":true,
        }))?;
        Ok(())
    }).unwrap();
    (binding, key)
}

fn confirm_readback(store: &Store, provider: &IssueProvider, issue: i64, binding: &str) {
    let key = format!("read-after-close-{issue}");
    let reference = format!("native-command:{key}");
    store.write(|db| {
        let spec = outcome_readiness::specs(db, TASK)?.into_iter().find(|spec| spec.id == node(issue)).unwrap();
        event_tx(db, TASK, "NATIVE_COMMAND_STARTED", json!({"ref":reference}))?;
        let mut receipt = json!({"argv":spec.view_argv(),"settled":true,"complete":true,"exit_code":0,
            "output_complete":true,"output_truncated":false,"tool_call_ref":reference});
        let mut observed = receipt.clone();
        observed["output"] = json!(provider.issue_body(issue));
        receipt["reply"] = json!({"isError":false,"structuredContent":observed});
        db.execute("INSERT INTO runtime_requests VALUES (?, ?, ?, 'outside_command', 'fixture-read', ?)",
            (TASK, &key, DELIVERY_CHANNEL, receipt.to_string()))?;
        let observe = || outcome_readiness::observe_provider_tx(db, TASK, &node(issue), binding, DELIVERY_CHANNEL, &key);
        let first = observe()?;
        assert_eq!(first["provider_state"], "CLOSED");
        assert_eq!(first, observe()?, "identical provider readback replay must not record a duplicate");
        Ok(())
    }).unwrap();
}

fn scoped_review(store: &Store, root: &Path, snapshot: &mut EvidenceSnapshot, issue: i64) {
    let assignment = format!("scoped-{issue}");
    store.write(|db| {
        outcome_review::queue_tx(db, TASK)?;
        let review_node: String = db.query_row(
            "SELECT json_extract(payload_json,'$.node') FROM runtime_events WHERE task_id=?
             AND type='OUTCOME_REVIEW_QUEUED' AND json_extract(payload_json,'$.id')=? ORDER BY id DESC LIMIT 1",
            (TASK, node(issue)), |row| row.get(0),
        )?;
        if issue == ISSUES[0] {
            db.execute_batch("SAVEPOINT verify_scoped_claim")?;
            let (owner, epoch) = db.query_row(
                "SELECT owner_ref,epoch FROM task_owners WHERE task_id=?", [TASK],
                |row| Ok((row.get(0)?,row.get(1)?)),
            )?;
            let owner = cortex_core::ownership::OwnerEpoch { owner, epoch };
            db.execute(
                "INSERT INTO runtime_nodes VALUES (?,1,'_fixture_live_sibling','worker-backend-dev',
                 'Write an unrelated file','[]','[\"other.txt\"]','execution','running','fixture-sibling',NULL)",
                [TASK],
            )?;
            let ready = cortex_core::scheduler::claim_ready_tx(
                db, TASK, &owner, "fixture", &cortex_core::scheduler::policy::NativePolicy::default(),
            )?;
            let claim: String = db.query_row(
                "SELECT assignment_ref FROM runtime_nodes WHERE task_id=? AND node_id=? AND status='running'",
                (TASK, &review_node), |row| row.get(0),
            )?;
            assert!(ready.contains(&claim));
            db.execute_batch("ROLLBACK TO verify_scoped_claim; RELEASE verify_scoped_claim")?;
        }
        bind_attempt(db, &review_node, &assignment, "worker-code-reviewer")?;
        let path = format!("issue-{issue}.fixed");
        let read = fs::read(root.join(&path)).unwrap();
        let hash = format!("{:x}", Sha256::digest(&read));
        let hashes = BTreeMap::from([(path.clone(), hash.clone())]);
        let packet = outcome_review::packet(db, TASK, &review_node, &hashes)?.unwrap();
        assert_eq!(read, b"fixed\n");
        assert_eq!(packet["changed_files"]["files"][0]["current_sha256"], hash);
        event_tx(db, TASK, "REVIEW_PACKET", json!({
            "assignment_ref":assignment,"node":review_node,"packet":packet,
            "binding":packet["review_binding"],
        }))?;
        completion::start_review_tx(db, TASK, &assignment, snapshot)?;
        let preflight = completion::review_coverage_status_tx(
            db, TASK, &assignment, None, |candidate| candidate == path,
            |candidate| hashes.get(candidate).cloned(),
        )?;
        assert_eq!(preflight["all_current_versions_read"], false);
        assert_eq!(preflight["files"][0]["path"], path);
        db.execute(
            "INSERT INTO runtime_requests VALUES (?, ?, ?, 'native_file_read', 'fixture-read', ?)",
            (TASK, format!("file-read:{:x}", Sha256::digest(path.as_bytes())), format!("channel-{assignment}"),
             json!({"sha256":hash,"complete":true,"content":"text"}).to_string()),
        )?;
        Ok(())
    }).unwrap();
    submit_result(
        store,
        &assignment,
        snapshot,
        json!({
            "summary": format!("Independent review of issue {issue} repair"), "verdict":"APPROVE", "checks":[],
            "goal_coverage":[{"id":node(issue),"delivered":true}],
        }),
    );
}

fn begin_review(store: &Store, snapshot: &EvidenceSnapshot, cycle: i64) -> String {
    let node = format!("_review_{cycle}");
    let assignment = format!("review-{cycle}");
    store
        .write(|db| {
            completion::add_review_tx(db, TASK, snapshot)?;
            bind_attempt(db, &node, &assignment, "worker-code-reviewer")?;
            completion::start_review_tx(db, TASK, &assignment, snapshot)?;
            Ok(())
        })
        .unwrap();
    assignment
}

#[test]
fn independent_issue_closure_resumes_only_the_executor_missing_a_check() {
    exercise_issue_closure(false);
}

#[test]
fn legacy_ready_actions_still_review_and_refresh_without_a_review_policy() {
    exercise_issue_closure(true);
}

fn exercise_issue_closure(legacy_plan: bool) {
    let project = Project::new();
    let provider_project = Project::new();
    let provider_path = provider_project.0.join("provider.sqlite3");
    let provider = IssueProvider::open(&provider_path);
    let store = project.open();
    let started = Instant::now();
    for issue in ISSUES {
        fs::write(project.0.join(format!("issue-{issue}.fixed")), "unfixed\n").unwrap();
        assert!(provider.observed(issue).is_none());
    }
    accept_plan(&store);
    if legacy_plan {
        // Reopen a plan accepted before review_policy was introduced. The
        // action, producer, checks and owner authorization stay unchanged.
        store.write(|db| {
            db.execute("UPDATE runtime_tasks SET plan_json=json_remove(plan_json,'$.review_policy') WHERE task_id=?", [TASK])?;
            db.execute("UPDATE runtime_events SET payload_json=json_remove(payload_json,'$.plan.review_policy')
                WHERE task_id=? AND type='PLAN_ACCEPTED'", [TASK])?;
            Ok(())
        }).unwrap();
    }
    store
        .write(|db| completion::execution_baseline_tx(db, TASK, &observe_project(&project.0)))
        .unwrap();
    for issue in ISSUES {
        let assignment = format!("execute-{issue}");
        let path = format!("issue-{issue}.fixed");
        store
            .write(|db| bind_attempt(db, &node(issue), &assignment, "worker-backend-dev"))
            .unwrap();
        fs::write(project.0.join(&path), "fixed\n").unwrap();
        store
            .write(|db| {
                event_tx(
                    db,
                    TASK,
                    "NATIVE_PROJECT_WRITTEN",
                    json!({
                        "channel_id":format!("channel-{assignment}"),"path":path,
                    }),
                )?;
                Ok(())
            })
            .unwrap();
    }
    let mut snapshot = observe_project(&project.0);
    let mut repair_reports = Vec::new();
    for issue in ISSUES {
        let assignment = format!("execute-{issue}");
        let checks = if issue == 41 {
            vec![]
        } else {
            run_check(&store, &project.0, issue, &assignment, &snapshot)
        };
        repair_reports.push(submit_result(
            &store,
            &assignment,
            &mut snapshot,
            json!({
                "summary": format!("Retained issue {issue} repair"), "checks": checks,
            }),
        ));
    }
    for issue in ISSUES {
        scoped_review(&store, &project.0, &mut snapshot, issue);
    }
    // A sibling can integrate another version after the scoped reviewer exits.
    // The provider observes the new bytes and the runtime requeues just that review.
    let edited = project.0.join("issue-38.fixed");
    fs::write(&edited, "sibling changed the reviewed file\n").unwrap();
    let drifted = observe_project(&project.0);
    store.write(|db| {
        db.execute_batch("SAVEPOINT verify_scoped_drift")?;
        let spec = outcome_readiness::specs(db, TASK)?.into_iter().find(|spec| spec.issue == 38).unwrap();
        let event = outcome_readiness::execution(db, TASK, &spec)?.unwrap().0;
        assert!(outcome_review::approved(db, TASK, &spec, &drifted, event)?.is_none());
        assert!(outcome_review::refresh_tx(db, TASK, &spec, &drifted, event)?);
        assert!(!outcome_review::refresh_tx(db, TASK, &spec, &drifted, event)?);
        let pending: i64 = db.query_row(
            "SELECT count(*) FROM runtime_nodes WHERE task_id=? AND stage='outcome_review' AND status='pending'",
            [TASK], |row| row.get(0),
        )?;
        assert_eq!(pending, 1);
        db.execute_batch("ROLLBACK TO verify_scoped_drift; RELEASE verify_scoped_drift")?;
        Ok(())
    }).unwrap();
    fs::write(edited, "fixed\n").unwrap();
    let missing_check = readiness(&store, 41, &snapshot);
    assert_eq!(missing_check["state"], "verification_pending");
    assert_eq!(missing_check["missing_verification"], json!([required_check(41)]));
    assert_eq!(missing_check["verified_checks"], json!([]));
    assert!(provider.observed(41).is_none());
    assert_eq!(event_count(&store, "VERIFICATION_PASSED"), 0);
    let (binding, request) = dispatch_close(&store, &provider, 38, &snapshot, started);
    // Interrupt after the provider mutation but before readback. The restored
    // Cortex store requires reconciliation instead of admitting a second close.
    drop(provider);
    drop(store);
    let store = project.open();
    let provider = IssueProvider::open(&provider_path);
    assert_eq!(
        readiness(&store, 38, &snapshot)["state"],
        "reconciliation_required"
    );
    store
        .write(|db| {
            let owner = outcome_readiness::owner_directive(db, TASK, 38)?.unwrap();
            assert_eq!(
                outcome_readiness::authorize_tx(
                    db,
                    TASK,
                    &node(38),
                    &binding,
                    &request,
                    DELIVERY_CHANNEL,
                    owner,
                    &snapshot,
                    &Default::default()
                )
                .unwrap_err()
                .code(),
                "outcome_not_ready"
            );
            Ok(())
        })
        .unwrap();
    confirm_readback(&store, &provider, 38, &binding);
    let (second, _) = dispatch_close(&store, &provider, 40, &snapshot, started);
    confirm_readback(&store, &provider, 40, &second);
    assert!(provider.observed(41).is_none());
    assert_eq!(event_count(&store, "REVIEW_EVIDENCE_RETURNED"), 0);
    let first = begin_review(&store, &snapshot, 1);
    submit_result(
        &store,
        &first,
        &mut snapshot,
        json!({
            "summary": "The first two repairs are verified. Issue 41 needs its check.",
            "checks": [], "verdict": "REQUEST_CHANGES",
            "goal_coverage": [
                {"id": node(38), "delivered": true}, {"id": node(40), "delivered": true},
                {"id": node(41), "delivered": false}
            ],
            "findings": [{"type":"evidence", "node": node(41), "report_ref": repair_reports[2],
                "files": [], "cross_cutting": false, "fix": "Run /usr/bin/grep -qx fixed issue-41.fixed."}],
        }),
    );
    store
        .write(|db| {
            review::advance_tx(db, TASK)?;
            let packet = support::authorize_review_repair(db, TASK)?;
            assert_eq!(packet["evidence_nodes"], json!([node(41)]));
            Ok(())
        })
        .unwrap();
    store
        .read(|db| {
            let continuation = review::evidence_continuation(db, TASK, 1, &node(41))?.unwrap();
            assert_eq!(continuation["previous_assignment"], "execute-41");
            assert_eq!(continuation["previous_report"], repair_reports[2]);
            assert!(continuation["action"]
                .as_str()
                .unwrap()
                .contains("issue-41.fixed"));
            Ok(())
        })
        .unwrap();
    assert_eq!(recursive_collectors(&store).unwrap(), 0);
    assert_eq!(event_count(&store, "PLAN_ACCEPTED"), 1);
    assert_eq!(event_count(&store, "REVIEW_EVIDENCE_RETURNED"), 1);
    assert_eq!(readiness(&store, 41, &snapshot)["state"], "repair_pending");

    let resumed = "execute-41-resumed";
    store
        .write(|db| {
            bind_attempt(db, &node(41), resumed, "worker-backend-dev")?;
            event_tx(
                db,
                TASK,
                "NATIVE_WRITER_TURN_STARTED",
                json!({
                    "channel_id":format!("channel-{resumed}"),"turn":"resumed-check-turn"
                }),
            )?;
            Ok(())
        })
        .unwrap();
    let checks = run_check(&store, &project.0, 41, resumed, &snapshot);
    store
        .write(|db| {
            event_tx(
                db,
                TASK,
                "NATIVE_WRITER_TURN_CHANGES",
                json!({
                    "channel_id":format!("channel-{resumed}"),"turn":"resumed-check-turn",
                    "changed_paths_complete":true,"changed_paths":[],
                }),
            )?;
            Ok(())
        })
        .unwrap();
    submit_result(
        &store,
        resumed,
        &mut snapshot,
        json!({
            "summary":"Completed the missing check on the unchanged issue 41 repair", "checks":checks,
        }),
    );
    store
        .write(|db| outcome_review::queue_tx(db, TASK))
        .unwrap();
    assert_eq!(event_count(&store, "OUTCOME_REVIEW_QUEUED"), 3);
    assert_eq!(
        readiness(&store, 41, &snapshot)["evidence"]["review_event"],
        missing_check["review_event"]
    );
    let (third, _) = dispatch_close(&store, &provider, 41, &snapshot, started);
    confirm_readback(&store, &provider, 41, &third);

    for issue in ISSUES {
        assert_eq!(readiness(&store, issue, &snapshot)["state"], "confirmed");
        assert_eq!(
            provider.observed(issue).unwrap().0,
            format!("close-{issue}")
        );
    }
    assert_eq!(event_count(&store, "OUTCOME_ACTION_AUTHORIZED"), 3);
    assert_eq!(event_count(&store, "OUTCOME_ACTION_OBSERVED"), 3);
    assert_eq!(recursive_collectors(&store).unwrap(), 0);
    let new_plans = event_count(&store, "PLAN_ACCEPTED") - 1 + event_count(&store, "PLAN_AMENDED");
    let resumed_executions: i64 = store
        .read(|db| {
            Ok(db.query_row(
                "SELECT sum(assignments - 1) FROM (
           SELECT count(*) AS assignments FROM runtime_events e JOIN runtime_nodes n
             ON n.task_id=e.task_id AND n.node_id=json_extract(e.payload_json,'$.node')
           WHERE e.task_id=? AND e.type='ASSIGNMENT_CREATED' AND n.stage='execution'
           GROUP BY n.node_id
         )",
                [TASK],
                |row| row.get(0),
            )?)
        })
        .unwrap();
    assert_eq!((new_plans, resumed_executions), (0, 1));
    let first = provider.observed(38).unwrap().1;
    let second = provider.observed(40).unwrap().1;
    let last = provider.observed(41).unwrap().1;
    assert!(first <= second && second <= last);
    println!("First closure {first} µs, last closure {last} µs, new plans {new_plans}, reassigned executions {resumed_executions}");
}

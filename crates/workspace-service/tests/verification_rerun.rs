//! The runtime's own verification through the real driver and the real read-only
//! verifier sandbox, with fake commands (POSIX shell scripts in the project):
//! an environmental outcome is rerun once by the runtime, a persisting one is the
//! runtime's own wait (no replan, no model call) rechecked later, a real failure stays
//! a failure, and an interrupted run is settled unknown and rerun.
#[path = "support/hermetic.rs"]
mod hermetic;

use cortex_core::{ownership::OwnerEpoch, OpenMode, ProjectKey, Store, StoreChannel};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{os::unix::fs::DirBuilderExt, path::PathBuf};
use workspace_service::native_sessions::NativeHost;

struct Project(PathBuf);
impl Project {
    fn new(name: &str) -> Self {
        let path =
            std::env::temp_dir().join(format!("verification-rerun-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&path)
            .unwrap();
        assert!(std::process::Command::new("/usr/bin/git")
            .args(["init", "-q"])
            .current_dir(&path)
            .status()
            .unwrap()
            .success());
        // `state/` is git-ignored: the verifier may write there, and a change there
        // is not a change of the reviewed checkout.
        std::fs::write(path.join(".gitignore"), "state/\n").unwrap();
        std::fs::create_dir(path.join("state")).unwrap();
        std::fs::write(
            path.join("check.sh"),
            "case \"$1\" in\n\
             flaky) if [ -e state/ran ]; then exit 0; fi; : > state/ran; exit 127;;\n\
             missing) if [ -e state/ok ]; then exit 0; fi; echo 'cargo: not found' >&2; exit 127;;\n\
             fail) echo 'assertion failed: left == right'; exit 1;;\n\
             elapsed) if [ -e state/elapsed ]; then exit 0; fi; : > state/elapsed;\n\
               echo 'test tests::timing ... FAILED';\n\
               echo \"thread 'tests::timing' panicked at src/timing.rs:3:5:\";\n\
               echo 'independent assignment blocked: Elapsed(())'; exit 101;;\n\
             flakytest) if [ -e state/flaky ]; then exit 0; fi; : > state/flaky;\n\
               echo 'test tests::timing ... FAILED';\n\
               echo \"thread 'tests::timing' panicked at src/a.rs:3:5:\";\n\
               echo 'assertion failed: left == right'; exit 101;;\n\
             owned) echo 'test tests::a ... FAILED';\n\
               echo \"thread 'tests::a' panicked at src/a.rs:3:5:\";\n\
               echo 'assertion failed: left == right'; exit 101;;\n\
             *) exit 0;;\n\
             esac\n",
        )
        .unwrap();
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
}
impl Drop for Project {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
async fn close(host: NativeHost) {
    tokio::task::spawn_blocking(move || drop(host))
        .await
        .unwrap();
}

/// A task whose single plan node is already complete and whose project did not
/// change since its baseline: the driver records the baseline, needs no review
/// (`REVIEW_NOT_REQUIRED`) and runs the plan's verification.
async fn verifying(p: &Project, mode: &str) -> (NativeHost, OwnerEpoch, Store) {
    let h = p.host().await;
    let o = h
        .create("t".into(), "Verify fixture".into(), "owner".into())
        .await
        .unwrap();
    let s = p.store();
    s.write(|db| {
        db.execute("UPDATE runtime_tasks SET state='PLAN_READY',revision=1,plan_json=? WHERE task_id='t'",
            [json!({"tasks":[],"verification":[["/bin/sh","check.sh",mode]]}).to_string()])?;
        db.execute("INSERT INTO runtime_nodes VALUES ('t',1,'work','worker-backend-dev','Work','[]','[\"src\"]','execution','completed','a',?)",
            [json!({"report_ref":"r","report_digest":"f".repeat(64),"checks":[]}).to_string()])?;
        Ok(())
    })
    .unwrap();
    // The baseline step: PLAN_READY to EXECUTING.
    let step = h.advance("t".into(), o.clone()).await.unwrap();
    assert_eq!(step["state"], "EXECUTING", "{step}");
    (h, o, s)
}
fn count(s: &Store, kind: &str) -> i64 {
    s.read(|db| {
        Ok(db.query_row(
            "SELECT count(*) FROM runtime_events WHERE task_id='t' AND type=?",
            [kind],
            |r| r.get(0),
        )?)
    })
    .unwrap()
}
fn latest(s: &Store, kind: &str) -> Value {
    s.read(|db| {
        let raw: String = db.query_row(
            "SELECT payload_json FROM runtime_events WHERE task_id='t' AND type=? ORDER BY id DESC LIMIT 1",
            [kind],
            |r| r.get(0),
        )?;
        Ok(serde_json::from_str(&raw)?)
    })
    .unwrap()
}
fn state(s: &Store) -> String {
    s.read(|db| {
        Ok(db.query_row(
            "SELECT state FROM runtime_tasks WHERE task_id='t'",
            [],
            |r| r.get(0),
        )?)
    })
    .unwrap()
}
/// Whether the read-only verifier sandbox could run anything here: an unavailable
/// sandbox is reported and the scenario is not run, never treated as a pass.
fn sandbox_ran(s: &Store) -> bool {
    let unavailable: bool = s
        .read(|db| {
            Ok(db.query_row(
                "SELECT EXISTS(SELECT 1 FROM runtime_requests WHERE operation='native_command_output'
                 AND json_extract(result_json,'$.observation.failure')='native_verification_sandbox_unavailable')",
                [],
                |r| r.get(0),
            )?)
        })
        .unwrap();
    if unavailable {
        println!("native verification sandbox unavailable: scenario not run");
    }
    !unavailable
}

/// A real read-only verifier on a shared Git checkout retains a witness tied to
/// its actual command receipt. This exercises the service boundary used by the
/// cross-task handoff; a failure alone does not establish a handoff.
#[tokio::test]
async fn shared_checkout_verifier_retains_real_branch_and_manifest_witness() {
    let p = Project::new("peer-witness");
    let (h, o, s) = verifying(&p, "fail").await;
    let _peer = h
        .create("peer".into(), "Peer fixture".into(), "peer-owner".into())
        .await
        .unwrap();
    s.write(|db| {
        db.execute(
            "UPDATE runtime_tasks SET state='PLANNING' WHERE task_id='peer'",
            [],
        )?;
        Ok(())
    })
    .unwrap();
    reconcile(&h, &o).await;
    if sandbox_ran(&s) {
        let failed = latest(&s, "VERIFICATION_FAILED");
        assert_eq!(failed["checks"][0]["exit_code"], 1);
        let witness: Value = s.read(|db| {
            let raw: String = db.query_row(
                "SELECT result_json FROM runtime_requests WHERE task_id='t' AND actor='native-verifier-witness' AND operation='verification_witness'",
                [], |r| r.get(0))?;
            Ok(serde_json::from_str(&raw)?)
        }).unwrap();
        let branch = std::process::Command::new("/usr/bin/git")
            .args(["symbolic-ref", "--quiet", "HEAD"])
            .current_dir(&p.0)
            .output()
            .unwrap();
        assert!(branch.status.success());
        assert_eq!(
            witness["branch"],
            String::from_utf8(branch.stdout).unwrap().trim()
        );
        assert_eq!(
            witness["cwd"],
            p.0.canonicalize().unwrap().to_str().unwrap()
        );
        assert_eq!(witness["receipt_ref"], failed["checks"][0]["receipt_ref"]);
        assert_eq!(
            witness["checkout_digest"],
            failed["observed_checkout_digest"]
        );
        assert_eq!(
            witness["files"]["check.sh"],
            format!(
                "{:x}",
                Sha256::digest(std::fs::read(p.0.join("check.sh")).unwrap())
            )
        );
        assert!(witness["manifest"]["check.sh"].is_string());
    }
    close(h).await;
}

/// cortex t_e308 274436/274464: a bare program the verifier did not find (exit 127)
/// failed verification and replanned. The runtime reruns it once itself; the rerun's
/// pass counts.
#[tokio::test]
async fn an_environmental_outcome_is_rerun_once_and_the_rerun_counts() {
    let p = Project::new("flaky");
    let (h, o, s) = verifying(&p, "flaky").await;
    reconcile(&h, &o).await;
    if sandbox_ran(&s) {
        assert_eq!(count(&s, "VERIFICATION_RERUN"), 1);
        let rerun = latest(&s, "VERIFICATION_RERUN");
        assert_eq!(rerun["reason"], "program_not_found");
        assert_eq!(rerun["argv"], json!(["/bin/sh", "check.sh", "flaky"]));
        assert_eq!(count(&s, "VERIFICATION_PASSED"), 1);
        assert_eq!(count(&s, "VERIFICATION_FAILED"), 0);
        let passed = latest(&s, "VERIFICATION_PASSED");
        assert_eq!(passed["checks"][0]["exit_code"], 0);
        // Both runs are retained; only the rerun is the check.
        let outputs: i64 = s
            .read(|db| {
                Ok(db.query_row(
                    "SELECT count(*) FROM runtime_requests WHERE operation='native_command_output'",
                    [],
                    |r| r.get(0),
                )?)
            })
            .unwrap();
        assert_eq!(outputs, 2);
    }
    close(h).await;
}

/// The same environmental failure after the rerun is the runtime's own wait: the
/// task stays VERIFYING with no failure recorded, nothing runs before the recheck is
/// due, and the due recheck verifies once the environment is back.
#[tokio::test]
async fn a_persisting_environmental_failure_waits_and_is_rechecked_without_a_replan() {
    let p = Project::new("missing");
    let (h, o, s) = verifying(&p, "missing").await;
    let step = h.advance("t".into(), o.clone()).await.unwrap();
    if sandbox_ran(&s) {
        assert_eq!(step["verificationWait"], true, "{step}");
        assert_eq!(step["state"], "VERIFYING");
        assert_eq!(state(&s), "VERIFYING");
        assert_eq!(count(&s, "VERIFICATION_RERUN"), 1);
        assert_eq!(count(&s, "VERIFICATION_FAILED"), 0);
        assert_eq!(count(&s, "AUTOMATIC_CONTINUATION"), 0);
        let wait = latest(&s, "VERIFICATION_ENVIRONMENT_WAIT");
        assert_eq!(wait["reason"], "program_not_found");
        assert_eq!(wait["attempt"], 1);
        assert_eq!(wait["receipts"].as_array().unwrap().len(), 2);
        // Before the recheck is due nothing runs.
        let started = count(&s, "NATIVE_COMMAND_STARTED");
        let again = h.advance("t".into(), o.clone()).await.unwrap();
        assert_eq!(again["verificationWait"], true);
        assert_eq!(count(&s, "NATIVE_COMMAND_STARTED"), started);
        // The environment is back and the recheck is due: one run, no second rerun.
        std::fs::write(p.0.join("state/ok"), "").unwrap();
        s.write(|db| {
            db.execute("UPDATE runtime_events SET payload_json=json_set(payload_json,'$.retry_not_before',0)
                WHERE task_id='t' AND type='VERIFICATION_ENVIRONMENT_WAIT'", [])?;
            Ok(())
        })
        .unwrap();
        reconcile(&h, &o).await;
        assert_eq!(count(&s, "NATIVE_COMMAND_STARTED"), started + 1);
        assert_eq!(count(&s, "VERIFICATION_RERUN"), 1);
        assert_eq!(count(&s, "VERIFICATION_PASSED"), 1);
        assert_eq!(count(&s, "VERIFICATION_FAILED"), 0);
    }
    close(h).await;
}

/// The runtime's technical consultation of the coordinator, played by the
/// fixture: it records the coordinator's decision to ask the owner with the
/// question the runtime allows for this request, then finishes the consultation.
fn coordinator_asks_owner(s: &Store) {
    use cortex_core::{
        channels::{self, Principal},
        lifecycle::automatic::{self, ConsultationAdmission, ConsultationDecision},
    };
    s.write(|db| {
        let owed = automatic::owed(db, "t")?.expect("a consultation is owed");
        assert_eq!(owed.evidence["strategy"], automatic::TECHNICAL_CONSULTATION);
        db.execute(
            "UPDATE runtime_events SET payload_json=json_set(payload_json,'$.not_before',0)
             WHERE task_id='t' AND type='AUTOMATIC_TECHNICAL_CONSULTATION_SETTLED'
               AND json_extract(payload_json,'$.continuation_event')=?",
            [owed.event],
        )?;
        let ConsultationAdmission::Run(admission) =
            automatic::admit_consultation_tx(db, "t", owed.event)?
        else {
            panic!("the consultation was not admitted");
        };
        let owner = db.query_row(
            "SELECT owner_ref,epoch FROM task_owners WHERE task_id='t'",
            [],
            |r| {
                Ok(OwnerEpoch {
                    owner: r.get(0)?,
                    epoch: r.get(1)?,
                })
            },
        )?;
        let request = format!("stop:{}:{admission}", owed.event);
        let credential = channels::issue_tx(
            db,
            "t",
            &owner,
            Principal::TechnicalRecovery {
                request: &request,
                action: "retry",
            },
        )?;
        channels::bind_session_tx(db, &credential, "fixture-coordinator")?;
        let identity =
            channels::authenticate(db, &credential.channel_id, credential.secret(), true)?;
        channels::record_technical_recovery_tx(
            db,
            &identity,
            &credential.channel_id,
            &json!({"decision":"ask_owner","reason":"Only the owner can decide about the verifier environment.",
                "question":{"text":"The final check cannot run in the verifier environment. `/bin/sh check.sh missing`: the program is not found there. How should it continue?",
                "description":"The verifier could not start the check.",
                "options":automatic::consultation_question_actions(db, "t", &request)?
                    .into_iter().map(|action| json!({"action":action,"label":format!("Choose {action}")}))
                    .collect::<Vec<_>>()}}),
        )?;
        channels::revoke_tx(db, &credential.channel_id)?;
        db.execute(
            "UPDATE delegation_provisioning SET status='terminated' WHERE channel_id=?",
            [&credential.channel_id],
        )?;
        automatic::finish_consultation_tx(db, "t", owed.event, ConsultationDecision::AskOwner)
    })
    .unwrap();
}

/// Exhausted rechecks and consultation open one delivery decision. Its
/// evidence names the command and reason without certifying a result.
#[tokio::test]
async fn after_the_ten_minute_recheck_the_runtime_asks_once_with_the_verification_evidence() {
    let p = Project::new("asked");
    let (h, o, s) = verifying(&p, "missing").await;
    h.advance("t".into(), o.clone()).await.unwrap();
    if sandbox_ran(&s) {
        // The 1, 2 and 5 minute rechecks were spent; the 10-minute one is due.
        s.write(|db| {
            db.execute("UPDATE runtime_events SET payload_json=json_set(payload_json,'$.attempt',4,'$.retry_not_before',0)
                WHERE task_id='t' AND type='VERIFICATION_ENVIRONMENT_WAIT'", [])?;
            Ok(())
        })
        .unwrap();
        // The runtime holds the task for its technical consultation of the
        // coordinator before any owner question exists.
        let step = h.advance("t".into(), o.clone()).await.unwrap();
        assert_eq!(step["state"], "RECOVERING", "{step}");
        assert_eq!(count(&s, "USER_QUESTION_REQUESTED"), 0);
        coordinator_asks_owner(&s);
        assert_eq!(state(&s), "WAITING_USER");
        assert_eq!(count(&s, "OWNER_ROUTING_QUESTION_REQUESTED"), 1);
        assert_eq!(count(&s, "TASK_PAUSED_BY_RUNTIME"), 0);
        assert_eq!(count(&s, "USER_QUESTION_REQUESTED"), 0);
        assert_eq!(count(&s, "VERIFICATION_FAILED"), 0);
        assert_eq!(count(&s, "VERIFICATION_PASSED"), 0);
        let report = latest(&s, "OWNER_ROUTING_QUESTION_REQUESTED");
        assert_eq!(report["facts"]["reason"], "verifier_environment");
        let text = report["facts"]["stop_text"].as_str().unwrap();
        assert!(text.contains("`/bin/sh check.sh missing`"), "{text}");
        assert!(text.contains("the program is not found there"), "{text}");
        // Re-entering the driver must not repeat the command or the question.
        let started = count(&s, "NATIVE_COMMAND_STARTED");
        let step = h.advance("t".into(), o.clone()).await.unwrap();
        assert_eq!(step["state"], "WAITING_USER");
        assert_eq!(count(&s, "OWNER_ROUTING_QUESTION_REQUESTED"), 1);
        assert_eq!(count(&s, "NATIVE_COMMAND_STARTED"), started);
        assert_eq!(count(&s, "USER_QUESTION_REQUESTED"), 0);
    }
    close(h).await;
}

/// A nonzero exit with complete output is a real failure: no rerun, no wait.
#[tokio::test]
async fn a_real_failure_stays_a_failure() {
    let p = Project::new("fail");
    let (h, o, s) = verifying(&p, "fail").await;
    h.advance("t".into(), o.clone()).await.unwrap();
    if sandbox_ran(&s) {
        assert_eq!(count(&s, "VERIFICATION_RERUN"), 0);
        assert_eq!(count(&s, "VERIFICATION_ENVIRONMENT_WAIT"), 0);
        assert_eq!(count(&s, "VERIFICATION_FAILED"), 1);
        let failed = latest(&s, "VERIFICATION_FAILED");
        assert!(failed["failure_key"].is_string());
        // What failed travels with the event (and the capsule), since no worker
        // channel can read the runtime's own verifier output.
        assert_eq!(
            failed["diagnostics"][0]["argv"],
            json!(["/bin/sh", "check.sh", "fail"])
        );
        assert!(failed["diagnostics"][0]["excerpt"]
            .as_str()
            .unwrap()
            .contains("assertion failed: left == right"));
        assert_eq!(state(&s), "PLANNING");
    }
    close(h).await;
}

/// cortex t_5715 288531-288538: a run interrupted by a restart left its intent
/// unfinished and every later verification of the revision was refused
/// `native_verification_outcome_unknown`. It is settled unknown and verification
/// runs again.
#[tokio::test]
async fn an_interrupted_run_is_settled_unknown_and_verification_runs_again() {
    let p = Project::new("interrupted");
    let (h, o, s) = verifying(&p, "pass").await;
    s.write(|db| {
        db.execute("INSERT INTO runtime_requests VALUES ('t','verify-interrupted','native-verifier','native_verification_intent','d',?)",
            [json!({"revision":1,"digest":"d","binding_digest":"d"}).to_string()])?;
        Ok(())
    })
    .unwrap();
    reconcile(&h, &o).await;
    if sandbox_ran(&s) {
        let rerun = latest(&s, "VERIFICATION_RERUN");
        assert_eq!(rerun["reason"], "outcome_unknown");
        assert_eq!(rerun["settled_by"], "runtime_reverify");
        let finish: String = s
            .read(|db| Ok(db.query_row("SELECT result_json FROM runtime_requests WHERE actor='native-verifier-finish' AND request_key='verify-interrupted'", [], |r| r.get(0))?))
            .unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&finish).unwrap()["outcome"],
            "unknown"
        );
        assert_eq!(count(&s, "VERIFICATION_PASSED"), 1);
    }
    close(h).await;
}

/// Advance past a passing verification. The fixture has no published reports, so
/// reconciliation itself refuses (`not_found`) after the verification is recorded;
/// what this file checks is the recorded verification.
async fn reconcile(h: &NativeHost, o: &OwnerEpoch) {
    match h.advance("t".into(), o.clone()).await {
        Ok(_) => {}
        Err(e) => assert_eq!(e.code(), "not_found"),
    }
}

/// cortex t_5181 609926: a test that failed only on its timing deadline (`Elapsed`)
/// under host load replanned the whole task. The runtime reruns only that command
/// once; the rerun's pass completes the verification without a replan.
#[tokio::test]
async fn a_timing_deadline_failure_is_rerun_once_and_passes_without_a_replan() {
    let p = Project::new("elapsed");
    let (h, o, s) = verifying(&p, "elapsed").await;
    reconcile(&h, &o).await;
    if sandbox_ran(&s) {
        assert_eq!(count(&s, "VERIFICATION_RERUN"), 1);
        let rerun = latest(&s, "VERIFICATION_RERUN");
        assert_eq!(rerun["reason"], "test_deadline");
        assert_eq!(rerun["argv"], json!(["/bin/sh", "check.sh", "elapsed"]));
        assert_eq!(count(&s, "VERIFICATION_PASSED"), 1);
        assert_eq!(count(&s, "VERIFICATION_FAILED"), 0);
        assert_eq!(count(&s, "PLAN_ACCEPTED"), 0);
        assert_eq!(count(&s, "VERIFICATION_REPAIR_ASSIGNED"), 0);
        assert_ne!(state(&s), "PLANNING");
    }
    close(h).await;
}

/// A test that fails once and passes on the runtime's rerun is a flaky test: the rerun
/// runs alone, the flake is recorded with both receipts and its scenarios, and the
/// verification passes without a repair cycle or a replan.
#[tokio::test]
async fn a_failing_test_that_passes_on_the_rerun_is_recorded_as_flaky_and_opens_no_repair() {
    let p = Project::new("flakytest");
    let (h, o, s) = verifying(&p, "flakytest").await;
    reconcile(&h, &o).await;
    if sandbox_ran(&s) {
        assert_eq!(count(&s, "VERIFICATION_RERUN"), 1);
        let rerun = latest(&s, "VERIFICATION_RERUN");
        assert_eq!(rerun["class"], "test_failure");
        assert_eq!(rerun["exclusive"], true);
        assert_eq!(count(&s, "VERIFICATION_FLAKY_TEST"), 1);
        let flaky = latest(&s, "VERIFICATION_FLAKY_TEST");
        assert_eq!(flaky["argv"], json!(["/bin/sh", "check.sh", "flakytest"]));
        assert_eq!(flaky["first_receipt"], rerun["first_receipt"]);
        assert_ne!(flaky["first_receipt"], flaky["rerun_receipt"]);
        assert!(flaky["scenarios"][0]
            .as_str()
            .unwrap()
            .contains("tests::timing"));
        assert_eq!(count(&s, "VERIFICATION_PASSED"), 1);
        assert_eq!(count(&s, "VERIFICATION_FAILED"), 0);
        assert_eq!(count(&s, "VERIFICATION_REPAIR_ASSIGNED"), 0);
        assert_eq!(count(&s, "VERIFIER_BASE_CHECKED"), 0);
        assert_ne!(state(&s), "PLANNING");
    }
    close(h).await;
}

/// A second branch `docs` beside the fixture's `work` (scope `src`), both completed
/// in the accepted plan.
fn two_branches(s: &Store, verification: Value) {
    s.write(|db| {
        db.execute("INSERT INTO runtime_nodes VALUES ('t',1,'docs','worker-technical-writer','Docs','[]','[\"docs\"]','execution','completed','b',?)",
            [json!({"report_ref":"r2","report_digest":"e".repeat(64),"checks":[]}).to_string()])?;
        db.execute("UPDATE runtime_tasks SET plan_json=? WHERE task_id='t'",
            [json!({"tasks":[{"id":"work"},{"id":"docs"}],"verification":verification}).to_string()])?;
        Ok(())
    })
    .unwrap();
}
fn nodes(s: &Store) -> Vec<(String, String)> {
    s.read(|db| {
        Ok(db
            .prepare(
                "SELECT node_id,objective FROM runtime_nodes WHERE task_id='t' ORDER BY rowid",
            )?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<Result<Vec<_>, _>>()?)
    })
    .unwrap()
}

/// An assertion failure in a file of branch `work` goes back to `work` only, as a
/// targeted repair of the same revision with the command and the failure excerpt in
/// its objective, not as a new plan.
#[tokio::test]
async fn an_assertion_failure_in_an_owned_file_is_repaired_by_that_branch_only() {
    let p = Project::new("owned");
    let (h, o, s) = verifying(&p, "owned").await;
    two_branches(&s, json!([["/bin/sh", "check.sh", "owned"]]));
    let _ = h.advance("t".into(), o.clone()).await;
    if sandbox_ran(&s) {
        assert_eq!(count(&s, "VERIFICATION_FAILED"), 1);
        // A failing test is rerun once, alone; its repeat failure counts.
        assert_eq!(count(&s, "VERIFICATION_RERUN"), 1);
        let rerun = latest(&s, "VERIFICATION_RERUN");
        assert_eq!(rerun["class"], "test_failure");
        assert_eq!(rerun["exclusive"], true);
        assert_eq!(count(&s, "VERIFICATION_FLAKY_TEST"), 0);
        assert_eq!(
            latest(&s, "VERIFICATION_FAILED")["failure_classes"][0]["class"],
            "test_failure"
        );
        // No Git base is recorded for this checkout: the base check is recorded as not
        // made, never as a pass, and the failure takes the normal repair route.
        let checked = latest(&s, "VERIFIER_BASE_CHECKED");
        assert_eq!(checked["verdict"], "not_checked");
        assert_eq!(checked["reason"], "no_recorded_base");
        assert_eq!(count(&s, "VERIFIER_BASE_CHECKED"), 1);
        assert_eq!(count(&s, "VERIFIER_BROKEN"), 0);
        assert_eq!(count(&s, "VERIFICATION_REPAIR_ASSIGNED"), 1);
        let repair = latest(&s, "VERIFICATION_REPAIR_ASSIGNED");
        assert_eq!(repair["fixes"], json!(["_fix_0_work"]), "{repair}");
        assert_eq!(repair["attempt"], 1);
        assert_eq!(
            repair["rerun_first"],
            json!([["/bin/sh", "check.sh", "owned"]])
        );
        assert_eq!(repair["routes"][0]["files"], json!(["src/a.rs"]));
        let fixes: Vec<_> = nodes(&s)
            .into_iter()
            .filter(|(id, _)| id.starts_with("_fix_"))
            .collect();
        assert_eq!(fixes.len(), 1, "{fixes:?}");
        assert_eq!(fixes[0].0, "_fix_0_work");
        assert!(
            fixes[0].1.contains("/bin/sh check.sh owned"),
            "{}",
            fixes[0].1
        );
        assert!(
            fixes[0].1.contains("assertion failed: left == right"),
            "{}",
            fixes[0].1
        );
        assert!(fixes[0].1.contains("src/a.rs"), "{}", fixes[0].1);
        assert_eq!(count(&s, "PLAN_ACCEPTED"), 0);
        assert_eq!(count(&s, "AUTOMATIC_CONTINUATION"), 0);
        assert_ne!(state(&s), "PLANNING");
    }
    close(h).await;
}

/// After a targeted repair the failed command runs first and a repeated failure ends
/// the run: the other command stays owed, and the failure is routed again.
#[tokio::test]
async fn after_a_repair_the_failed_command_runs_first_and_a_repeat_stops_the_run() {
    let p = Project::new("first");
    let (h, o, s) = verifying(&p, "owned").await;
    let pass = json!(["/bin/sh", "check.sh", "pass"]);
    let owned = json!(["/bin/sh", "check.sh", "owned"]);
    two_branches(&s, json!([pass, owned]));
    s.write(|db| {
        cortex_core::lifecycle::event_tx(
            db,
            "t",
            "VERIFICATION_REPAIR_ASSIGNED",
            json!({"revision":1,"verification_event":0,"attempt":1,"fixes":["_fix_0_work"],
                "commands":[owned],"rerun_first":[owned]}),
        )?;
        Ok(())
    })
    .unwrap();
    let _ = h.advance("t".into(), o.clone()).await;
    if sandbox_ran(&s) {
        let first: Value = s
            .read(|db| {
                let raw: String = db.query_row(
                    "SELECT payload_json FROM runtime_events WHERE task_id='t' AND type='NATIVE_COMMAND_STARTED' AND json_extract(payload_json,'$.verificationIndex') IS NOT NULL ORDER BY id LIMIT 1",
                    [], |r| r.get(0))?;
                Ok(serde_json::from_str(&raw)?)
            })
            .unwrap();
        assert_eq!(first["argv"], owned, "{first}");
        let failed = latest(&s, "VERIFICATION_FAILED");
        assert_eq!(failed["checks"].as_array().unwrap().len(), 1, "{failed}");
        assert_eq!(failed["checks"][0]["argv"], owned);
        assert_eq!(failed["unresolved_commands"], json!([owned, pass]));
        let repair = latest(&s, "VERIFICATION_REPAIR_ASSIGNED");
        assert_eq!(repair["attempt"], 2, "{repair}");
        assert_eq!(count(&s, "VERIFICATION_REPAIR_ASSIGNED"), 2);
    }
    close(h).await;
}

/// The failed command runs first, but a pass needs the full set; its checks are
/// recorded in plan order.
#[tokio::test]
async fn after_a_repair_the_full_set_must_pass_in_plan_order() {
    let p = Project::new("fullset");
    let (h, o, s) = verifying(&p, "pass").await;
    let a = json!(["/bin/sh", "check.sh", "pass"]);
    let b = json!(["/bin/sh", "check.sh", "other"]);
    two_branches(&s, json!([a, b]));
    s.write(|db| {
        cortex_core::lifecycle::event_tx(
            db,
            "t",
            "VERIFICATION_REPAIR_ASSIGNED",
            json!({"revision":1,"verification_event":0,"attempt":1,"fixes":["_fix_0_work"],
                "commands":[b],"rerun_first":[b]}),
        )?;
        Ok(())
    })
    .unwrap();
    reconcile(&h, &o).await;
    if sandbox_ran(&s) {
        let first: Value = s
            .read(|db| {
                let raw: String = db.query_row(
                    "SELECT payload_json FROM runtime_events WHERE task_id='t' AND type='NATIVE_COMMAND_STARTED' AND json_extract(payload_json,'$.verificationIndex') IS NOT NULL ORDER BY id LIMIT 1",
                    [], |r| r.get(0))?;
                Ok(serde_json::from_str(&raw)?)
            })
            .unwrap();
        assert_eq!(first["argv"], b, "{first}");
        let passed = latest(&s, "VERIFICATION_PASSED");
        assert_eq!(passed["checks"][0]["argv"], a, "{passed}");
        assert_eq!(passed["checks"][1]["argv"], b, "{passed}");
        assert_eq!(count(&s, "VERIFICATION_FAILED"), 0);
    }
    close(h).await;
}

/// A command that already had its targeted repairs goes to the coordinator with the
/// failure history: no further fix node.
#[tokio::test]
async fn a_repeat_failure_past_the_repair_limit_goes_to_the_coordinator() {
    let p = Project::new("limit");
    let (h, o, s) = verifying(&p, "owned").await;
    let owned = json!(["/bin/sh", "check.sh", "owned"]);
    two_branches(&s, json!([owned]));
    s.write(|db| {
        for attempt in 1..=2 {
            cortex_core::lifecycle::event_tx(
                db,
                "t",
                "VERIFICATION_REPAIR_ASSIGNED",
                json!({"revision":0,"verification_event":attempt,"attempt":attempt,
                    "fixes":["_fix_0_work"],"commands":[owned],"rerun_first":[owned]}),
            )?;
        }
        Ok(())
    })
    .unwrap();
    let _ = h.advance("t".into(), o.clone()).await;
    if sandbox_ran(&s) {
        assert_eq!(count(&s, "VERIFICATION_FAILED"), 1);
        assert_eq!(count(&s, "VERIFICATION_REPAIR_ASSIGNED"), 2);
        let limit = latest(&s, "VERIFICATION_REPAIR_LIMIT_REACHED");
        assert_eq!(limit["commands"], json!([owned]), "{limit}");
        assert_eq!(limit["repairs"].as_array().unwrap().len(), 2);
        assert!(nodes(&s).iter().all(|(id, _)| !id.starts_with("_fix_")));
        assert_eq!(state(&s), "PLANNING");
        let context = s
            .read(|db| cortex_core::recovery_context::snapshot(db, "t"))
            .unwrap();
        let history = &context["verification_failure"]["targeted_repairs"];
        assert!(
            history
                .as_array()
                .unwrap()
                .iter()
                .any(|h| h["type"] == "VERIFICATION_REPAIR_LIMIT_REACHED"),
            "{history}"
        );
    }
    close(h).await;
}

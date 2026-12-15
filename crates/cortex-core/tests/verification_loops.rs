//! Verification, review coverage and completion gates never loop and never stop on
//! the environment: shapes copied from owner stores (2026-11-17..21).
mod support;
use cortex_core::{
    lifecycle::{self, completion::*, reconciliation::*, TaskMachine},
    ownership::OwnerEpoch,
    ports::CommandObservation,
    Store,
};
use serde_json::{json, Value};
use support::*;

fn setup() -> (Project, Store, OwnerEpoch, EvidenceSnapshot) {
    let p = Project::new();
    let s = p.open();
    let o = TaskMachine::new(&s).create("t", "goal", "owner").unwrap();
    let e = EvidenceSnapshot {
        project_digest: Some("a".repeat(64)),
        ignored_digest: Some("1".repeat(64)),
        ..Default::default()
    };
    s.write(|db|{
        db.execute("UPDATE runtime_tasks SET state='PLAN_READY',revision=1,plan_json=? WHERE task_id='t'",
            [json!({"verification":[["cargo","test"]],"tasks":[]}).to_string()])?;
        execution_baseline_tx(db,"t",&e)?;
        db.execute("INSERT INTO runtime_nodes VALUES ('t',1,'work','worker-backend-dev','Work','[]','[\"src\"]','execution','completed','a',?)",
            [json!({"report_ref":"r","report_digest":"f".repeat(64),"checks":[]}).to_string()])?;
        db.execute("INSERT INTO reports VALUES ('r','t','report','r.md','now')",[])?;
        add_review_tx(db,"t",&e)?;
        Ok(())
    }).unwrap();
    (p, s, o, e)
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
fn events(s: &Store, kind: &str) -> Vec<Value> {
    s.read(|db| {
        let rows = db
            .prepare(
                "SELECT payload_json FROM runtime_events WHERE task_id='t' AND type=? ORDER BY id",
            )?
            .query_map([kind], |r| r.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows
            .into_iter()
            .map(|r| serde_json::from_str(&r).unwrap())
            .collect())
    })
    .unwrap()
}
fn verify(s: &Store, o: &OwnerEpoch, e: &EvidenceSnapshot, key: &str, code: i32) {
    s.write(|db| {
        retain_check_tx(
            db,
            "t",
            o,
            key,
            &["cargo".into(), "test".into()],
            &CommandObservation {
                complete: true,
                exit_code: Some(code),
                receipt_ref: key.into(),
            },
            e,
        )?;
        record_verification_tx(db, "t", &[key.into()], e)?;
        Ok(())
    })
    .unwrap();
}
/// Back to VERIFYING after a failure, as an accepted repair or a resumed rung does.
fn reverify(s: &Store, resumed: bool) {
    s.write(|db| {
        // The owner steers between cycles; the no-progress guard (tests/no_progress.rs)
        // then sees a changed situation and these tests follow the ladder and failure keys.
        lifecycle::event_tx(db, "t", "USER_STEERING", json!({"text":"next cycle"}))?;
        if resumed {
            lifecycle::event_tx(db, "t", "AUTOMATIC_RESUMED", json!({}))?;
        }
        lifecycle::event_tx(
            db,
            "t",
            "VERIFICATION_REVISED",
            json!({"verification":[["cargo","test"]]}),
        )?;
        db.execute(
            "UPDATE runtime_tasks SET state='VERIFYING' WHERE task_id='t'",
            [],
        )?;
        Ok(())
    })
    .unwrap();
}

/// Verifier receipts whose outcome is the verifier's environment, not the work, from
/// real stores: output that never reached its end (cortex t_5715 293620), a bare
/// `cargo` the verifier did not find (cortex t_e308 274436), a disk quota (cortex
/// 284992), a process killed from outside before the deadline (Business 27036), and
/// a loopback service the verifier sandbox could not reach while the worker's
/// identical run passed on the same digest (Business 25327 against 25315).
#[test]
fn environmental_verifier_outcomes_are_classified_and_real_failures_stay_failures() {
    let unavailable = json!({"changed_paths":[],"complete":false,"exit_code":0,"failure":"command_output_unavailable",
        "output_truncated":true,"stderr":"","stdout":""});
    assert_eq!(
        verifier_environment(&unavailable, false),
        Some("output_unavailable")
    );
    let missing = json!({"complete":true,"exit_code":127,"failure":null,"stderr":"timeout: failed to run command 'cargo': No such file or directory\n","stdout":""});
    assert_eq!(
        verifier_environment(&missing, false),
        Some("program_not_found")
    );
    let denied = json!({"complete":true,"exit_code":126,"failure":null,"stderr":"","stdout":""});
    assert_eq!(verifier_environment(&denied, false), Some("not_executable"));
    let quota = json!({"complete":true,"exit_code":101,"failure":null,"stdout":"",
        "stderr":"error: failed to write /home/u/p/target/debug/deps/x.rmeta: Disk quota exceeded (os error 122)\n"});
    assert_eq!(verifier_environment(&quota, false), Some("disk_quota"));
    let full = json!({"complete":true,"exit_code":1,"failure":null,"stdout":"","stderr":"write error: No space left on device\n"});
    assert_eq!(verifier_environment(&full, false), Some("disk_full"));
    let killed = json!({"complete":false,"exit_code":null,"output_truncated":false,"stdout":"Running 246 tests using 1 worker\n","stderr":""});
    assert_eq!(verifier_environment(&killed, false), Some("incomplete"));
    // The kernel stopped it inside its own memory budget (the runtime's budgeted
    // slice): the host ran out, so it is rerun and then waited on, never replanned,
    // whether the shell reported a signal or a plain 137.
    for oom in [
        json!({"complete":false,"exit_code":null,"failure":"command_out_of_memory"}),
        json!({"complete":false,"exit_code":137,"failure":"command_out_of_memory"}),
    ] {
        assert_eq!(verifier_environment(&oom, false), Some("out_of_memory"));
    }
    // A userspace memory-pressure kill (`systemd-oomd`) is not attributed: its decision
    // names a cgroup, not the member that died, so a SIGKILL without the kernel's OOM
    // counter stays an ordinary signal with no killer on the receipt. A deadline is a real
    // outcome too.
    let signalled =
        json!({"complete":false,"exit_code":null,"failure":"command_signalled","signal":9});
    assert_eq!(verifier_environment(&signalled, false), None);
    let deadline = json!({"complete":false,"exit_code":null,"failure":"command_timeout"});
    assert_eq!(verifier_environment(&deadline, false), None);
    let refused = json!({"complete":true,"exit_code":1,"output_truncated":false,"stderr":" Image bsd-test-db Built \n",
        "stdout":"not ok 1 - real Nest boundary\n  error: 'connect ECONNREFUSED 127.0.0.1:32770'\n  code: 'ECONNREFUSED'\n"});
    // Without a worker's identical pass on the same bytes this is a real failure.
    assert_eq!(verifier_environment(&refused, false), None);
    assert_eq!(
        verifier_environment(&refused, true),
        Some("network_refused")
    );
    let differs =
        json!({"complete":true,"exit_code":1,"failure":null,"stdout":"1 failed","stderr":""});
    assert_eq!(verifier_environment(&differs, true), None);
    assert_eq!(verifier_environment(&differs, false), None);
    let emit_denied = "error TS5033: Could not write file '/project/dist/index.js': EACCES: permission denied, open '/project/dist/index.js'.";
    let output_denied = json!({"complete":true,"exit_code":2,"failure":null,
        "stdout":format!("{emit_denied}\nerror: command exited with code 2\n")});
    assert_eq!(
        verifier_environment(&output_denied, false),
        Some("verification_output_write_denied")
    );
    assert_eq!(
        verifier_output_write_diagnostic(&output_denied),
        Some(emit_denied)
    );
    // Real outcomes: a pass, a nonzero exit with complete output, output past the
    // retained limit, the verifier's own deadline, a signal and an owner stop.
    for real in [
        json!({"complete":true,"exit_code":0,"failure":null}),
        json!({"complete":true,"exit_code":1,"failure":null,"stdout":"assertion failed","stderr":""}),
        json!({"complete":true,"exit_code":2,"failure":null,"stdout":"error TS2322: Type 'string' is not assignable to type 'number'."}),
        json!({"complete":true,"exit_code":2,"failure":null,"stdout":format!("{emit_denied}\nerror TS2322: Type 'string' is not assignable to type 'number'.")}),
        json!({"complete":true,"exit_code":2,"failure":null,"output_truncated":true,"stdout":emit_denied}),
        json!({"complete":true,"exit_code":2,"failure":null,"stdout":"error TS5033: Could not write file '/project/dist/index.js': path not found."}),
        json!({"complete":false,"exit_code":0,"failure":"command_output_limit","output_truncated":true}),
        json!({"complete":false,"exit_code":null,"failure":"command_timeout"}),
        json!({"complete":false,"exit_code":null,"failure":"command_signalled"}),
        json!({"complete":false,"exit_code":null,"failure":"owner_stopped"}),
    ] {
        assert_eq!(verifier_environment(&real, false), None, "{real}");
    }
}

/// Business t_e2e854: the worker's `bash scripts/test-integration.sh` passed on
/// digest 0146c0… (25315) and the verifier's identical run failed on the same
/// digest (25327). Only the same argv on the same bytes counts.
#[test]
fn a_worker_pass_of_the_same_command_on_the_same_bytes_is_found() {
    let (_p, s, _o, _e) = setup();
    let digest = "0146c0241c133292c7a467555cb3f0f9b5b27424b4132c58c1b721cf4883c8b3";
    s.write(|db| {
        db.execute("INSERT INTO runtime_requests VALUES ('t','w1','ch_5adab0d0b820','command_run','x',?)",
            [json!({"access_mode":"auto","argv":["bash","scripts/test-integration.sh"],"byte_count":31758,"complete":true,
                "exit_code":0,"failure":null,"large_output_id":"lo_d78913fb56cb","output_truncated":false,"profile":"read_only",
                "revision_digest":digest,"settled":true,"signal":null,"tool_call_ref":"native-command:950448a4facea5e3884251fe"}).to_string()])?;
        db.execute("INSERT INTO runtime_requests VALUES ('t','w2','ch_5adab0d0b820','outside_command','y',?)",
            [json!({"reply":{"structuredContent":{"argv":["npm","test"],"complete":true,"exit_code":0,"failure":null,
                "revision_digest":digest}}}).to_string()])?;
        Ok(())
    })
    .unwrap();
    s.read(|db| {
        let argv = ["bash".to_owned(), "scripts/test-integration.sh".to_owned()];
        assert!(worker_passed_tx(
            db,
            "t",
            &argv,
            &[digest],
            &serde_json::Value::Null
        )?);
        assert!(worker_passed_tx(
            db,
            "t",
            &argv,
            &["", digest],
            &serde_json::Value::Null
        )?);
        assert!(!worker_passed_tx(
            db,
            "t",
            &argv,
            &[&"b".repeat(64)],
            &serde_json::Value::Null
        )?);
        assert!(!worker_passed_tx(
            db,
            "t",
            &["bash".to_owned()],
            &[digest],
            &serde_json::Value::Null
        )?);
        assert!(worker_passed_tx(
            db,
            "t",
            &["npm".to_owned(), "test".to_owned()],
            &[digest],
            &serde_json::Value::Null
        )?);
        Ok(())
    })
    .unwrap();
}

/// cortex t_5715 288531-288538: a restart during `scripts/cortex-xtask.sh test-fast`
/// left the run's intent without a finish record, every later verification of the
/// revision was refused `native_verification_outcome_unknown`, and the task took a
/// ladder rung. The interrupted run is settled as unknown and verification reruns.
#[test]
fn an_interrupted_verification_is_settled_unknown_and_rerun_by_the_runtime() {
    let (_p, s, _o, _e) = setup();
    s.write(|db| {
        db.execute("UPDATE runtime_tasks SET state='VERIFYING',revision=16 WHERE task_id='t'", [])?;
        lifecycle::request_tx(db, "t", "native-verifier", "verify-old", "native_verification_intent",
            &json!({"revision":16,"digest":"d","binding_digest":"d","commands":[["cargo","test"]]}),
            || Ok(json!({"revision":16,"digest":"d","binding_digest":"d"})))?;
        // A finished run and one of an older revision are left alone.
        lifecycle::request_tx(db, "t", "native-verifier", "verify-done", "native_verification_intent",
            &json!({"revision":16,"x":1}), || Ok(json!({"revision":16})))?;
        lifecycle::request_tx(db, "t", "native-verifier-finish", "verify-done", "native_verification_finished",
            &json!({"keys":[]}), || Ok(json!({"settled":true})))?;
        lifecycle::request_tx(db, "t", "native-verifier", "verify-r15", "native_verification_intent",
            &json!({"revision":15}), || Ok(json!({"revision":15})))?;
        assert_eq!(settle_interrupted_verification_tx(db, "t")?, 1);
        assert_eq!(settle_interrupted_verification_tx(db, "t")?, 0);
        let finish: String = db.query_row(
            "SELECT result_json FROM runtime_requests WHERE task_id='t' AND actor='native-verifier-finish' AND request_key='verify-old'",
            [], |r| r.get(0))?;
        let finish: Value = serde_json::from_str(&finish)?;
        assert_eq!(finish["outcome"], "unknown");
        assert_eq!(finish["settled_by"], "runtime_reverify");
        Ok(())
    })
    .unwrap();
    let reruns = events(&s, "VERIFICATION_RERUN");
    assert_eq!(reruns.len(), 1);
    assert_eq!(reruns[0]["reason"], "outcome_unknown");
    assert_eq!(reruns[0]["revision"], 16);
    assert_eq!(reruns[0]["argv"], json!([["cargo", "test"]]));
    assert_eq!(state(&s), "VERIFYING");
    assert!(events(&s, "VERIFICATION_FAILED").is_empty());
}

/// cortex t_5715 293620-293623: a passing command's output never reached its end,
/// the verification became an unknown outcome and the next continuation called the
/// senior consultant. An environmental failure that survives the runtime's rerun is
/// the runtime's own wait, rechecked after 1, 2, 5 and 10 minutes: no replan, no rung,
/// no passed record. Past the 10-minute recheck the bounded consultation runs, and the
/// runtime then pauses the task itself with a report naming the command and the reason
/// in plain words (no owner question).
#[test]
fn repeated_identical_verifier_write_denial_routes_input_without_a_third_run() {
    let (_p, store, _owner, _evidence) = setup();
    let argv = json!(["npm", "run", "build"]);
    let reason = "verification_output_write_denied";
    let wait = store
        .write(|db| {
            db.execute(
                "UPDATE runtime_tasks SET state='VERIFYING' WHERE task_id='t'",
                [],
            )?;
            record_verification_wait_tx(
                db,
                "t",
                &argv,
                reason,
                &json!(["first-denial", "rerun-denial"]),
                100.0,
                VerificationRetryEvidence {
                    deterministic: Some(DeterministicVerificationFailure {
                        identity: "unchanged-checkout-and-diagnostic",
                        repeated_in_run: true,
                    }),
                    remaining_commands: &[vec!["npm".into(), "test".into()]],
                },
            )
        })
        .unwrap();
    assert_eq!(wait["attempt"], 1);
    assert_eq!(wait["remaining_commands"], json!([["npm", "test"]]));
    assert!(wait["retry_not_before"].is_null());
    assert_eq!(wait["technical_consultation"], true);
    assert_eq!(state(&store), "RECOVERING");
    assert!(events(&store, "USER_QUESTION_REQUESTED").is_empty());
    assert!(events(&store, "VERIFICATION_PASSED").is_empty());
    store
        .write(|db| {
            coordinator_asks_for_recovery(db, "t")?;
            Ok(())
        })
        .unwrap();
    // The delivery request retains the failure without a generic retry question.
    assert!(events(&store, "USER_QUESTION_REQUESTED").is_empty());
    assert_eq!(events(&store, "OWNER_ROUTING_QUESTION_REQUESTED").len(), 1);
    assert_eq!(state(&store), "WAITING_USER");
}

#[test]
fn changed_verifier_write_denial_preserves_backoff_until_the_same_failure_repeats() {
    let (_p, store, _owner, _evidence) = setup();
    let argv = json!(["npm", "run", "build"]);
    let reason = "verification_output_write_denied";
    store
        .write(|db| {
            db.execute(
                "UPDATE runtime_tasks SET state='VERIFYING' WHERE task_id='t'",
                [],
            )?;
            for (index, identity, delay) in [(0, "initial", 60), (1, "changed", 120)] {
                let wait = record_verification_wait_tx(
                    db,
                    "t",
                    &argv,
                    reason,
                    &json!([format!("receipt-{index}")]),
                    0.0,
                    VerificationRetryEvidence {
                        deterministic: Some(DeterministicVerificationFailure {
                            identity,
                            repeated_in_run: false,
                        }),
                        ..Default::default()
                    },
                )?;
                assert_eq!(wait["retry_after_s"], delay);
                assert!(wait["owner_question"].is_null());
            }
            Ok(())
        })
        .unwrap();
    assert_eq!(state(&store), "VERIFYING");
    assert!(events(&store, "USER_QUESTION_REQUESTED").is_empty());
    let replay = store
        .write(|db| {
            record_verification_wait_tx(
                db,
                "t",
                &argv,
                reason,
                &json!(["receipt-1"]),
                120.0,
                VerificationRetryEvidence {
                    deterministic: Some(DeterministicVerificationFailure {
                        identity: "changed",
                        repeated_in_run: false,
                    }),
                    ..Default::default()
                },
            )
        })
        .unwrap();
    assert_eq!(replay["retry_after_s"], 300);
    assert!(replay["owner_question"].is_null());
    let wait = store
        .write(|db| {
            record_verification_wait_tx(
                db,
                "t",
                &argv,
                reason,
                &json!(["recheck"]),
                420.0,
                VerificationRetryEvidence {
                    deterministic: Some(DeterministicVerificationFailure {
                        identity: "changed",
                        repeated_in_run: false,
                    }),
                    ..Default::default()
                },
            )
        })
        .unwrap();
    assert!(wait["retry_not_before"].is_null());
    assert_eq!(wait["technical_consultation"], true);
    assert_eq!(state(&store), "RECOVERING");
    assert!(events(&store, "USER_QUESTION_REQUESTED").is_empty());
}

#[test]
fn missing_required_verification_snapshot_asks_after_one_observation() {
    let (_p, store, _owner, _evidence) = setup();
    let wait = store
        .write(|db| {
            db.execute(
                "UPDATE runtime_tasks SET state='VERIFYING' WHERE task_id='t'",
                [],
            )?;
            record_verification_wait_tx(
                db,
                "t",
                &json!(["npm", "run", "build"]),
                "verification_snapshot_unavailable",
                &json!(["snapshot-observation"]),
                0.0,
                VerificationRetryEvidence::default(),
            )
        })
        .unwrap();
    assert!(wait["retry_not_before"].is_null());
    assert_eq!(wait["technical_consultation"], true);
    assert_eq!(state(&store), "RECOVERING");
    assert!(events(&store, "USER_QUESTION_REQUESTED").is_empty());
    assert!(events(&store, "VERIFICATION_PASSED").is_empty());
}

fn exhaust_environment_waits(s: &Store) -> Value {
    let argv = json!(["scripts/cortex-xtask.sh", "test-fast", "--only", "cargo"]);
    let ru = s
        .read(|db| Ok(lifecycle::domain::task_language_tx(db, "t")? == "ru"))
        .unwrap();
    s.write(|db| {
        db.execute(
            "UPDATE runtime_tasks SET state='VERIFYING' WHERE task_id='t'",
            [],
        )?;
        assert!(verification_wait_tx(db, "t")?.is_none());
        let first = record_verification_wait_tx(
            db,
            "t",
            &argv,
            "output_unavailable",
            &json!(["native-command:cbd2ab0f", "native-command:rerun"]),
            1000.0,
            VerificationRetryEvidence::default(),
        )?;
        assert_eq!(first["attempt"], 1);
        assert_eq!(first["retry_not_before"], 1060.0);
        for (n, delay) in [(2, 120), (3, 300), (4, 600)] {
            let w = record_verification_wait_tx(
                db,
                "t",
                &argv,
                "output_unavailable",
                &json!([]),
                0.0,
                VerificationRetryEvidence::default(),
            )?;
            assert_eq!(w["attempt"], n);
            assert_eq!(w["retry_after_s"], delay);
            assert!(w["owner_question"].is_null());
        }
        assert_eq!(
            verification_wait_tx(db, "t")?.unwrap()["class"],
            "verifier_environment"
        );
        Ok(())
    })
    .unwrap();
    assert_eq!(state(s), "VERIFYING");
    assert!(events(s, "USER_QUESTION_REQUESTED").is_empty());
    // The 10-minute recheck failed the same way: one question, no more waiting.
    let asked = s
        .write(|db| {
            record_verification_wait_tx(
                db,
                "t",
                &argv,
                "output_unavailable",
                &json!([]),
                0.0,
                VerificationRetryEvidence::default(),
            )
        })
        .unwrap();
    assert_eq!(asked["attempt"], 5);
    assert!(asked["retry_not_before"].is_null());
    assert_eq!(asked["technical_consultation"], true);
    assert!(events(s, "USER_QUESTION_REQUESTED").is_empty());
    s.write(|db| {
        coordinator_asks_for_recovery(db, "t")?;
        Ok(())
    })
    .unwrap();
    assert_eq!(state(s), "WAITING_USER");
    assert!(events(s, "USER_QUESTION_REQUESTED").is_empty());
    let report = events(s, "OWNER_ROUTING_QUESTION_REQUESTED").pop().unwrap()["facts"].clone();
    let text = report["stop_text"].as_str().unwrap();
    assert!(
        text.contains("`scripts/cortex-xtask.sh test-fast --only cargo`"),
        "{text}"
    );
    if ru {
        assert!(text.contains("итоговая проверка"), "{text}");
        assert!(
            text.contains(
                "Среда выполнения автоматически повторила проверку через 1, 2, 5 и 10 минут"
            ),
            "{text}"
        );
        assert_eq!(report["language"], "ru");
    } else {
        assert!(text.contains("its output never reached its end"), "{text}");
        assert!(
            text.contains("The runtime itself ran it again after 1, 2, 5 and 10 minutes"),
            "{text}"
        );
    }
    assert!(events(s, "VERIFICATION_FAILED").is_empty());
    assert!(events(s, "VERIFICATION_PASSED").is_empty());
    assert!(s
        .read(|db| verification_wait_tx(db, "t"))
        .unwrap()
        .is_none());
    report
}
#[test]
fn russian_verification_environment_report_uses_effective_language() {
    let (_p, s, _, _) = setup();
    s.write(|db| {
        lifecycle::event_tx(
            db,
            "t",
            "NATIVE_START_ADMITTED",
            json!({"goal":"Исправить проверку"}),
        )?;
        lifecycle::event_tx(
            db,
            "t",
            "NATIVE_TASK_SETTINGS",
            json!({"settings":{"language":"auto"}}),
        )?;
        Ok(())
    })
    .unwrap();
    let report = exhaust_environment_waits(&s);
    assert_eq!(report["reason"], "verifier_environment");
    assert!(events(&s, "VERIFICATION_PASSED").is_empty());
}

/// The answer to the delivery request returns directly to a fresh coordinator planning
/// turn; no stale consultation or fabricated repair continuation is dispatched.
#[test]
fn after_the_ten_minute_recheck_owner_input_restarts_planning() {
    let (_p, s, _o, _e) = setup();
    exhaust_environment_waits(&s);
    s.write(|db| {
        support::answer_delivery_input(db, "t")?;
        assert_eq!(lifecycle::domain::task_tx(db, "t")?.0.as_str(), "PLANNING");
        assert!(lifecycle::automatic::owed(db, "t")?.is_none());
        Ok(())
    })
    .unwrap();
    assert_eq!(state(&s), "PLANNING");
    assert!(events(&s, "USER_QUESTION_REQUESTED").is_empty());
}

/// Defect 15: the same failure came back on every rung with nothing telling the
/// ladder it was the same. Every failed verification carries a normalized
/// `failure_key` (argv, exit code, normalized output tail), equal for identical
/// failures across runs and resumes and different for a different failure, which
/// the ladder's per-fingerprint rung choice uses. A rung's own direct repairs stay:
/// the first failure after a resume still returns to planning.
#[test]
fn identical_verification_failures_share_a_failure_key_across_rungs() {
    let (_p, s, o, e) = setup();
    s.write(|db| {
        db.execute(
            "UPDATE runtime_tasks SET state='VERIFYING' WHERE task_id='t'",
            [],
        )?;
        Ok(())
    })
    .unwrap();
    verify(&s, &o, &e, "f1", 1);
    assert_eq!(state(&s), "PLANNING");
    reverify(&s, false);
    verify(&s, &o, &e, "f2", 1);
    reverify(&s, true);
    verify(&s, &o, &e, "f3", 1);
    assert_eq!(
        state(&s),
        "PLANNING",
        "a resumed rung keeps its direct repairs"
    );
    reverify(&s, false);
    verify(&s, &o, &e, "f4", 2);
    let failed = events(&s, "VERIFICATION_FAILED");
    let keys: Vec<&str> = failed
        .iter()
        .map(|f| f["failure_key"].as_str().unwrap())
        .collect();
    assert_eq!(keys[0], keys[1]);
    assert_eq!(keys[0], keys[2]);
    assert_ne!(keys[0], keys[3], "another exit is another failure");
    assert_eq!(keys[0].len(), 64);
}

/// The retained output of a failed verification command, as the native verifier stores it.
fn retain_output(s: &Store, key: &str, stdout: &str) {
    s.write(|db| {
        db.execute(
            "INSERT INTO runtime_requests(task_id,actor,request_key,operation,digest,result_json) VALUES ('t','native-verifier-output',?,'native_command_output','d',?)",
            (
                format!("out-{key}"),
                json!({"tool_call_ref":key,"observation":{"stdout":stdout,"stderr":""}}).to_string(),
            ),
        )?;
        Ok(())
    })
    .unwrap();
}

/// Cortex store t_80f7351c: the same scenario failed a second time and the task went
/// back to planning for another fix. Now the second failure of one scenario (whatever its
/// process id and duration) owes a diagnosis; another test of the same command does not.
#[test]
fn a_repeated_failing_scenario_owes_a_diagnosis_and_another_test_does_not() {
    let out = |test: &str, pid: u32, secs: &str| {
        format!("test {test} ... FAILED\nthread '{test}' ({pid}) panicked at src/a.rs:1:1:\nassertion failed: worker {pid} alive\nStep 1: exit=101, {secs}s\n")
    };
    let (_p, s, o, e) = setup();
    s.write(|db| {
        db.execute(
            "UPDATE runtime_tasks SET state='VERIFYING' WHERE task_id='t'",
            [],
        )?;
        Ok(())
    })
    .unwrap();
    retain_output(
        &s,
        "g1",
        &out("native::restart_recovers", 3829438, "231.17"),
    );
    verify(&s, &o, &e, "g1", 1);
    assert!(events(&s, "VERIFICATION_DIAGNOSIS_REQUIRED").is_empty());
    reverify(&s, false);
    // Another test fails in the same command: still no diagnosis.
    retain_output(&s, "g2", &out("auto::journey_reroutes", 51, "84.5"));
    verify(&s, &o, &e, "g2", 1);
    assert!(events(&s, "VERIFICATION_DIAGNOSIS_REQUIRED").is_empty());
    reverify(&s, false);
    // The first scenario again, with another process id and duration.
    retain_output(&s, "g3", &out("native::restart_recovers", 1177, "313.69"));
    verify(&s, &o, &e, "g3", 1);
    let required = events(&s, "VERIFICATION_DIAGNOSIS_REQUIRED");
    assert_eq!(required.len(), 1);
    assert!(required[0]["scenarios"][0]
        .as_str()
        .unwrap()
        .contains("native::restart_recovers"));
    let failed = events(&s, "VERIFICATION_FAILED");
    assert_eq!(failed.len(), 3);
    assert!(failed[0]["failure_scenarios"].is_array());
    assert_eq!(state(&s), "PLANNING");
}

#[test]
fn an_unrouted_verification_requires_a_changed_input_before_another_run() {
    use lifecycle::verification_repair;
    let (_p, s, o, e) = setup();
    verifying(&s);
    let same = json!({"verification":[["cargo","test"]]});
    verify(&s, &o, &e, "first", 1);
    assert_eq!(
        s.write(|db| submit_verification_tx(db, "t", "coordinator", "unchanged", &same))
            .unwrap_err()
            .code(),
        "verification_unchanged"
    );
    s.write(|db| {
        let context = cortex_core::recovery_context::snapshot(db, "t")?;
        let route = &context["verification_failure"]["targeted_repairs"][0];
        assert_eq!(route["reason"], "no_failing_file");
        assert_eq!(route["detail"]["argv"], same["verification"][0]);
        assert_eq!(route["detail"]["receipt_ref"], "first");
        lifecycle::event_tx(db, "t", "AUTOMATIC_CAP_RENEWED", json!({}))?;
        lifecycle::event_tx(
            db,
            "t",
            "NATIVE_COMMAND_STARTED",
            json!({"ref":"native-command:x","channel_id":"ch_1","argv":["cargo","fetch"]}),
        )?;
        assert!(verification_repair::diagnosis_recheck(
            db,
            "t",
            &same["verification"],
            e.project_digest.as_deref(),
        )?
        .unwrap()["changed_input"]
            .is_null());
        let changed = "b".repeat(64);
        let recheck =
            verification_repair::diagnosis_recheck(db, "t", &same["verification"], Some(&changed))?
                .unwrap();
        assert_eq!(recheck["verification_event"], route["verification_event"]);
        assert_eq!(recheck["changed_input"]["checkout_digest"], changed);
        assert!(verification_repair::diagnosis_recheck(
            db,
            "t",
            &same["verification"],
            e.project_digest.as_deref(),
        )?
        .unwrap()["changed_input"]
            .is_null());
        lifecycle::event_tx(
            db,
            "t",
            "NATIVE_PROJECT_WRITTEN",
            json!({"path":"src/lib.rs"}),
        )?;
        Ok(())
    })
    .unwrap();
    s.write(|db| submit_verification_tx(db, "t", "coordinator", "again-3", &same))
        .unwrap();
    assert_eq!(state(&s), "VERIFYING");
}

#[test]
fn incomplete_verification_preserves_the_receipt_and_blocks_unchanged_rerun() {
    let (_p, s, o, e) = setup();
    verifying(&s);
    s.write(|db| {
        retain_check_tx(
            db,
            "t",
            &o,
            "incomplete",
            &["cargo".into(), "test".into()],
            &CommandObservation {
                complete: false,
                exit_code: None,
                receipt_ref: "incomplete".into(),
            },
            &e,
        )?;
        assert!(!record_verification_tx(
            db,
            "t",
            &["incomplete".into()],
            &e
        )?);
        let context = cortex_core::recovery_context::snapshot(db, "t")?;
        let route = &context["verification_failure"]["targeted_repairs"][0];
        assert_eq!(route["reason"], "incomplete_check");
        assert_eq!(
            route["detail"]["observations"][0]["receipt_ref"],
            "incomplete"
        );
        assert_eq!(route["detail"]["observations"][0]["complete"], false);
        Ok(())
    })
    .unwrap();
    assert!(events(&s, "VERIFICATION_PASSED").is_empty());
    assert_eq!(
        s.write(|db| submit_verification_tx(
            db,
            "t",
            "coordinator",
            "again",
            &json!({"verification":[["cargo","test"]]})
        ))
        .unwrap_err()
        .code(),
        "verification_unchanged",
    );
}

#[test]
fn unowned_verification_failure_is_assigned_from_the_retained_original_failure() {
    assign_diagnosis("unassigned/a.rs", "unowned_files", "debugging");
}

#[test]
fn an_owned_failure_can_be_assigned_to_qa_by_the_coordinator() {
    assign_diagnosis("src/a.rs", "coordinator_diagnosis", "testing");
}

fn assign_diagnosis(file: &str, reason: &str, competency: &str) {
    use cortex_core::{
        channels::{self, Principal},
        scheduler::{claim_ready_tx, policy::NativePolicy},
    };

    let (_p, s, o, e) = setup();
    s.write(|db| {
        db.execute(
            "UPDATE runtime_tasks SET plan_json=json_set(plan_json,'$.tasks',json(?)) WHERE task_id='t'",
            [json!([{"id":"work"}]).to_string()],
        )?;
        Ok(())
    }).unwrap();
    verifying(&s);
    retain_output(&s, "failed-check", &BROKEN_OUTPUT.replace("src/a.rs", file));
    verify(&s, &o, &e, "failed-check", 1);
    let original = events(&s, "VERIFICATION_FAILED");
    assert!(events(&s, "VERIFICATION_REPAIR_ASSIGNED").is_empty());
    assert_eq!(state(&s), "PLANNING");
    s.write(|db| {
        let context = cortex_core::recovery_context::snapshot(db, "t")?;
        let route = &context["verification_failure"]["targeted_repairs"][0];
        assert_eq!(route["reason"], reason);
        assert_eq!(route["verification_event"], context["verification_failure"]["event"]);
        assert_eq!(route["detail"]["files"], json!([file]));
        assert_eq!(route["detail"]["receipt_ref"], "failed-check");
        assert!(route["instruction"].is_string());
        let recheck = lifecycle::verification_repair::diagnosis_recheck(
            db, "t", &json!([route["detail"]["argv"]]), e.project_digest.as_deref(),
        )?.expect("the same command is bound to the failure");
        assert!(recheck["changed_input"].is_null());
        let coordinator = channels::issue_tx(db, "t", &o, Principal::Coordinator)?;
        let plan = with_goal(&json!({
            "tasks":[{
                "id":"diagnose","role":"general",
                "objective":format!("Diagnose the failure retained in verification event {} and repair its cause.",route["verification_event"]),
                "dependencies":[],"scope":route["detail"]["files"],"competencies":[competency]
            }],
            "verification":[route["detail"]["argv"]]
        }));
        let accepted = lifecycle::plan::accept_tx(db, "t", &coordinator.channel_id, "diagnose", &plan)?;
        assert_eq!(accepted["revision"], 2);
        execution_baseline_tx(db, "t", &e)?;
        let claims = claim_ready_tx(db, "t", &o, "native-host", &NativePolicy::default())?;
        assert_eq!(claims.len(), 1);
        assert_eq!(lifecycle::plan::assignment_competencies(db, "t", &claims[0])?, [competency]);
        let assignment: (String, String, String) = db.query_row(
            "SELECT node_id,role,scope_json FROM runtime_nodes
             WHERE task_id='t' AND revision=2 AND status='running' AND assignment_ref=?",
            [&claims[0]],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?;
        assert_eq!(assignment, ("diagnose".into(), "worker-general".into(), route["detail"]["files"].to_string()));
        Ok(())
    })
    .unwrap();
    assert_eq!(state(&s), "EXECUTING");
    assert_eq!(events(&s, "VERIFICATION_FAILED"), original);
    assert!(events(&s, "VERIFICATION_PASSED").is_empty());
}

/// Owner store t_68e007df: a gate that cannot pass until someone outside acts failed
/// three times on one checkout digest and every failure replanned. The second identical
/// failure stops replanning and requests a changed strategy from the coordinator.
#[test]
fn the_same_failure_on_an_unchanged_project_stops_replanning_at_the_second_failure() {
    let (_p, s, o, e) = setup();
    s.write(|db| {
        db.execute(
            "UPDATE runtime_tasks SET state='VERIFYING' WHERE task_id='t'",
            [],
        )?;
        Ok(())
    })
    .unwrap();
    verify(&s, &o, &e, "f1", 1);
    assert_eq!(state(&s), "PLANNING");
    assert!(events(&s, "VERIFICATION_NO_PROGRESS").is_empty());
    s.write(|db| {
        lifecycle::event_tx(
            db,
            "t",
            "VERIFICATION_REVISED",
            json!({"verification":[["cargo","test"]]}),
        )?;
        db.execute(
            "UPDATE runtime_tasks SET state='VERIFYING' WHERE task_id='t'",
            [],
        )?;
        Ok(())
    })
    .unwrap();
    verify(&s, &o, &e, "f2", 1);
    let stopped = events(&s, "VERIFICATION_NO_PROGRESS");
    assert_eq!(stopped.len(), 1);
    assert_eq!(stopped[0]["rule"], "same_state");
    assert_eq!(stopped[0]["commands"], json!(["cargo test"]));
    assert_eq!(stopped[0]["digest"], "a".repeat(64));
    assert_eq!(state(&s), "RECOVERING");
    assert!(events(&s, "OWNER_ROUTING_QUESTION_REQUESTED").is_empty());
    let pending = events(&s, "AUTOMATIC_CONTINUATION");
    assert_eq!(pending[0]["strategy_owner"], "coordinator");
    assert_eq!(pending[0]["no_progress"], stopped[0]);
    assert!(events(&s, "USER_QUESTION_REQUESTED").is_empty());
}

fn packet(path_sha: &[(&str, &str)], content: Option<&str>) -> Value {
    let files: Vec<Value> = path_sha
        .iter()
        .map(|(path, sha)| {
            let mut f =
                json!({"path":path,"change":"modified","current_sha256":sha,"required":true});
            if let Some(kind) = content {
                f["review_content"] = json!(kind);
            }
            f
        })
        .collect();
    json!({"changed_files":{"complete":true,"attribution_complete":true,"files":files,"total":files.len()},
        "read_scope_covers_change":true,"outside_read_scope":[]})
}
fn review(s: &Store, assignment: &str, packet: Value) {
    s.write(|db| {
        lifecycle::event_tx(db, "t", "REVIEW_PACKET",
            json!({"assignment_ref":assignment,"node":"_review_1","packet":packet,"binding":{"kind":"checkout"}}))?;
        Ok(())
    })
    .unwrap();
}
fn refuse_coverage(s: &Store, assignment: &str, paths: &[&str]) {
    let missing: Vec<String> = paths
        .iter()
        .map(|p| format!("{p} (current complete read is missing or stale)"))
        .collect();
    s.write(|db| {
        lifecycle::event_tx(
            db,
            "t",
            "WORKER_RESULT_REFUSED",
            json!({"assignment_ref":assignment,"attempt":"xa_1","channel_id":"ch_1",
                "code":"review_file_coverage_required","missing":missing}),
        )?;
        Ok(())
    })
    .unwrap();
}
fn missing(s: &Store, assignment: &str) -> Vec<String> {
    s.read(|db| review_coverage_missing_tx(db, "t", assignment, &json!({"verdict":"APPROVE"})))
        .unwrap()
        .iter()
        .map(|m| m["path"].as_str().unwrap().to_owned())
        .collect()
}

#[test]
fn coverage_refusals_follow_the_bytes_in_force_when_refused() {
    let (_p, s, _o, _e) = setup();
    let fixed = "1".repeat(64);
    let bind = |version: &str| {
        review(
            &s,
            "ar",
            packet(&[("fixed.rs", &fixed), ("schema.rs", version)], None),
        );
    };
    let outstanding = || {
        s.read(|db| outstanding_tx(db, "t", "ar", "review", &json!({"verdict":"APPROVE"})))
            .unwrap()
    };
    let old = "2".repeat(64);
    bind(&old);
    for _ in 0..2 {
        refuse_coverage(&s, "ar", &["fixed.rs", "schema.rs"]);
    }
    bind(&old);
    assert!(outstanding().is_none(), "same bytes retain both refusals");
    bind(&"3".repeat(64));
    assert_eq!(missing(&s, "ar"), ["schema.rs"]);
    let (code, items) = outstanding().expect("finish the new bytes in this review");
    assert_eq!(code, "review_file_coverage_required");
    assert_eq!(items.len(), 1);
    assert!(items[0].starts_with("schema.rs ("));
    let limits = s
        .read(|db| review_change_set_limits_tx(db, "t", "ar"))
        .unwrap();
    assert_eq!(limits[0]["paths"], json!(["fixed.rs"]));
    // Churn cannot keep the assignment alive indefinitely. Exhaustion discloses
    // every remaining gap, which makes the verdict INCOMPLETE.
    refuse_coverage(&s, "ar", &["schema.rs"]);
    bind(&"4".repeat(64));
    assert!(outstanding().is_some());
    refuse_coverage(&s, "ar", &["schema.rs"]);
    bind(&"5".repeat(64));
    assert!(outstanding().is_none());
    let limits = s
        .read(|db| review_change_set_limits_tx(db, "t", "ar"))
        .unwrap();
    assert_eq!(limits[0]["required_files"], 2);
}

/// AI-Frontier t_5f6443 327676-328670: three review assignments across revisions
/// (`_review_1`, `_review_2`, `_review_1` of a later plan) were each refused twice
/// for the same 32 files, because the refusal cap counted per assignment. The count
/// is per review lineage and file bytes: settled bytes are never required again and
/// are disclosed as unread; changed bytes must be read.
#[test]
fn coverage_refusals_count_per_review_lineage_and_file_bytes() {
    let (_p, s, _o, _e) = setup();
    let files = [
        (
            ".playwright-mcp/page-2026-11-21T20-35-54-419Z.yml",
            "1".repeat(64),
        ),
        ("apps/web/app/[locale]/my-feed/page.tsx", "2".repeat(64)),
        ("apps/web/components/account/parts.tsx", "3".repeat(64)),
    ];
    let first: Vec<(&str, &str)> = files.iter().map(|(p, h)| (*p, h.as_str())).collect();
    let paths: Vec<&str> = files.iter().map(|(p, _)| *p).collect();
    review(&s, "72500a28", packet(&first, None));
    assert_eq!(missing(&s, "72500a28"), paths);
    refuse_coverage(&s, "72500a28", &paths);
    assert_eq!(
        missing(&s, "72500a28"),
        paths,
        "one refusal is a chance to read"
    );
    refuse_coverage(&s, "72500a28", &paths[..2]);
    // A reassignment in a later revision: parts.tsx changed bytes, the others did not.
    let changed = "4".repeat(64);
    let second = vec![first[0], first[1], (paths[2], changed.as_str())];
    review(&s, "4d20456a", packet(&second, None));
    assert_eq!(missing(&s, "4d20456a"), vec![paths[2]]);
    let limits = s
        .read(|db| review_change_set_limits_tx(db, "t", "4d20456a"))
        .unwrap();
    let unread = limits
        .iter()
        .find(|l| l["name"] == "Changed files the reviewer did not read")
        .unwrap();
    assert_eq!(unread["outcome"], "unverified");
    assert_eq!(unread["paths"], json!([paths[0], paths[1]]));
    // A file an approval already disclosed as unread is never required again for
    // the same bytes, even without two refusals.
    s.write(|db| {
        lifecycle::event_tx(db, "t", "REVIEW_CHANGE_SET_LIMITED",
            json!({"assignment_ref":"4d20456a","limits":[{"name":"Changed files the reviewer did not read",
                "outcome":"unverified","paths":[paths[2]],"source":"runtime"}]}))?;
        Ok(())
    })
    .unwrap();
    review(&s, "c5caccb4", packet(&second, None));
    assert!(missing(&s, "c5caccb4").is_empty());
    // A reopen starts over.
    s.write(|db| {
        lifecycle::event_tx(db, "t", "TASK_REOPENED", json!({}))?;
        Ok(())
    })
    .unwrap();
    review(&s, "after", packet(&second, None));
    assert_eq!(missing(&s, "after").len(), 3);
}

/// Large generated data (a ~66 KiB Playwright page snapshot, about twenty pages) is
/// `bulk`: never a missing read, disclosed as not reviewed in full. An SVG stays an
/// image and keeps its own limit.
#[test]
fn bulk_and_image_files_are_disclosed_limits_not_required_reads() {
    let (_p, s, _o, _e) = setup();
    let bulk = [(
        ".playwright-mcp/page-2026-11-21T21-33-26-671Z.yml",
        "5".repeat(64),
    )];
    let bulk: Vec<(&str, &str)> = bulk.iter().map(|(p, h)| (*p, h.as_str())).collect();
    review(&s, "bulk", packet(&bulk, Some("bulk")));
    assert!(missing(&s, "bulk").is_empty());
    let limits = s
        .read(|db| review_change_set_limits_tx(db, "t", "bulk"))
        .unwrap();
    assert_eq!(limits.len(), 1, "{limits:?}");
    assert_eq!(
        limits[0]["name"],
        "Changed files too large to require a complete read"
    );
    assert_eq!(limits[0]["paths"], json!([bulk[0].0]));
    let image = [("assets/part.svg", "6".repeat(64))];
    let image: Vec<(&str, &str)> = image.iter().map(|(p, h)| (*p, h.as_str())).collect();
    review(&s, "image", packet(&image, Some("image")));
    assert!(missing(&s, "image").is_empty());
    let limits = s
        .read(|db| review_change_set_limits_tx(db, "t", "image"))
        .unwrap();
    assert_eq!(limits[0]["name"], "Changed files without reviewable text");
}

/// AI-Frontier t_5f6443 327700-328740 with task_events 205126: an owner message the
/// former runtime stored on 2026-10-05 was never consumed, so three passed
/// verifications each ended in `completion_pending_input` and a ladder rung. A
/// message a later coordinator turn carried in its capsule is delivered; one no
/// coordinator has seen yet still holds completion and is named.
#[test]
fn a_former_runtime_message_a_coordinator_already_carried_no_longer_holds_completion() {
    let (_p, s, o, mut e) = setup();
    e.artifacts.insert("r".into(), "f".repeat(64));
    s.write(|db| {
        db.execute("INSERT INTO task_events(task_id,event_type,dedup_key,payload_json,origin,created_at,consumed_by,superseded)
            VALUES ('t','user_message','legacy-1',?,'user','2026-10-05T00:35:29.755800+00:00',NULL,0)",
            [json!({"content":"No left borders anywhere in the project.","session_id":"acps_9c816c4181d7"}).to_string()])?;
        db.execute("UPDATE runtime_tasks SET state='VERIFYING' WHERE task_id='t'", [])?;
        Ok(())
    })
    .unwrap();
    s.write(|db| {
        let items = pending_input_tx(db, "t")?;
        assert_eq!(items.len(), 1);
        assert_eq!(items[0]["kind"], "undelivered_message");
        assert_eq!(items[0]["recorded_at"], "2026-10-05T00:35:29.755800+00:00");
        // No coordinator turn carried it yet.
        assert_eq!(settle_delivered_legacy_input_tx(db, "t")?, 0);
        Ok(())
    })
    .unwrap();
    verify(&s, &o, &e, "pass", 0);
    s.write(|db| {
        submit_synthesis_tx(
            db,
            "t",
            &json!({"outcomes":[{"id":"goal","status":"done","evidence":"r"}],"text":"Done"}),
        )
    })
    .unwrap();
    // The synthesis was a coordinator turn after the message: delivered.
    s.write(|db| complete_tx(db, "t", &e)).unwrap();
    assert_eq!(state(&s), "COMPLETED");
    let consumed: Option<String> = s
        .read(|db| {
            Ok(db.query_row(
                "SELECT consumed_by FROM task_events WHERE dedup_key='legacy-1'",
                [],
                |r| r.get(0),
            )?)
        })
        .unwrap();
    assert_eq!(consumed.as_deref(), Some("runtime:recovery_capsule"));
}
#[test]
fn a_former_runtime_message_newer_than_every_coordinator_turn_is_named() {
    let (_p, s, o, mut e) = setup();
    e.artifacts.insert("r".into(), "f".repeat(64));
    s.write(|db| {
        db.execute(
            "UPDATE runtime_tasks SET state='VERIFYING' WHERE task_id='t'",
            [],
        )?;
        Ok(())
    })
    .unwrap();
    verify(&s, &o, &e, "pass", 0);
    s.write(|db| {
        submit_synthesis_tx(
            db,
            "t",
            &json!({"outcomes":[{"id":"goal","status":"done","evidence":"r"}],"text":"Done"}),
        )
    })
    .unwrap();
    s.write(|db| {
        db.execute("INSERT INTO task_events(task_id,event_type,dedup_key,payload_json,origin,created_at,consumed_by,superseded)
            VALUES ('t','user_message','late',?,'user','2999-01-01T00:00:00.000000+00:00',NULL,0)",
            [json!({"content":"One more thing."}).to_string()])?;
        Ok(())
    })
    .unwrap();
    assert_eq!(
        s.write(|db| complete_tx(db, "t", &e)).unwrap_err().code(),
        "completion_pending_input"
    );
    let items = s.write(|db| pending_input_tx(db, "t")).unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["source"], "task_events");
}

#[test]
fn a_launcher_names_the_program_it_runs() {
    let argv = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    assert_eq!(
        launched_program(&argv(&["timeout", "900", "cargo", "build", "--locked"])),
        Some("cargo")
    );
    assert_eq!(
        launched_program(&argv(&["env", "-C", "e2e", "node", "cli.js"])),
        Some("node")
    );
    assert_eq!(launched_program(&argv(&["cargo", "test"])), None);
    assert_eq!(
        launched_program(&argv(&["env", "PATH=/opt/bin", "cargo"])),
        None
    );
}

/// A limit disclosed when the runtime broke a loop on a node of an earlier plan
/// revision (`LOOP_BROKEN.limits`) must still reach the final result's Not verified
/// list after a replan; a reopen starts over.
#[test]
fn a_loop_broken_limit_must_be_disclosed_by_the_final_result() {
    let (_p, s, o, e) = setup();
    s.write(|db| {
        lifecycle::event_tx(db, "t", "LOOP_BROKEN", json!({"key":"old","kind":"result_refusal","action":"disclose",
            "limits":[{"name":"Before reopen","outcome":"unverified","blocker":"x","source":"runtime"}]}))?;
        lifecycle::event_tx(db, "t", "TASK_REOPENED", json!({}))?;
        lifecycle::event_tx(db, "t", "LOOP_BROKEN", json!({"key":"k","kind":"result_refusal","action":"disclose",
            "limits":[{"name":"Coverage of generated fixtures","outcome":"unverified",
                "blocker":"The worker could not read them after repeated refusals.","source":"runtime"}]}))?;
        db.execute("UPDATE runtime_tasks SET state='VERIFYING' WHERE task_id='t'", [])?;
        Ok(())
    })
    .unwrap();
    let gaps = s.read(|db| gaps(db, "t")).unwrap();
    assert_eq!(
        gaps.values().collect::<Vec<_>>(),
        vec!["Coverage of generated fixtures"]
    );
    verify(&s, &o, &e, "pass", 0);
    assert_eq!(
        s.write(|db| submit_synthesis_tx(
            db,
            "t",
            &json!({"outcomes":[{"id":"goal","status":"done","evidence":"r"}],"text":"Done"})
        ))
        .unwrap_err()
        .code(),
        "synthesis_gaps_undisclosed"
    );
    s.write(|db| submit_synthesis_tx(db, "t", &json!({"outcomes":[{"id":"goal","status":"done","evidence":"r"}],"text":"Done","not_verified":[
        {"item":"Coverage of generated fixtures","blocker":"The worker could not read them after repeated refusals."}]})))
        .unwrap();
}

fn verify_argv(
    s: &Store,
    o: &OwnerEpoch,
    e: &EvidenceSnapshot,
    key: &str,
    argv: &[&str],
    code: i32,
) {
    let argv: Vec<String> = argv.iter().map(|a| a.to_string()).collect();
    s.write(|db| {
        retain_check_tx(
            db,
            "t",
            o,
            key,
            &argv,
            &CommandObservation {
                complete: true,
                exit_code: Some(code),
                receipt_ref: key.into(),
            },
            e,
        )?;
        record_verification_tx(db, "t", &[key.into()], e)?;
        Ok(())
    })
    .unwrap();
}
#[test]
fn replacing_a_failed_check_routes_one_owner_question_before_another_synthesis() {
    let (_p, s, o, mut e) = setup();
    e.artifacts.insert("r".into(), "f".repeat(64));
    verify_argv(&s, &o, &e, "failed", &["cargo", "test"], 1);
    let repair = json!({"verification":[["cargo","check"]]});
    s.write(|db| submit_verification_tx(db, "t", "coordinator", "repair", &repair))
        .unwrap();
    verify_argv(&s, &o, &e, "check", &["cargo", "check"], 0);
    let synthesis = json!({"outcomes":[{"id":"goal","status":"done","evidence":"r"}],
        "text":"Done","not_verified":[{"item":"cargo test","blocker":"The original check failed."}]});
    s.write(|db| submit_synthesis_tx(db, "t", &synthesis))
        .unwrap();
    let error = s.write(|db| complete_tx(db, "t", &e)).unwrap_err();
    assert_eq!(error.code(), "completion_dropped_failed_check");
    s.write(|db| {
        record_driver_stop_tx(db, "t", &error)?;
        for _ in 0..2 {
            assert_eq!(
                lifecycle::domain::stop_tx(db, "t", error.code())?,
                cortex_core::TaskState::WaitingUser
            );
        }
        assert!(lifecycle::question_routing::pending(db, "t")?);
        assert!(lifecycle::automatic::owed(db, "t")?.is_none());
        Ok(())
    })
    .unwrap();
    assert_eq!(
        s.write(|db| submit_synthesis_tx(db, "t", &synthesis))
            .unwrap_err()
            .code(),
        "synthesis_not_expected"
    );
    let requests = events(&s, "OWNER_ROUTING_QUESTION_REQUESTED");
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0]["retry"], false);
    assert_eq!(requests[0]["facts"]["items"], json!(["cargo test"]));
    assert_eq!(events(&s, "SYNTHESIS_SUBMITTED").len(), 1);
    assert_eq!(events(&s, "VERIFICATION_PASSED").len(), 1);
    s.write(|db| {
        answer_delivery_input(db, "t")?;
        assert_eq!(
            dropped_failures_tx(db, "t")?,
            vec![json!(["cargo", "test"])]
        );
        Ok(())
    })
    .unwrap();
}

/// The owner accepted a failing command as a disclosed unverified limit after a
/// loop question (`LOOP_BROKEN` action `accept_unverified`): the repair may leave it
/// out and the task completes, with the limit under Not verified and never a pass.
/// Without that acceptance the dropped command still holds completion.
#[test]
fn an_owner_accepted_failing_command_completes_with_its_limit_disclosed() {
    for accepted in [false, true] {
        let (_p, s, o, mut e) = setup();
        e.artifacts.insert("r".into(), "f".repeat(64));
        verify_argv(&s, &o, &e, "failed", &["cargo", "test"], 1);
        assert_eq!(state(&s), "PLANNING");
        let limit = json!({"name":"cargo test","outcome":"unverified",
            "blocker":"The owner accepted this failing check as not verified.","source":"runtime"});
        if accepted {
            s.write(|db| {
                lifecycle::event_tx(db, "t", "LOOP_BROKEN", json!({"key":"k","kind":"verification_failure",
                    "action":"accept_unverified","limits":[limit],"accepted_commands":[["cargo","test"]]}))?;
                Ok(())
            })
            .unwrap();
        }
        let repair = json!({"verification":[["cargo","check"]]});
        s.write(|db| submit_verification_tx(db, "t", "coordinator", "repair", &repair))
            .unwrap();
        verify_argv(&s, &o, &e, "check", &["cargo", "check"], 0);
        assert_eq!(state(&s), "RECONCILING");
        if accepted {
            assert_eq!(
                s.write(|db| submit_synthesis_tx(db, "t", &json!({"outcomes":[{"id":"goal","status":"done","evidence":"r"}],"text":"Done"})))
                    .unwrap_err()
                    .code(),
                "synthesis_gaps_undisclosed"
            );
        }
        s.write(|db| submit_synthesis_tx(db, "t", &json!({"outcomes":[{"id":"goal","status":"done","evidence":"r"}],"text":"Done","not_verified":[
            {"item":"cargo test","blocker":"The owner accepted this failing check as not verified."}]})))
            .unwrap();
        let completed = s.write(|db| complete_tx(db, "t", &e));
        if accepted {
            completed.unwrap();
            assert_eq!(state(&s), "COMPLETED");
            // Never recorded as passed.
            let passed = events(&s, "VERIFICATION_PASSED");
            assert!(passed.iter().all(|p| p["checks"]
                .as_array()
                .unwrap()
                .iter()
                .all(|c| c["argv"] != json!(["cargo", "test"]))));
        } else {
            assert_eq!(
                completed.unwrap_err().code(),
                "completion_dropped_failed_check"
            );
        }
    }
}

const BROKEN_OUTPUT: &str = "test a::b ... FAILED\nthread 'a::b' (7) panicked at src/a.rs:1:1:\nassertion failed: left == right\n";

fn verifying(s: &Store) {
    s.write(|db| {
        db.execute(
            "UPDATE runtime_tasks SET state='VERIFYING' WHERE task_id='t'",
            [],
        )?;
        Ok(())
    })
    .unwrap();
}

/// A matching base failure is diagnostic evidence, not a cause or repair decision.
#[test]
fn a_verifier_that_fails_identically_on_the_base_goes_to_the_coordinator() {
    use cortex_core::lifecycle::verification_repair as repair;
    let (_p, s, o, e) = setup();
    verifying(&s);
    retain_output(&s, "c1", BROKEN_OUTPUT);
    verify(&s, &o, &e, "c1", 1);
    // (This fixture has no file owner, so the failure is unrouted for another reason.)
    assert!(events(&s, "VERIFICATION_REPAIR_UNROUTED")
        .iter()
        .all(|e| e["reason"] != "verifier_broken"));
    assert!(events(&s, "VERIFIER_BROKEN").is_empty());

    // The command is checked once per task, whatever the verdict.
    let (_p, s, o, e) = setup();
    verifying(&s);
    let argv = json!(["cargo", "test"]);
    s.read(|db| {
        assert!(!repair::base_checked(db, "t", &argv)?);
        Ok(())
    })
    .unwrap();
    let signature = vec!["test a::b :: assertion failed: left == right".to_owned()];
    s.write(|db| {
        repair::record_base_check_tx(
            db,
            "t",
            1,
            &argv,
            Some(&"b".repeat(40)),
            "identical",
            None,
            &signature,
            Some(&json!({"exit_code":101})),
        )
    })
    .unwrap();
    s.read(|db| {
        assert!(repair::base_checked(db, "t", &argv)?);
        assert!(!repair::base_checked(db, "t", &json!(["cargo", "build"]))?);
        Ok(())
    })
    .unwrap();
    assert_eq!(
        events(&s, "VERIFIER_BASE_CHECKED")[0]["verdict"],
        "identical"
    );
    assert!(events(&s, "VERIFIER_BROKEN").is_empty());
    let base = events(&s, "VERIFIER_BASE_CHECKED");
    assert_eq!(base[0]["argv"], argv);
    assert_eq!(base[0]["base"], "b".repeat(40));
    assert!(base[0]["fingerprint"].as_str().unwrap().len() >= 16);
    retain_output(&s, "c2", BROKEN_OUTPUT);
    verify(&s, &o, &e, "c2", 1);
    assert!(events(&s, "VERIFICATION_REPAIR_ASSIGNED").is_empty());
    s.read(|db| {
        let context = cortex_core::recovery_context::snapshot(db, "t")?;
        let detail = &context["verification_failure"]["targeted_repairs"][0]["detail"];
        assert_eq!(detail["matching_base_failure"], true);
        assert_eq!(detail["receipt_ref"], "c2");
        assert_eq!(detail["argv"], argv);
        Ok(())
    })
    .unwrap();
    // The failure record carries the class of the failing command.
    let failed = events(&s, "VERIFICATION_FAILED");
    assert_eq!(failed[0]["failure_classes"][0]["class"], "unclassified");
}

#[test]
fn a_different_failure_does_not_inherit_the_base_match() {
    use cortex_core::lifecycle::verification_repair as repair;
    let (_p, s, o, e) = setup();
    verifying(&s);
    let argv = json!(["cargo", "test"]);
    s.write(|db| {
        repair::record_base_check_tx(
            db,
            "t",
            1,
            &argv,
            Some(&"b".repeat(40)),
            "identical",
            None,
            &["test other::case :: x".to_owned()],
            None,
        )
    })
    .unwrap();
    retain_output(&s, "d1", BROKEN_OUTPUT);
    verify(&s, &o, &e, "d1", 1);
    assert_eq!(
        events(&s, "VERIFICATION_REPAIR_UNROUTED")[0]["detail"]["matching_base_failure"],
        false
    );
}

/// Three independently reviewed snapshots, eleven passes and the same failing
/// exclusive rerun each time. No named test supplies a diagnosis of the cause.
#[test]
fn repeated_exclusive_memory_pressure_preserves_the_suite_and_requests_diagnosis() {
    use lifecycle::{diagnosis, verification_repair as repair};
    let (_p, s, o, mut e) = setup();
    let mut commands: Vec<Value> = (0..11)
        .map(|i| json!(["cargo", "test", "--test", format!("suite{i}")]))
        .collect();
    let argv = json!(["scripts/cortex-xtask.sh", "test-fast", "--only", "cargo"]);
    commands.push(argv.clone());
    for revision in 22..=24 {
        let run = format!("run-{revision}");
        let digest = format!("{revision:064x}");
        e.project_digest = Some(digest.clone());
        s.write(|db| {
            let plan = json!({"tasks":[{"id":"work","scope":["src"]}],"verification":commands});
            db.execute("UPDATE runtime_tasks SET state='VERIFYING',revision=?,plan_json=? WHERE task_id='t'",
                (revision,plan.to_string()))?;
            lifecycle::event_tx(db, "t", "PLAN_ACCEPTED", json!({"revision":revision,"plan":plan}))?;
            let review = format!("review-{revision}");
            let approval = json!({"report_ref":review,"verdict":"APPROVE","review_digest":digest});
            db.execute("INSERT INTO runtime_nodes VALUES ('t',?,'review','worker-code-reviewer','Review','[]','[]','review','completed',?,?)",
                (revision, &review, approval.to_string()))?;
            lifecycle::event_tx(db, "t", "WORKER_COMPLETED",
                json!({"revision":revision,"assignment_ref":review,"node":"review","result":approval}))?;
            let mut keys = Vec::new();
            for (slot, command) in commands.iter().enumerate() {
                let mut key = format!("{run}:{slot}");
                let mut code = 0;
                if command == &argv {
                    code = 1;
                    let first = key.clone();
                    key.push_str(":rerun");
                    for reference in [&first, &key] {
                        let output = json!({"tool_call_ref":reference,"argv":argv,"run":run,
                            "revision":revision,"revision_digest":digest,"owner_epoch":o.epoch,
                            "observed_checkout_digest":digest,"observation":{"complete":true,
                            "exit_code":1,"output_truncated":false,
                            "stderr":"error: src/lib.rs: cannot allocate memory"}});
                        db.execute("INSERT INTO runtime_requests VALUES ('t',?,'native-verifier-output','native_command_output','d',?)",
                            (reference,output.to_string()))?;
                        if reference == &first {
                            repair::record_rerun_tx(db,"t",&argv,"memory_pressure","memory_pressure",&json!(first))?;
                        }
                    }
                }
                retain_check_tx(db, "t", &o, &key, &serde_json::from_value::<Vec<String>>(command.clone())?,
                    &CommandObservation { complete:true, exit_code:Some(code),receipt_ref:key.clone() }, &e)?;
                keys.push(key);
            }
            assert!(!record_verification_tx(db, "t", &keys, &e)?);
            if revision > 22 {
                use lifecycle::automatic;
                let decision = automatic::owed(db, "t")?.expect("coordinator diagnosis");
                assert_eq!(decision.evidence["strategy_owner"],"coordinator");
                assert_eq!(decision.evidence["verification_recovery"]["evidence"][0]["revision_digest"],digest);
                assert!(!decision.evidence["available_recovery_strategies"].as_array().unwrap().contains(&json!("targeted_repair")));
                let approach = if revision == 23 {
                    "Compare peak memory in the exclusive build with the available memory before editing."
                } else {
                    "Inspect the compiler process limits and compare with the baseline on the same host."
                };
                coordinator_selects_strategy(db,"t","repair",approach)?;
                let chosen = automatic::owed(db,"t")?.unwrap();
                let result = automatic::resume_tx(db,"t",chosen.event)?.unwrap();
                assert_eq!(result["consultation_guidance"],approach);
            }
            Ok(())
        }).unwrap();
        assert_eq!(state(&s), "PLANNING");
        let failures = events(&s, "VERIFICATION_FAILED");
        let failed = failures.last().unwrap();
        assert_eq!(failed["checks"].as_array().unwrap().len(), 12);
        assert_eq!(failed["unresolved_commands"], json!([argv]));
        assert_eq!(failed["revision_digest"], digest);
        assert!(events(&s, "VERIFICATION_PASSED").is_empty());
        assert!(events(&s, repair::ASSIGNED).is_empty());
        s.read(|db| {
            let context = cortex_core::recovery_context::snapshot(db, "t")?;
            let entry = context["verification_failure"]["targeted_repairs"]
                .as_array()
                .unwrap()
                .last()
                .unwrap();
            assert_eq!(entry["reason"], "memory_pressure_after_exclusive_rerun");
            let pair = &entry["evidence"][0];
            assert_eq!(pair["first_receipt"], format!("{run}:11"));
            assert_eq!(pair["rerun_receipt"], format!("{run}:11:rerun"));
            assert_eq!(pair["observed_checkout_digest"], digest);
            assert_eq!(pair["memory_at_failure"], "unobserved");
            assert_eq!(pair["previous_failure_event"].is_i64(), revision > 22);
            assert_eq!(lifecycle::plan::required_verification(db, "t")?.len(), 12);
            if revision == 23 {
                let open = diagnosis::open(db, "t")?.unwrap();
                let node = diagnosis::node(&open);
                assert_eq!(node["read_only"], true);
                assert_eq!(
                    open["observations"][0]["receipt_ref"],
                    format!("{run}:11:rerun")
                );
                assert!(node["objective"]
                    .as_str()
                    .unwrap()
                    .contains(&format!("{run}:11:rerun")));
                assert!(node["objective"]
                    .as_str()
                    .unwrap()
                    .contains("available memory"));
            }
            Ok(())
        })
        .unwrap();
    }
    let required = events(&s, diagnosis::REQUIRED);
    assert_eq!(required.len(), 1);
    assert_eq!(required[0]["revision"], 23);
}

/// A failing test that passed on the rerun is kept as evidence and opens no repair.
#[test]
fn a_flaky_test_and_its_rerun_are_recorded_with_their_class() {
    use cortex_core::lifecycle::verification_repair as repair;
    let (_p, s, _o, _e) = setup();
    verifying(&s);
    let argv = json!(["cargo", "test"]);
    s.write(|db| {
        repair::record_rerun_tx(db, "t", &argv, "test_failure", "test_failure", &json!("r1"))?;
        repair::record_flaky_tx(
            db,
            "t",
            &argv,
            &json!("r1"),
            &json!("r2"),
            &["test a::b :: assertion failed".to_owned()],
        )
    })
    .unwrap();
    let rerun = &events(&s, "VERIFICATION_RERUN")[0];
    assert_eq!(rerun["class"], "test_failure");
    assert_eq!(rerun["exclusive"], true);
    assert_eq!(rerun["first_receipt"], "r1");
    let flaky = &events(&s, "VERIFICATION_FLAKY_TEST")[0];
    assert_eq!(flaky["argv"], argv);
    assert_eq!(flaky["first_receipt"], "r1");
    assert_eq!(flaky["rerun_receipt"], "r2");
    assert_eq!(flaky["scenarios"][0], "test a::b :: assertion failed");
    assert!(events(&s, "VERIFICATION_REPAIR_ASSIGNED").is_empty());
    assert_eq!(state(&s), "VERIFYING");
}

#[test]
fn flaky_context_requires_one_matching_pass_in_the_failed_suite() {
    use cortex_core::lifecycle::{event_tx, verification_repair::record_flaky_tx};
    let (_p, store, _owner, _evidence) = setup();
    verifying(&store);
    let argv = json!(["cargo", "test"]);
    store
        .write(|db| {
            let pair = || record_flaky_tx(db, "t", &argv, &json!("first"), &json!("retry"), &[]);
            let check = json!({"argv":argv,"revision":1,"revision_digest":"source",
            "receipt_ref":"retry","complete":true,"exit_code":0});
            let view = |check: Value| -> cortex_core::CoreResult<Value> {
                event_tx(
                    db,
                    "t",
                    "VERIFICATION_FAILED",
                    json!({
                        "revision":1,"revision_digest":"source",
                        "checks":[check,{"argv":["cargo","build"],"complete":true,"exit_code":1}]
                    }),
                )?;
                Ok(
                    cortex_core::recovery_context::snapshot(db, "t")?["verification_failure"]
                        ["flaky_tests"]
                        .clone(),
                )
            };
            for (field, value) in [
                ("receipt_ref", json!("different")),
                ("argv", json!(["other"])),
                ("revision", json!(2)),
                ("revision_digest", json!("other")),
                ("complete", json!(false)),
                ("exit_code", json!(1)),
                ("output_truncated", json!(true)),
                ("signal", json!(9)),
            ] {
                pair()?;
                let mut unrelated = check.clone();
                unrelated[field] = value;
                assert!(view(unrelated)?.is_null(), "{field}");
            }
            pair()?;
            assert_eq!(view(check.clone())?[0]["first_receipt"], "first");
            assert!(view(check.clone())?.is_null(), "previous run");
            pair()?;
            pair()?;
            assert!(view(check)?.is_null(), "ambiguous pair");
            Ok(())
        })
        .unwrap();
}

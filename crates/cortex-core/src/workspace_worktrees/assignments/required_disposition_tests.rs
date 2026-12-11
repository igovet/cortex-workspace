#[test]
fn required_disposition_recovers_cancelled_checkout_after_restart() {
    exercise_required_disposition(false, false);
}

#[test]
fn required_disposition_preserves_conflict_and_offers_reconciliation() {
    exercise_required_disposition(true, false);
}

#[test]
fn required_disposition_reopens_legacy_workspace_text_conflict_for_current_resolver() {
    exercise_required_disposition(true, true);
}

#[test]
fn required_disposition_recovers_failed_work_with_retained_result_and_old_question() {
    exercise_required_disposition(false, true);
}

#[test]
fn required_disposition_leaves_unobserved_ignored_output_with_its_source() {
    let fixture = Fixture::new();
    let (store, trees, owner) = setup(&fixture);
    let root = store.key().checkout_root();
    fs::write(root.join(".gitignore"), "*.apk\n").unwrap();
    git(root, &["add", ".gitignore"]);
    git(root, &["commit", "-qm", "Ignore build output"]);
    store
        .write(|db| {
            event_tx(
                db,
                "fixture",
                "ASSIGNMENT_WORKTREE_SELECTED",
                json!({
                    "assignment_ref":"a1","revision":1,"ordinary_isolation":true
                }),
            )?;
            Ok(())
        })
        .unwrap();
    let source = provision(&store, "fixture", &owner, "a1", &trees).unwrap();
    fs::write(source.path().join("app.apk"), b"retained ignored bytes").unwrap();
    settle(&store, "a1");
    store
        .write(|db| {
            db.execute(
                "UPDATE runtime_tasks SET revision=2 WHERE task_id='fixture'",
                [],
            )?;
            event_tx(db, "fixture", "PLAN_ACCEPTED", json!({"revision":2}))?;
            Ok(())
        })
        .unwrap();
    integrate_ready(&store, "fixture", &owner).unwrap();
    assert!(coordinator_checkout_question(&store, &owner).is_some());
    cancel_after_question(&store);
    store
        .write(|db| {
            let (question, answer): (String, String) = db.query_row(
                "SELECT id,json_extract(options_json,'$[1].label') FROM pending_questions
             WHERE task_id='fixture' AND status='open'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?;
            assert!(crate::lifecycle::waits::answer_selected_tx(
                db,
                "fixture",
                &question,
                &answer,
                "elicitation",
                None,
                Some(1),
            )?);
            Ok(())
        })
        .unwrap();
    integrate_ready(&store, "fixture", &owner).unwrap();
    integrate_ready(&store, "fixture", &owner).unwrap();
    assert!(coordinator_checkout_question(&store, &owner).is_some());
    store
        .read(|db| {
            assert!(pending_disposition(db, "fixture")?);
            assert!(!has_integration_candidates(db, "fixture")?);
            assert!(required_disposition(db, "fixture")?);
            let counts: (i64, i64) = db.query_row(
            "SELECT sum(type='USER_QUESTION_REQUESTED'),sum(type='ASSIGNMENT_WORKTREE_INTEGRATED')
             FROM runtime_events WHERE task_id='fixture'", [],
             |row| Ok((row.get(0)?,row.get(1)?)),
        )?;
            assert_eq!(counts, (2, 0));
            Ok(())
        })
        .unwrap();
    assert!(!root.join("app.apk").exists());
    assert_eq!(
        fs::read(source.path().join("app.apk")).unwrap(),
        b"retained ignored bytes"
    );
}

fn exercise_required_disposition(conflict: bool, failed: bool) {
    let fixture = Fixture::new();
    let (store, trees, owner) = setup(&fixture);
    store
        .write(|db| {
            event_tx(
                db,
                "fixture",
                "ASSIGNMENT_CREATED",
                json!({
                    "assignment_ref":"a1","node":"first","revision":1
                }),
            )?;
            event_tx(
                db,
                "fixture",
                "ASSIGNMENT_WORKTREE_SELECTED",
                json!({
                    "assignment_ref":"a1","revision":1,"ordinary_isolation":true
                }),
            )?;
            Ok(())
        })
        .unwrap();
    let source = provision(&store, "fixture", &owner, "a1", &trees).unwrap();
    fs::write(source.path().join("alpha.txt"), "retained work\n").unwrap();
    settle(&store, "a1");
    store.write(|db| {
        // The first node's result was accepted; only copies holding accepted work reach
        // a new owner decision (a failed or cancelled attempt is kept separately unasked).
        db.execute("UPDATE runtime_tasks SET revision=2 WHERE task_id='fixture'", [])?;
        event_tx(db, "fixture", "PLAN_ACCEPTED", json!({"revision":2}))?;
        for (node, scope) in [("independent", r#"["beta.txt"]"#), ("overlapping", r#"["alpha.txt"]"#)] {
            db.execute(
                "INSERT INTO runtime_nodes VALUES ('fixture',2,?,'worker-backend-dev','Work',
                '[]',?,'execution','pending',NULL,NULL)",
                (node, scope),
            )?;
        }
        Ok(())
    }).unwrap();
    integrate_ready(&store, "fixture", &owner).unwrap();
    assert!(coordinator_checkout_question(&store, &owner).is_some());
    if failed {
        // A store from an earlier release: the node later failed with the owner's
        // checkout question already open, so that decision stays the owner's.
        store.write(|db| {
            db.execute("UPDATE runtime_nodes SET status='failed',result_json='{\"report_ref\":\"old_failure\"}'
                WHERE task_id='fixture' AND revision=1 AND node_id='first'", [])?;
            Ok(())
        }).unwrap();
    }
    let open = |db: &Connection| -> CoreResult<(String, String)> {
        Ok(db.query_row(
            "SELECT id,json_extract(options_json,'$[1].label') FROM pending_questions
             WHERE task_id='fixture' AND status='open'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?)
    };
    let choose = |store: &Store, id: &str, answer: &str| {
        assert!(store
            .write(|db| crate::lifecycle::waits::answer_selected_tx(
                db,
                "fixture",
                id,
                answer,
                "elicitation",
                None,
                Some(1),
            ))
            .unwrap());
    };
    let (first, answer) = store.read(open).unwrap();
    choose(&store, &first, &answer);
    let old_failure_question = if failed {
        // Release 8 requested a second owner answer after misclassifying the
        // earlier failed report as an unsettled attempt.
        assert!(disposition::ask(
            &store,
            "fixture",
            &owner,
            "a1",
            "assignment_worktree_not_settled",
        )
        .unwrap());
        assert!(coordinator_checkout_question(&store, &owner).is_some());
        Some(store.read(open).unwrap().0)
    } else {
        None
    };
    let key = store.key().clone();
    drop(store);
    let store = Store::open(key, OpenMode::Initialize).unwrap();
    let mut owner = store
        .write(|db| ownership::acquire_tx(db, "fixture", "resumed-owner", Some(owner.epoch)))
        .unwrap();
    assert!(store
        .read(|db| required_disposition(db, "fixture"))
        .unwrap());
    assert_eq!(
        store.read(|db| pending_disposition(db, "fixture")).unwrap(),
        failed,
    );
    assert!(store
        .read(|db| has_integration_candidates(db, "fixture"))
        .unwrap());
    assert!(!store
        .read(|db| pending_dependencies(db, "fixture", 2, "independent"))
        .unwrap());
    assert!(store
        .read(|db| pending_dependencies(db, "fixture", 2, "overlapping"))
        .unwrap());
    let root = store.key().checkout_root();
    if conflict {
        fs::write(root.join("alpha.txt"), "owner change\n").unwrap();
    }
    integrate_ready(&store, "fixture", &owner).unwrap();
    if conflict {
        assert!(coordinator_checkout_question(&store, &owner).is_some());
        assert_eq!(
            fs::read_to_string(root.join("alpha.txt")).unwrap(),
            "owner change\n"
        );
        assert_eq!(
            fs::read_to_string(source.path().join("alpha.txt")).unwrap(),
            "retained work\n"
        );
        let (repair, answer) = store.read(open).unwrap();
        assert_ne!(repair, first);
        assert_eq!(answer, "Retry integration after reconciliation");
        if failed {
            // Bring the retained fixture online as a Workspace execution with
            // the already-published technical question from the preceding build.
            store.write(|db| {
                db.execute("INSERT INTO workspace_projects VALUES ('project',?,'owner','now',1)", [root.to_str().unwrap()])?;
                db.execute("INSERT INTO workspace_tasks(task_id,project_id,description,execution_id,created_at)
                    VALUES ('card','project','merge','exec','now')", [])?;
                db.execute("INSERT INTO workspace_executions VALUES ('exec','card','fixture','session',1,1,'now')", [])?;
                db.execute("UPDATE runtime_events SET payload_json=json_remove(payload_json,'$.text_resolver_checked')
                    WHERE task_id='fixture' AND type='USER_QUESTION_REQUESTED' AND json_extract(payload_json,'$.question_id')=?", [&repair])?;
                Ok(())
            }).unwrap();
            integrate_ready(&store, "fixture", &owner).unwrap();
            let conflict = store.read(|db| active_conflict(db, "fixture")).unwrap().unwrap();
            assert_eq!(conflict["revision"], 1);
            assert_eq!(conflict["resolver_revision"], 2);
            assert_eq!(conflict["paths"], json!(["alpha.txt"]));
            let id = conflict["conflict_id"].as_str().unwrap();
            for (side, expected) in [("base", "base alpha\n"), ("source", "retained work\n"), ("target", "owner change\n")] {
                let page = store.read(|db| read_conflict(&store, db, "fixture", id, "alpha.txt", side, 0, 4096)).unwrap();
                assert_eq!(page["content"], expected);
            }
            store.read(|db| {
                assert_eq!(db.query_row("SELECT status FROM pending_questions WHERE id=? AND answer_text IS NULL",
                    [&repair], |r| r.get::<_, String>(0))?, "superseded");
                assert!(crate::lifecycle::shared_conflict::pending(db, "fixture")?.is_some());
                Ok(())
            }).unwrap();
            return;
        }
        owner = store
            .write(|db| ownership::acquire_tx(db, "fixture", "restarted-again", Some(owner.epoch)))
            .unwrap();
        integrate_ready(&store, "fixture", &owner).unwrap();
        assert_eq!(store.read(open).unwrap().0, repair);
        assert_eq!(
            store
                .read(|db| Ok(db.query_row(
                    "SELECT count(*) FROM runtime_events WHERE task_id='fixture'
             AND type='ASSIGNMENT_WORKTREE_TRANSFER_CONFLICT'",
                    [],
                    |row| row.get::<_, i64>(0),
                )?))
                .unwrap(),
            1
        );
        fs::write(root.join("alpha.txt"), "base alpha\n").unwrap();
        choose(&store, &repair, &answer);
        integrate_ready(&store, "fixture", &owner).unwrap();
    }
    integrate_ready(&store, "fixture", &owner).unwrap();
    assert_eq!(
        fs::read_to_string(root.join("alpha.txt")).unwrap(),
        "retained work\n"
    );
    store.read(|db| {
        assert!(!required_disposition(db, "fixture")?);
        assert!(!pending_disposition(db, "fixture")?);
        assert!(!pending_dependencies(db, "fixture", 2, "overlapping")?);
        let (status, result): (String, Option<String>) = db.query_row(
            "SELECT status,result_json FROM runtime_nodes
             WHERE task_id='fixture' AND revision=1 AND node_id='first'", [],
             |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        if let Some(question) = old_failure_question {
            assert_eq!(status, "failed");
            assert_eq!(result.as_deref(), Some(r#"{"report_ref":"old_failure"}"#));
            assert_eq!(db.query_row(
                "SELECT status FROM pending_questions WHERE id=? AND answer_text IS NULL",
                [&question], |row| row.get::<_, String>(0),
            )?, "superseded");
            assert_eq!(db.query_row(
                "SELECT count(*) FROM runtime_events WHERE task_id='fixture'
                  AND type='ASSIGNMENT_WORKTREE_DISPOSITION_RECHECKED'
                  AND json_extract(payload_json,'$.question_id')=?",
                [&question], |row| row.get::<_, i64>(0),
            )?, 1);
        } else {
            assert_eq!(status, "completed");
            assert_eq!(result.as_deref(), Some("{}"));
        }
        assert_eq!(db.query_row(
            "SELECT count(*) FROM runtime_events WHERE task_id='fixture' AND type='ASSIGNMENT_WORKTREE_INTEGRATED'",
            [], |row| row.get::<_, i64>(0),
        )?, 1);
        require_integrated(db, "fixture")
    }).unwrap();
}

#[test]
fn required_disposition_leaves_observed_npm_cache_in_protected_source() {
    exercise_required_cache_custody(IgnoredCase::Retain);
}

#[test]
fn required_disposition_protects_explicit_artifact_inside_tagged_cache() {
    exercise_required_cache_custody(IgnoredCase::Declared);
}

#[test]
fn required_disposition_distinguishes_unclassified_ignored_and_unsafe_entries() {
    for case in [
        IgnoredCase::DifferentPng,
        IgnoredCase::ExecMismatch,
        IgnoredCase::HardLink,
        IgnoredCase::LockChanged,
    ] {
        exercise_required_cache_custody(case);
    }
}

#[test]
fn required_disposition_can_keep_both_ignored_versions_and_continue_scoped_transfer() {
    exercise_required_cache_custody(IgnoredCase::ApprovePair);
}

#[test]
fn required_disposition_refuses_changed_pair_after_owner_choice() {
    exercise_required_cache_custody(IgnoredCase::ChangedPair);
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum IgnoredCase {
    Retain,
    Declared,
    DifferentPng,
    ApprovePair,
    ChangedPair,
    ExecMismatch,
    HardLink,
    LockChanged,
}

fn exercise_required_cache_custody(case: IgnoredCase) {
    let declared_artifact = case == IgnoredCase::Declared;
    // A declared output is carried into the destination by the runtime itself.
    let blocked = !matches!(
        case,
        IgnoredCase::Retain | IgnoredCase::ApprovePair | IgnoredCase::Declared
    );
    let fixture = Fixture::new();
    let (store, trees, owner) = setup(&fixture);
    let root = store.key().checkout_root();
    fs::write(
        root.join(".gitignore"),
        "node_modules/\n/.workspace-build/\n",
    )
    .unwrap();
    let package = "packages/ui";
    let lock_path = "packages/ui/package-lock.json";
    fs::create_dir_all(root.join(package)).unwrap();
    fs::write(root.join(lock_path), "{\"lockfileVersion\":3}\n").unwrap();
    git(root, &["add", ".gitignore", lock_path]);
    git(root, &["commit", "-qm", "Declare package inputs"]);
    store
        .write(|db| {
            event_tx(
                db,
                "fixture",
                "ASSIGNMENT_WORKTREE_SELECTED",
                json!({
                    "assignment_ref":"a1","revision":1,"ordinary_isolation":true
                }),
            )?;
            Ok(())
        })
        .unwrap();
    let source = provision(&store, "fixture", &owner, "a1", &trees).unwrap();
    let cache = "packages/ui/node_modules/.vite/vitest";
    let dependencies = "packages/ui/node_modules";
    let image = ".workspace-build/web-dev-evidence/connected.png";
    let png = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR";
    fs::set_permissions(root.join(lock_path), fs::Permissions::from_mode(0o664)).unwrap();
    fs::set_permissions(
        source.path().join(lock_path),
        fs::Permissions::from_mode(0o600),
    )
    .unwrap();
    if case == IgnoredCase::LockChanged {
        fs::write(root.join(lock_path), "{\"lockfileVersion\":2}\n").unwrap();
    }
    let kept = format!("{cache}/deliverable.apk");
    fs::write(source.path().join("alpha.txt"), "scoped change\n").unwrap();
    fs::create_dir_all(source.path().join(cache)).unwrap();
    fs::write(
        source.path().join(format!("{cache}/CACHEDIR.TAG")),
        b"Signature: 8a477f597d28d172789f06886806bc55\n",
    )
    .unwrap();
    let cache_item = if declared_artifact {
        kept.as_str()
    } else {
        "packages/ui/node_modules/.vite/vitest/result"
    };
    fs::write(source.path().join(cache_item), b"kept apart").unwrap();
    for path in [root, source.path()] {
        fs::create_dir_all(path.join(format!("{dependencies}/npm-fixture"))).unwrap();
        let executable = path.join(format!("{dependencies}/npm-fixture/entry.js"));
        fs::write(&executable, b"same installed dependency").unwrap();
        let mode = if path == root {
            0o755
        } else if case == IgnoredCase::ExecMismatch {
            0o600
        } else {
            0o700
        };
        fs::set_permissions(&executable, fs::Permissions::from_mode(mode)).unwrap();
        fs::write(
            path.join(format!("{dependencies}/npm-fixture/.gitattributes")),
            b"* text=auto",
        )
        .unwrap();
        std::os::unix::fs::symlink(
            "npm-fixture/entry.js",
            path.join(format!("{dependencies}/npm-link")),
        )
        .unwrap();
        fs::create_dir_all(path.join(image).parent().unwrap()).unwrap();
        fs::write(path.join(image), png).unwrap();
    }
    if matches!(
        case,
        IgnoredCase::DifferentPng | IgnoredCase::ApprovePair | IgnoredCase::ChangedPair
    ) {
        fs::write(
            source.path().join(image),
            [png.as_slice(), b"private bytes"].concat(),
        )
        .unwrap();
    }
    if case == IgnoredCase::HardLink {
        fs::hard_link(
            source
                .path()
                .join(format!("{dependencies}/npm-fixture/entry.js")),
            source
                .path()
                .join(format!("{dependencies}/npm-fixture/alias.js")),
        )
        .unwrap();
    }
    settle(&store, "a1");
    store
        .write(|db| {
            db.execute(
                "UPDATE runtime_tasks SET revision=2,goal=? WHERE task_id='fixture'",
                [if declared_artifact {
                    format!("Deliver {kept}")
                } else {
                    "Apply the scoped change".into()
                }],
            )?;
            event_tx(db, "fixture", "PLAN_ACCEPTED", json!({"revision":2}))?;
            Ok(())
        })
        .unwrap();
    integrate_ready(&store, "fixture", &owner).unwrap();
    assert!(coordinator_checkout_question(&store, &owner).is_some());
    cancel_after_question(&store);
    store
        .write(|db| {
            let (question, answer): (String, String) = db.query_row(
                "SELECT id,json_extract(options_json,'$[1].label') FROM pending_questions
             WHERE task_id='fixture' AND status='open'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?;
            assert!(crate::lifecycle::waits::answer_selected_tx(
                db,
                "fixture",
                &question,
                &answer,
                "elicitation",
                None,
                Some(1),
            )?);
            Ok(())
        })
        .unwrap();
    assert!(disposition::ask(
        &store,
        "fixture",
        &owner,
        "a1",
        "assignment_worktree_cancelled_changes"
    )
    .unwrap());
    assert!(coordinator_checkout_question(&store, &owner).is_some());
    store
        .write(|db| {
            db.execute(
            "UPDATE runtime_events SET payload_json=json_remove(payload_json,'$.custody_policy')
             WHERE task_id='fixture' AND type='USER_QUESTION_REQUESTED'
               AND json_extract(payload_json,'$.required_retry')=1",
            [],
        )?;
            Ok(())
        })
        .unwrap();
    assert!(store
        .read(|db| has_integration_candidates(db, "fixture"))
        .unwrap());
    integrate_ready(&store, "fixture", &owner).unwrap();
    coordinator_checkout_question(&store, &owner);
    if matches!(case, IgnoredCase::ApprovePair | IgnoredCase::ChangedPair) {
        store.write(|db| {
            let (question, text, index): (String, String, i64) = db.query_row(
                "SELECT q.id,json_extract(q.options_json,'$[' || json_extract(e.payload_json,'$.keep_both_index') || '].label'),
                        json_extract(e.payload_json,'$.keep_both_index')
                 FROM pending_questions q JOIN runtime_events e ON e.task_id=q.task_id
                   AND json_extract(e.payload_json,'$.question_id')=q.id
                 WHERE q.task_id='fixture' AND q.status='open' AND e.type='USER_QUESTION_REQUESTED'",
                [], |row| Ok((row.get(0)?,row.get(1)?,row.get(2)?)),
            )?;
            assert!(crate::lifecycle::waits::answer_selected_tx(
                db, "fixture", &question, &text, "elicitation", None, Some(usize::try_from(index).expect("option index")),
            )?);
            Ok(())
        }).unwrap();
        if case == IgnoredCase::ChangedPair {
            fs::write(
                source.path().join(image),
                [png.as_slice(), b"changed after choice"].concat(),
            )
            .unwrap();
        }
    }
    integrate_ready(&store, "fixture", &owner).unwrap();
    if !blocked || case == IgnoredCase::ApprovePair {
        // Kept apart in the copy: a decision still owed, or an approved pair.
        if blocked || case == IgnoredCase::ApprovePair {
            assert_eq!(
                fs::read(source.path().join(cache_item)).unwrap(),
                b"kept apart"
            );
        } else {
            // Only reproducible output remained; the integrated copy is gone.
            assert!(!source.path().exists());
        }
    } else {
        assert_eq!(
            fs::read(source.path().join(cache_item)).unwrap(),
            b"kept apart"
        );
    }
    if declared_artifact {
        assert_eq!(fs::read(root.join(cache_item)).unwrap(), b"kept apart");
    } else {
        assert!(!root.join(cache_item).exists());
    }
    let key = store.key().clone();
    drop(store);
    let store = Store::open(key, OpenMode::Initialize).unwrap();
    if case == IgnoredCase::ChangedPair {
        coordinator_checkout_question(&store, &owner).unwrap();
    }
    store
        .read(|db| {
            assert!(!has_integration_candidates(db, "fixture")?);
            assert_eq!(pending_disposition(db, "fixture")?, blocked);
            assert_eq!(
                fs::read(store.key().checkout_root().join(image)).unwrap(),
                png
            );
            if blocked {
                assert_eq!(
                    fs::read(store.key().checkout_root().join("alpha.txt")).unwrap(),
                    b"base alpha\n"
                );
                assert!(require_integrated(db, "fixture").is_err());
            } else {
                assert_eq!(
                    fs::read(store.key().checkout_root().join("alpha.txt")).unwrap(),
                    b"scoped change\n"
                );
                require_integrated(db, "fixture")?;
                if case == IgnoredCase::ApprovePair {
                    assert_eq!(
                        disposition::require_purge_safe(db, "fixture")
                            .unwrap_err()
                            .code(),
                        "assignment_worktree_retained_checkout"
                    );
                } else {
                    // The integrated copy is gone, so nothing is left to protect.
                    disposition::require_purge_safe(db, "fixture")?;
                }
            }
            let counts: (i64, i64, i64) = db.query_row(
                "SELECT sum(type='USER_QUESTION_REQUESTED'),
              sum(type='ASSIGNMENT_WORKTREE_IGNORED_RETAINED'),
              sum(type='ASSIGNMENT_WORKTREE_DISPOSITION_RECHECKED')
             FROM runtime_events WHERE task_id='fixture'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )?;
            let questions = match case {
                IgnoredCase::DifferentPng | IgnoredCase::ApprovePair => 3,
                IgnoredCase::ChangedPair => 4,
                _ => 2,
            };
            assert_eq!(counts, (questions, i64::from(!blocked), 1));
            let copied: i64 = db.query_row(
                "SELECT count(*) FROM runtime_events WHERE task_id='fixture'
                 AND type='ASSIGNMENT_WORKTREE_IGNORED_OUTPUT_COPIED'
                 AND json_extract(payload_json,'$.path')=? AND json_extract(payload_json,'$.replaced') IS NULL",
                [cache_item],
                |row| row.get(0),
            )?;
            assert_eq!(copied, i64::from(declared_artifact));
            if case == IgnoredCase::ApprovePair {
                assert_eq!(
                    fs::read(source.path().join(image)).unwrap(),
                    [png.as_slice(), b"private bytes"].concat(),
                );
            }
            Ok(())
        })
        .unwrap();
}
/// An earlier release asked about the copy while its result was accepted; the node
/// was cancelled afterwards. The owner's open decision stays in force.
fn cancel_after_question(store: &Store) {
    store
        .write(|db| {
            db.execute(
                "UPDATE runtime_nodes SET status='cancelled',result_json=NULL
                 WHERE task_id='fixture' AND revision=1 AND node_id='first'",
                [],
            )?;
            Ok(())
        })
        .unwrap();
}

fn coordinator_checkout_question(store: &Store, owner: &ownership::OwnerEpoch) -> Option<String> {
    use crate::channels::{self, Principal};
    store.write(|db| {
        let Some(consultation) = consultation::begin(db, "fixture", owner)? else {
            return Ok(None);
        };
        let channel = channels::issue_tx(db, "fixture", owner,
            Principal::TechnicalRecovery { request:&consultation.key, action:consultation.action })?;
        channels::bind_session_tx(db, &channel, "fixture-checkout-consultation")?;
        let identity = channels::authenticate(db, &channel.channel_id, channel.secret(), true)?;
        let reason = "The exact checkout needs an owner decision.";
        let incomplete = json!({"decision":"ask_owner","reason":reason});
        assert_eq!(channels::record_technical_recovery_tx(db, &identity, &channel.channel_id, &incomplete)
            .unwrap_err().code(), "technical_recovery_question_required");
        let options:Vec<serde_json::Value> = consultation.packet["owner_question_actions"].as_array().unwrap().iter().map(|action| {
            let label = match action.as_str().unwrap() {
                "preserve_separate" => "Keep the worktree and continue",
                "retry_integration" => "Retry integration after reconciliation",
                "keep_integration_required" => "Keep integration required",
                "keep_both" => "Keep both file versions and continue the required transfer",
                _ => panic!("unexpected checkout option"),
            };
            json!({"action":action,"label":label})
        }).collect();
        let args = json!({"decision":"ask_owner","reason":reason,
            "question":{"text":"Which checkout recovery should we run?","description":"The retained changes need your decision.","options":options}});
        let first = channels::record_technical_recovery_tx(db, &identity, &channel.channel_id, &args)?;
        assert_eq!(channels::record_technical_recovery_tx(db, &identity, &channel.channel_id, &args)?, first);
        channels::revoke_tx(db, &channel.channel_id)?;
        db.execute("UPDATE delegation_provisioning SET status='terminated' WHERE channel_id=?", [&channel.channel_id])?;
        consultation::settle(db, "fixture", owner, consultation.request, "ask_owner")?;
        consultation::settle(db, "fixture", owner, consultation.request, "ask_owner")?;
        let id = db.query_row(
            "SELECT q.id FROM pending_questions q JOIN runtime_events e USING(task_id)
             WHERE q.task_id='fixture' AND q.status='open' AND e.type='USER_QUESTION_REQUESTED'
                AND json_extract(e.payload_json,'$.question_id')=q.id
                AND json_extract(e.payload_json,'$.technical_recovery_request')=?
                AND json_extract(e.payload_json,'$.asked_by')='coordinator' AND q.text=?",
            (&consultation.key, &args["question"]["text"].as_str().unwrap()), |row| row.get::<_,String>(0),
        ).optional()?;
        Ok(id)
    }).unwrap()
}

#[test]
fn checkout_legacy_card_reopens_only_from_authored_consultation_after_restart() {
    let fixture = Fixture::new();
    let (store, trees, owner) = setup(&fixture);
    let source = provision(&store, "fixture", &owner, "a1", &trees).unwrap();
    fs::write(source.path().join("alpha.txt"), "preserved work\n").unwrap();
    settle(&store, "a1");
    store.write(|db| {
        db.execute("UPDATE runtime_tasks SET revision=2 WHERE task_id='fixture'", [])?;
        event_tx(db, "fixture", "PLAN_ACCEPTED", json!({"revision":2}))?;
        Ok(())
    }).unwrap();
    integrate_ready(&store, "fixture", &owner).unwrap();
    let old = coordinator_checkout_question(&store, &owner).unwrap();
    store.write(|db| {
        // Simulate the last release's template, preserving its actual source
        // binding and retained choices. Production never writes this author.
        db.execute("UPDATE runtime_events SET payload_json=json_remove(json_set(payload_json,
            '$.asked_by','runtime'),'$.technical_recovery_request')
            WHERE task_id='fixture' AND type='USER_QUESTION_REQUESTED'
                AND json_extract(payload_json,'$.question_id')=?", [&old])?;
        db.execute("UPDATE runtime_events SET payload_json=json_remove(payload_json,'$.question_id'),
                    created_at='2025-01-01T00:00:00Z' WHERE task_id='fixture'
                    AND type='ASSIGNMENT_WORKTREE_CONSULTATION_SETTLED'", [])?;
        Ok(())
    }).unwrap();
    let key = store.key().clone();
    drop(store);
    let store = Store::open(key, OpenMode::Initialize).unwrap();
    let new = coordinator_checkout_question(&store, &owner).unwrap();
    assert_ne!(old, new);
    store.write(|db| {
        let retained: (String, Option<String>) = db.query_row(
            "SELECT status,answer_text FROM pending_questions WHERE id=?",
            [&old], |row| Ok((row.get(0)?,row.get(1)?)),
        )?;
        assert_eq!(retained, ("superseded".to_owned(), None));
        let now: (String, String) = db.query_row(
            "SELECT json_extract(payload_json,'$.asked_by'),
                    json_extract(payload_json,'$.supersedes[0]')
             FROM runtime_events WHERE task_id='fixture' AND type='USER_QUESTION_REQUESTED'
               AND json_extract(payload_json,'$.question_id')=?",
            [&new], |row| Ok((row.get(0)?,row.get(1)?)),
        )?;
        assert_eq!(now, ("coordinator".to_owned(), old));
        let retained_option = "Keep the worktree and continue";
        assert!(crate::lifecycle::waits::answer_tx(db, "fixture", &new, retained_option,
            "text", None).is_err());
        assert!(crate::lifecycle::waits::answer_selected_tx(db, "fixture", &new,
            retained_option, "elicitation", None, Some(0))?);
        Ok(())
    }).unwrap();
    assert_eq!(fs::read_to_string(source.path().join("alpha.txt")).unwrap(), "preserved work\n");
}

// Included in assignments::tests. The wait uses real copy custody and the normal
// disposition route; no engine or owner action is needed while its volume is absent.
fn held_planning_copy() -> (Fixture, Store, PathBuf, PathBuf, ExecutionCheckout) {
    let fixture = Fixture::new();
    let (store, trees, owner) = setup(&fixture);
    select_ordinary(&store, &["a1"]);
    let copy = provision(&store, "fixture", &owner, "a1", &trees).unwrap();
    fs::write(
        copy.path().join("alpha.txt"),
        "unaccepted work stays in custody\n",
    )
    .unwrap();
    settle(&store, "a1");
    store
        .write(|db| {
            db.execute(
                "UPDATE runtime_nodes SET status='cancelled',result_json=NULL
            WHERE assignment_ref='a1'",
                [],
            )?;
            event_tx(
                db,
                "fixture",
                "AUTOMATIC_RESUMED",
                json!({"evidence":{"strategy":"consult"}}),
            )?;
            Ok(())
        })
        .unwrap();
    set_task_state(&store, "PLANNING");
    let moved = fixture.0.join("unmounted");
    fs::rename(&trees, &moved).unwrap();
    let held = store
        .write(|db| hold_submission_tx(db, "fixture"))
        .unwrap()
        .unwrap();
    assert_eq!(held["recorded"], false);
    assert_eq!(held["question_id"], serde_json::Value::Null);
    (fixture, store, trees, moved, copy)
}

#[test]
fn held_plan_lists_only_copies_still_blocking_after_disposition() {
    let fixture = Fixture::new();
    let (store, owner, completed) = busy_sprint_copy(&fixture, false, false);
    assert_eq!(
        integrate_ready(&store, "fixture", &owner)
            .unwrap_err()
            .code(),
        "assignment_worktree_target_busy"
    );
    let trees = fixture.0.join("worktrees");
    let removable = fixture.0.join("removable");
    let absent = fixture.0.join("unmounted");
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&removable)
        .unwrap();
    for (assignment, file, base) in [
        ("retired", "alpha.txt", &trees),
        ("blocked", "beta.txt", &removable),
    ] {
        store
            .write(|db| {
                db.execute(
                    "INSERT INTO runtime_nodes VALUES ('fixture',1,?,'worker-backend-dev',
                     'Work','[]',?,'execution','running',?,NULL)",
                    (assignment, json!([file]).to_string(), assignment),
                )?;
                Ok(())
            })
            .unwrap();
        select_ordinary(&store, &[assignment]);
        let copy = provision(&store, "fixture", &owner, assignment, base).unwrap();
        fs::write(copy.path().join(file), "unaccepted change\n").unwrap();
        settle(&store, assignment);
        store
            .write(|db| {
                db.execute(
                    "UPDATE runtime_nodes SET status='cancelled',result_json=NULL
                     WHERE task_id='fixture' AND assignment_ref=?",
                    [assignment],
                )?;
                Ok(())
            })
            .unwrap();
    }
    set_task_state(&store, "PLANNING");
    fs::rename(&removable, &absent).unwrap();
    let held = store
        .write(|db| hold_submission_tx(db, "fixture"))
        .unwrap()
        .unwrap();
    let blockers = json!([{"assignment_ref":"blocked","revision":1,"checkout_state":"bound"}]);
    assert_eq!(held["blocked_worktrees"], blockers);
    assert!(store.write(|db| planning_wait_tx(db, "fixture")).unwrap());
    let waits = events_of(&store, "PLAN_SUBMISSION_HELD");
    assert_eq!(waits.len(), 1);
    assert_eq!(waits[0]["blocked_worktrees"], blockers);
    let retired = events_of(&store, "ASSIGNMENT_WORKTREE_RETIRED");
    assert_eq!(retired.len(), 1);
    assert_eq!(retired[0]["assignment_ref"], "retired");
    fs::rename(&absent, &removable).unwrap();
    assert!(!store.write(|db| planning_wait_tx(db, "fixture")).unwrap());
    assert_eq!(events_of(&store, "PLAN_SUBMISSION_WAIT_SETTLED").len(), 1);
    assert!(store
        .read(|db| busy_transfer::kept_on(db, "fixture", Some("a1")))
        .unwrap());
    assert!(completed.path().exists());
    assert_eq!(questions(&store), 0);
}

#[test]
fn held_plan_waits_without_no_progress_recovery_and_resumes_after_copy_settlement() {
    use crate::lifecycle::automatic;
    let (_fixture, store, trees, moved, copy) = held_planning_copy();
    for _ in 0..5 {
        store
            .write(|db| {
                event_tx(
                    db,
                    "fixture",
                    "NATIVE_COORDINATOR_CONTINUED",
                    json!({"state":"PLANNING"}),
                )?;
                assert!(planning_wait_pending(db, "fixture")?);
                assert_eq!(automatic::coordinator_continuations(db, "fixture")?, 0);
                assert!(!automatic::consultation_dead_end_tx(db, "fixture")?);
                assert!(planning_wait_tx(db, "fixture")?);
                Ok(())
            })
            .unwrap();
    }
    assert_eq!(events_of(&store, "PLAN_SUBMISSION_HELD").len(), 1);
    assert!(events_of(&store, "CONSULTATION_NO_PLAN").is_empty());
    assert_eq!(questions(&store), 0);
    fs::rename(&moved, &trees).unwrap();
    store
        .write(|db| {
            assert!(!planning_wait_tx(db, "fixture")?);
            assert!(!planning_wait_pending(db, "fixture")?);
            assert_eq!(automatic::coordinator_continuations(db, "fixture")?, 0);
            assert!(!automatic::consultation_dead_end_tx(db, "fixture")?);
            assert!(hold_submission_tx(db, "fixture")?.is_none());
            Ok(())
        })
        .unwrap();
    assert_eq!(events_of(&store, "PLAN_SUBMISSION_WAIT_SETTLED").len(), 1);
    assert_eq!(
        fs::read(copy.path().join("alpha.txt")).unwrap(),
        b"unaccepted work stays in custody\n"
    );
    assert_eq!(questions(&store), 0);
    // The wait does not disable the ordinary limit for later real no-progress turns.
    store
        .write(|db| {
            for _ in 0..3 {
                event_tx(
                    db,
                    "fixture",
                    "NATIVE_COORDINATOR_CONTINUED",
                    json!({"state":"PLANNING"}),
                )?;
            }
            assert_eq!(automatic::coordinator_continuations(db, "fixture")?, 3);
            Ok(())
        })
        .unwrap();
}

#[test]
fn held_plan_wait_is_bound_to_its_owner_revision_and_planning_state() {
    let (_fixture, store, trees, moved, _copy) = held_planning_copy();
    store
        .write(|db| {
            assert!(planning_wait_pending(db, "fixture")?);
            db.execute(
                "UPDATE runtime_tasks SET state='PAUSED' WHERE task_id='fixture'",
                [],
            )?;
            assert!(!planning_wait_tx(db, "fixture")?);
            db.execute(
                "UPDATE runtime_tasks SET state='PLANNING',revision=2 WHERE task_id='fixture'",
                [],
            )?;
            assert!(!planning_wait_pending(db, "fixture")?);
            db.execute(
                "UPDATE runtime_tasks SET revision=1 WHERE task_id='fixture'",
                [],
            )?;
            db.execute(
                "UPDATE task_owners SET epoch=epoch+1 WHERE task_id='fixture'",
                [],
            )?;
            assert!(!planning_wait_pending(db, "fixture")?);
            Ok(())
        })
        .unwrap();
    assert!(events_of(&store, "PLAN_SUBMISSION_WAIT_SETTLED").is_empty());
    assert_eq!(questions(&store), 0);
    fs::rename(&moved, &trees).unwrap();
}

#[test]
fn held_plan_settlement_keeps_lost_work_in_the_fresh_coordinator_capsule() {
    let (_fixture, store, trees, moved, copy) = held_planning_copy();
    store
        .write(|db| {
            db.execute(
                "UPDATE runtime_nodes SET status='completed',result_json='{}'
            WHERE assignment_ref='a1'",
                [],
            )?;
            Ok(())
        })
        .unwrap();
    fs::rename(&moved, &trees).unwrap();
    let root = store.key().checkout_root().to_owned();
    git(
        &root,
        &[
            "worktree",
            "remove",
            "--force",
            copy.path().to_str().unwrap(),
        ],
    );
    store
        .write(|db| {
            assert!(!planning_wait_tx(db, "fixture")?);
            assert!(!planning_wait_tx(db, "fixture")?);
            assert!(hold_submission_tx(db, "fixture")?.is_none());
            Ok(())
        })
        .unwrap();
    let settled = events_of(&store, "PLAN_SUBMISSION_WAIT_SETTLED");
    assert_eq!(settled.len(), 1);
    assert_eq!(settled[0]["reason"], "assignment_work_lost");
    let result = &settled[0]["submission_result"];
    assert_eq!(result["recorded"], false);
    assert_eq!(result["lost_work"][0]["assignment_ref"], "a1");
    assert!(result["message"]
        .as_str()
        .unwrap()
        .contains("Plan that work again"));
    let capsule = store
        .read(|db| crate::recovery_context::snapshot(db, "fixture"))
        .unwrap();
    let decision = capsule["retained_decisions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["type"] == "PLAN_SUBMISSION_WAIT_SETTLED")
        .unwrap();
    assert_eq!(
        decision["payload"]["submission_result"]["lost_work"][0]["assignment_ref"],
        "a1"
    );
    assert_eq!(questions(&store), 0);
}

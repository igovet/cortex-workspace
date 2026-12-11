fn plan_paths(store: &Store) -> Vec<(String, String, std::path::PathBuf)> {
    store
        .read(|db| {
            let mut statement = db.prepare(
                "SELECT assignment_ref,state,json_extract(plan_json,'$.path') FROM assignment_worktrees
                 WHERE task_id='fixture' ORDER BY rowid",
            )?;
            let rows = statement
                .query_map([], |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        std::path::PathBuf::from(row.get::<_, String>(2)?),
                    ))
                })?
                .collect::<Result<Vec<_>, _>>()?;
            Ok(rows)
        })
        .unwrap()
}

// A plan submitted while the owner's hand-removed copy is still recorded as bound used to be
// refused with `worktree_unavailable` (observing the missing folder failed). The runtime now
// closes the record before judging the plan.
#[test]
fn a_plan_is_not_refused_over_a_bound_copy_the_owner_removed_by_hand() {
    let fixture = Fixture::new();
    let (store, trees, owner) = setup(&fixture);
    let a = provision(&store, "fixture", &owner, "a1", &trees).unwrap();
    let plan = a.worktree.clone().unwrap();
    store
        .write(|db| {
            db.execute(
                "UPDATE runtime_nodes SET status='cancelled',result_json=NULL WHERE assignment_ref='a1'",
                [],
            )?;
            // The worker's process ended and its capacity was released, as in the live task.
            db.execute(
                "INSERT INTO delegation_provisioning
                 (idempotency_key,task_id,attempt_id,role_id,step,status,owner_epoch,created_at,updated_at)
                 VALUES ('a1','fixture','attempt-a1','worker-backend-dev','ready','terminated',1,'now','now')",
                [],
            )?;
            db.execute(
                "INSERT INTO capacity_reservations VALUES
                 ('attempt-a1','fixture','fixture','a1','attempt-a1','worker','released','now','now','process_exited')",
                [],
            )?;
            Ok(())
        })
        .unwrap();
    set_task_state(&store, "PLANNING");
    fs::remove_dir_all(&plan.path).unwrap();
    let held = store.write(|db| hold_submission_tx(db, "fixture")).unwrap();
    assert!(held.is_none(), "{held:?}");
    let retired = removal_events(&store, "ASSIGNMENT_WORKTREE_RETIRED");
    assert_eq!(retired.len(), 1);
    assert_eq!(retired[0]["reason"], "removed_outside_cortex_no_unique_work");
    assert_eq!(retired[0]["closed_by"], "runtime");
    assert!(!store.read(|db| unsettled(db, "fixture")).unwrap());
    // The same call again, and the later cleanup pass, have nothing left to settle.
    assert!(store
        .write(|db| hold_submission_tx(db, "fixture"))
        .unwrap()
        .is_none());
    let report = cleanup::reconcile(&store, Some(&trees)).unwrap();
    assert_eq!(report.pruned, 1, "{:?}", report.retained);
    assert!(!branch_exists(store.key().checkout_root(), &plan.branch));
}

// A record still "creating" whose folder is absent can hold no work: it is abandoned.
#[test]
fn a_creating_record_whose_folder_is_absent_is_abandoned_by_the_runtime() {
    let fixture = Fixture::new();
    let (store, trees, owner) = setup(&fixture);
    store
        .write(|db| {
            db.execute_batch(
                "CREATE TRIGGER interrupt_witness BEFORE UPDATE OF witness_json ON assignment_worktrees
                 BEGIN SELECT RAISE(ABORT,'interrupt witness'); END;",
            )?;
            Ok(())
        })
        .unwrap();
    assert!(provision(&store, "fixture", &owner, "a1", &trees).is_err());
    let rows = plan_paths(&store);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].1, "provisioning");
    // While the folder exists the record is not trusted and not closed.
    set_task_state(&store, "PLANNING");
    let held = store.write(|db| hold_submission_tx(db, "fixture")).unwrap();
    assert!(held.is_some());
    fs::remove_dir_all(&rows[0].2).unwrap();
    let held = store.write(|db| hold_submission_tx(db, "fixture")).unwrap();
    assert!(held.is_none(), "{held:?}");
    let retired = removal_events(&store, "ASSIGNMENT_WORKTREE_RETIRED");
    assert_eq!(retired.len(), 1);
    assert_eq!(
        retired[0]["reason"],
        "creation_never_completed_folder_absent"
    );
}

// The cleanup pass never closes work accepted from a copy on the strength of a missing
// folder; only the plan judgment does, recording the loss for the coordinator.
#[test]
fn a_missing_copy_with_an_accepted_result_is_not_closed_by_the_runtime() {
    let fixture = Fixture::new();
    let (store, trees, owner) = setup(&fixture);
    let a = provision(&store, "fixture", &owner, "a1", &trees).unwrap();
    let _peer = provision(&store, "fixture", &owner, "a2", &trees).unwrap();
    settle(&store, "a2");
    let plan = a.worktree.clone().unwrap();
    fs::write(a.path().join("alpha.txt"), "changed alpha\n").unwrap();
    settle(&store, "a1");
    set_task_state(&store, "PLANNING");
    fs::remove_dir_all(&plan.path).unwrap();
    let closed = store
        .write(|db| missing::close_missing_tx(db, "fixture"))
        .unwrap();
    assert_eq!(closed, 0);
    assert!(removal_events(&store, "ASSIGNMENT_WORKTREE_RETIRED").is_empty());
}

// A paused task needs its copies to resume; nothing is closed under it.
#[test]
fn a_paused_task_keeps_its_missing_copy_record() {
    let fixture = Fixture::new();
    let (store, trees, owner) = setup(&fixture);
    let a = provision(&store, "fixture", &owner, "a1", &trees).unwrap();
    let plan = a.worktree.clone().unwrap();
    set_task_state(&store, "PAUSED");
    fs::remove_dir_all(&plan.path).unwrap();
    assert_eq!(store.write(|db| missing::close_missing_all(db)).unwrap(), 0);
}

/// The worker of `assignment` was cancelled and its process ended, as in the live tasks.
fn cancel_ended(store: &Store, assignment: &str) {
    let attempt = format!("attempt-{assignment}");
    store
        .write(|db| {
            db.execute(
                "UPDATE runtime_nodes SET status='cancelled',result_json=NULL WHERE assignment_ref=?",
                [assignment],
            )?;
            db.execute(
                "INSERT INTO delegation_provisioning
                 (idempotency_key,task_id,attempt_id,role_id,step,status,owner_epoch,created_at,updated_at)
                 VALUES (?,'fixture',?,'worker-backend-dev','ready','terminated',1,'now','now')",
                (assignment, &attempt),
            )?;
            db.execute(
                "INSERT INTO capacity_reservations VALUES
                 (?,'fixture','fixture',?,?,'worker','released','now','now','process_exited')",
                (&attempt, assignment, &attempt),
            )?;
            Ok(())
        })
        .unwrap();
}

fn witness_admin(store: &Store, assignment: &str) -> PathBuf {
    store
        .read(|db| {
            Ok(db.query_row(
                "SELECT json_extract(witness_json,'$.admin') FROM assignment_worktrees
                 WHERE task_id='fixture' AND assignment_ref=?",
                [assignment],
                |r| r.get::<_, String>(0),
            )?)
        })
        .map(PathBuf::from)
        .unwrap()
}

// Live state 1: a cancelled node's bound copy whose folder, Git registration and branch the
// owner removed by hand, with an earlier scoped checkout decision requested for it. Observing
// the copy refused the plan with `worktree_unavailable`; the coordinator then asked the owner
// to repair the record. The runtime now closes the record and the plan goes on.
#[test]
fn live_case_a_removed_copy_with_its_branch_and_registration_never_refuses_the_plan() {
    let fixture = Fixture::new();
    let (store, trees, owner) = setup(&fixture);
    let a = provision(&store, "fixture", &owner, "a1", &trees).unwrap();
    let plan = a.worktree.clone().unwrap();
    cancel_ended(&store, "a1");
    set_task_state(&store, "PLANNING");
    let root = store.key().checkout_root().to_owned();
    git(&root, &["worktree", "remove", "--force", plan.path.to_str().unwrap()]);
    git(&root, &["branch", "-D", &plan.branch]);
    // The cause: observing the copy fails, and that failure used to reach the coordinator.
    let observed = store.write(|db| {
        disposition::ask_tx(db, "fixture", "a1", "native_continuation_unavailable")
    });
    assert_eq!(observed.unwrap_err().code(), "worktree_unavailable");
    let held = store.write(|db| hold_submission_tx(db, "fixture")).unwrap();
    assert!(held.is_none(), "{held:?}");
    let retired = removal_events(&store, "ASSIGNMENT_WORKTREE_RETIRED");
    assert_eq!(retired.len(), 1);
    assert_eq!(retired[0]["reason"], missing::REMOVED_BY_HAND);
    assert!(removal_events(&store, missing::WORK_LOST).is_empty());
    assert!(!store.read(|db| unsettled(db, "fixture")).unwrap());
}

// Live state 2: a record still "creating" (its outcome recorded uncertain) and a bound record
// the cleanup pass already removed (folder and branch gone, no retirement), both of cancelled
// nodes without a worker record. The plan was held with "Resolve the retained assignment
// worktrees"; the runtime now settles both records and accepts the plan.
#[test]
fn live_case_a_creating_and_a_removed_record_are_settled_before_the_plan() {
    let fixture = Fixture::new();
    let (store, trees, owner) = setup(&fixture);
    let a = provision(&store, "fixture", &owner, "a1", &trees).unwrap();
    let plan = a.worktree.clone().unwrap();
    store
        .write(|db| {
            db.execute_batch(
                "CREATE TRIGGER interrupt_witness BEFORE UPDATE OF witness_json ON assignment_worktrees
                 BEGIN SELECT RAISE(ABORT,'interrupt witness'); END;",
            )?;
            Ok(())
        })
        .unwrap();
    assert!(provision(&store, "fixture", &owner, "a2", &trees).is_err());
    store
        .write(|db| {
            db.execute_batch("DROP TRIGGER interrupt_witness;")?;
            db.execute(
                "UPDATE runtime_nodes SET status='cancelled',result_json=NULL WHERE assignment_ref IN ('a1','a2')",
                [],
            )?;
            event_tx(db, "fixture", "ASSIGNMENT_WORKTREE_PROVISIONING_UNCERTAIN", json!({
                "assignment_ref":"a2","revision":1,"current_revision":1,
                "reason":"assignment_worktree_outcome_unknown",
            }))?;
            event_tx(db, "fixture", "ASSIGNMENT_WORKTREE_REMOVED", json!({
                "assignment_ref":"a1","revision":1,"checkout_id":plan.id,"path":plan.path,
                "branch":plan.branch,"branch_deleted":true,"directory_missing":true,
            }))?;
            Ok(())
        })
        .unwrap();
    let rows = plan_paths(&store);
    let creating = rows.iter().find(|row| row.0 == "a2").unwrap();
    assert_eq!(creating.1, "provisioning");
    let root = store.key().checkout_root().to_owned();
    git(&root, &["worktree", "remove", "--force", plan.path.to_str().unwrap()]);
    git(&root, &["branch", "-D", &plan.branch]);
    if creating.2.exists() {
        fs::remove_dir_all(&creating.2).unwrap();
    }
    git(&root, &["worktree", "prune"]);
    set_task_state(&store, "PLANNING");
    let held = store.write(|db| hold_submission_tx(db, "fixture")).unwrap();
    assert!(held.is_none(), "{held:?}");
    let mut reasons: Vec<String> = removal_events(&store, "ASSIGNMENT_WORKTREE_RETIRED")
        .iter()
        .map(|event| event["reason"].as_str().unwrap().to_owned())
        .collect();
    reasons.sort();
    assert_eq!(reasons, [missing::NEVER_CREATED, missing::REMOVED_BY_HAND]);
    assert!(!store.read(|db| unsettled(db, "fixture")).unwrap());
}

// A copy removed after the runtime accepted its result but before integration: the work is
// gone. The record is closed, the loss is recorded on the task and the plan reply tells the
// coordinator to plan that node's work again, once; the owner is not asked. The branch stays.
#[test]
fn accepted_work_in_a_removed_copy_is_recorded_lost_for_the_coordinator() {
    let fixture = Fixture::new();
    let (store, trees, owner) = setup(&fixture);
    let a = provision(&store, "fixture", &owner, "a1", &trees).unwrap();
    let plan = a.worktree.clone().unwrap();
    fs::write(a.path().join("alpha.txt"), "changed alpha\n").unwrap();
    settle(&store, "a1");
    set_task_state(&store, "PLANNING");
    let root = store.key().checkout_root().to_owned();
    git(&root, &["worktree", "remove", "--force", plan.path.to_str().unwrap()]);
    let held = store
        .write(|db| hold_submission_tx(db, "fixture"))
        .unwrap()
        .unwrap();
    assert_eq!(held["recorded"], false);
    assert_eq!(held["reason"], "assignment_work_lost");
    assert_eq!(held["lost_work"][0]["node"], "first");
    assert_eq!(held["lost_work"][0]["assignment_ref"], "a1");
    assert!(!held["message"].as_str().unwrap().contains("Resolve"));
    let retired = removal_events(&store, "ASSIGNMENT_WORKTREE_RETIRED");
    assert_eq!(retired.len(), 1);
    assert_eq!(retired[0]["reason"], missing::ACCEPTED_WORK_LOST);
    assert_eq!(removal_events(&store, missing::WORK_LOST).len(), 1);
    assert!(store
        .write(|db| hold_submission_tx(db, "fixture"))
        .unwrap()
        .is_none());
    assert!(branch_exists(&root, &plan.branch));
}

// A folder still on disk whose Git registration was removed (for example by
// `git worktree prune` after its admin directory was deleted) cannot be observed. The record
// is closed, the folder is left exactly where it is, and the cleanup pass never removes it.
#[test]
fn an_unregistered_copy_is_closed_and_its_folder_left_in_place() {
    let fixture = Fixture::new();
    let (store, trees, owner) = setup(&fixture);
    let a = provision(&store, "fixture", &owner, "a1", &trees).unwrap();
    let plan = a.worktree.clone().unwrap();
    fs::write(a.path().join("alpha.txt"), "unaccepted alpha\n").unwrap();
    cancel_ended(&store, "a1");
    set_task_state(&store, "PLANNING");
    fs::remove_dir_all(witness_admin(&store, "a1")).unwrap();
    let held = store.write(|db| hold_submission_tx(db, "fixture")).unwrap();
    assert!(held.is_none(), "{held:?}");
    let retired = removal_events(&store, "ASSIGNMENT_WORKTREE_RETIRED");
    assert_eq!(retired.len(), 1);
    assert_eq!(retired[0]["reason"], missing::UNREGISTERED);
    assert_eq!(retired[0]["folder_left_in_place"], true);
    cleanup::reconcile(&store, Some(&trees)).unwrap();
    assert_eq!(
        fs::read(plan.path.join("alpha.txt")).unwrap(),
        b"unaccepted alpha\n"
    );
}

// A copy whose parent folder is absent (an unmounted volume) is not judged removed. The plan
// is held with a message saying the runtime keeps and re-checks the record; it is never
// refused with a code that tells the model the owner must repair it.
#[test]
fn a_copy_on_an_unreachable_volume_holds_the_plan_without_a_refusal() {
    let fixture = Fixture::new();
    let (store, trees, owner) = setup(&fixture);
    let a = provision(&store, "fixture", &owner, "a1", &trees).unwrap();
    let _ = a;
    cancel_ended(&store, "a1");
    set_task_state(&store, "PLANNING");
    let moved = fixture.0.join("unmounted");
    fs::rename(&trees, &moved).unwrap();
    let held = store
        .write(|db| hold_submission_tx(db, "fixture"))
        .unwrap()
        .unwrap();
    assert_eq!(held["recorded"], false);
    assert!(
        held["message"].as_str().unwrap().contains("cannot be observed"),
        "{held}"
    );
    assert!(removal_events(&store, "ASSIGNMENT_WORKTREE_RETIRED").is_empty());
    fs::rename(&moved, &trees).unwrap();
}

// The whole folder that held the task's copies was removed and Git's registration of the
// copy is gone too. The copy's parent is absent, which alone could be an unmounted volume;
// the project's Git directory is present and no longer registers the copy, so the record
// is stale. The runtime closes it and records why instead of refusing the plan.
#[test]
fn a_copy_whose_parent_folder_and_registration_are_gone_never_refuses_the_plan() {
    let fixture = Fixture::new();
    let (store, trees, owner) = setup(&fixture);
    let a = provision(&store, "fixture", &owner, "a1", &trees).unwrap();
    let plan = a.worktree.clone().unwrap();
    cancel_ended(&store, "a1");
    set_task_state(&store, "PLANNING");
    let admin = witness_admin(&store, "a1");
    let parent = plan.path.parent().unwrap().to_owned();
    // The registration alone is still present: an absent parent is not yet proof.
    fs::remove_dir_all(&parent).unwrap();
    assert_eq!(store.write(|db| missing::close_missing_tx(db, "fixture")).unwrap(), 0);
    git(store.key().checkout_root(), &["worktree", "prune"]);
    assert!(!admin.exists());
    store
        .write(|db| {
            event_tx(db, "fixture", "NATIVE_DRIVER_STOPPED",
                json!({"reason":"assignment_worktree_unsupported_patch"}))?;
            Ok(())
        })
        .unwrap();
    let held = store.write(|db| hold_submission_tx(db, "fixture")).unwrap();
    assert!(held.is_none(), "{held:?}");
    let retired = removal_events(&store, "ASSIGNMENT_WORKTREE_RETIRED");
    assert_eq!(retired.len(), 1);
    assert_eq!(retired[0]["reason"], missing::REMOVED_BY_HAND);
    let decided = removal_events(&store, "CHECKOUT_DISPOSITION_DECIDED_BY_RUNTIME");
    assert_eq!(decided.len(), 1);
    assert_eq!(decided[0]["decision"], "retire");
    assert!(!store.read(|db| unsettled(db, "fixture")).unwrap());
}

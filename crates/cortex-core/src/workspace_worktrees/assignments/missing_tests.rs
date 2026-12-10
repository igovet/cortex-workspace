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

// Work accepted from a copy is never closed on the strength of a missing folder.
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

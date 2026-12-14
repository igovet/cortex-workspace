// Included in `assignments::tests`. Copies the runtime settles itself: a completed copy
// whose transfer waits for an earlier member of the same sprint batch (the observed
// Android shell case), a failed attempt's copy, and declared build outputs.

const SHELL: &str = "apps/cortex-workspace-slint-android/src/phone.rs";

fn questions(store: &Store) -> i64 {
    store
        .read(|db| {
            Ok(db.query_row(
                "SELECT count(*) FROM pending_questions WHERE task_id='fixture'",
                [],
                |row| row.get(0),
            )?)
        })
        .unwrap()
}

/// The later member's `shell` node completed in its copy. The earlier member `peer`
/// is unreleased: its `settings` node runs and its `parity_phone` node, which writes
/// the Android app too, has not started. `phone_ready` makes `parity_phone` ready by
/// its dependencies; `sibling` gives this task a running writer on `other.txt`, which
/// `parity_phone` also writes.
fn busy_sprint_copy(
    fixture: &Fixture,
    phone_ready: bool,
    sibling: bool,
) -> (Store, ownership::OwnerEpoch, ExecutionCheckout) {
    let (store, trees, owner) = setup(fixture);
    let (_peer, mut batch) = sprint_pair(&store);
    batch["cohort"] = serde_json::Value::Null;
    batch["members"] = json!(["draft-two", "draft-one"]);
    store.write(|db| {
        for task in ["peer", "fixture"] {
            event_tx(db, task, "SPRINT_PARALLEL_ADMITTED", batch.clone())?;
        }
        db.execute("UPDATE runtime_nodes SET node_id='settings',scope_json=? WHERE assignment_ref='peer-a'",
            [json!(["crates/workspace-slint-ui/ui"]).to_string()])?;
        let dependencies = if phone_ready { json!([]) } else { json!(["settings"]) };
        db.execute("INSERT INTO runtime_nodes VALUES ('peer',1,'parity_phone','worker-backend-dev','Phone parity',
            ?,?,'execution','pending',NULL,NULL)",
            (dependencies.to_string(),
             json!(["crates/workspace-slint-ui/ui","apps/cortex-workspace-slint-android","other.txt"]).to_string()))?;
        db.execute("UPDATE runtime_nodes SET node_id='shell',scope_json=? WHERE assignment_ref='a1'",
            [json!(["apps/cortex-workspace-slint-android"]).to_string()])?;
        if sibling {
            db.execute("INSERT INTO runtime_nodes VALUES ('fixture',1,'docs','worker-backend-dev','Docs',
                '[]',?,'execution','running',NULL,NULL)", [json!(["other.txt"]).to_string()])?;
        }
        event_tx(db, "fixture", "ASSIGNMENT_WORKTREE_SELECTED", json!({
            "assignment_ref":"a1","revision":1,"ordinary_isolation":true,"sprint_dirty_batch":"batch",
        }))?;
        Ok(())
    }).unwrap();
    let copy = provision(&store, "fixture", &owner, "a1", &trees).unwrap();
    fs::create_dir_all(copy.path().join(SHELL).parent().unwrap()).unwrap();
    fs::write(copy.path().join(SHELL), "phone shell\n").unwrap();
    settle(&store, "a1");
    (store, owner, copy)
}

#[test]
fn a_copy_waiting_only_for_a_busy_destination_keeps_its_transfer_without_an_owner_question() {
    let fixture = Fixture::new();
    let (store, owner, copy) = busy_sprint_copy(&fixture, false, false);
    let root = store.key().checkout_root().to_owned();
    assert_eq!(
        integrate_ready(&store, "fixture", &owner).unwrap_err().code(),
        "assignment_worktree_target_busy"
    );
    let deferred = events_of(&store, "ASSIGNMENT_WORKTREE_INTEGRATION_DEFERRED");
    assert_eq!(deferred.last().unwrap()["destination_holders"], json!(["peer"]));

    // Another node failed: the task returns to its coordinator, which submits a plan.
    // A stale stop reason from earlier work must not turn the wait into a question.
    set_task_state(&store, "PLANNING");
    store
        .write(|db| {
            event_tx(db, "fixture", "NATIVE_DRIVER_STOPPED",
                json!({"reason":"assignment_worktree_unsupported_patch"}))?;
            Ok(())
        })
        .unwrap();
    let held = store.write(|db| hold_submission_tx(db, "fixture")).unwrap();
    assert!(held.is_none(), "the plan is judged: {held:?}");
    assert_eq!(questions(&store), 0);
    assert!(events_of(&store, "ASSIGNMENT_WORKTREE_CONSULTATION_REQUESTED").is_empty());
    let kept = events_of(&store, busy_transfer::KEPT);
    assert_eq!(kept.len(), 1);
    assert_eq!(kept[0]["decided_by"], "runtime");
    assert_eq!(kept[0]["outcome"], "transfer_required");
    assert_eq!(kept[0]["destination_holders"], json!(["peer"]));
    // A second submission reuses the record.
    assert!(store.write(|db| hold_submission_tx(db, "fixture")).unwrap().is_none());
    assert_eq!(events_of(&store, busy_transfer::KEPT).len(), 1);
    store
        .read(|db| {
            assert!(!pending_disposition(db, "fixture")?);
            assert!(!required_disposition(db, "fixture")?);
            let summary = busy_transfer::planning_summary(db, "fixture")?;
            assert_eq!(summary.len(), 1);
            assert_eq!(summary[0]["node"], "shell");
            assert_eq!(summary[0]["status"], "transfer_pending");
            Ok(())
        })
        .unwrap();

    // The new plan runs. Work overlapping the copy waits for its transfer; other work does not.
    store.write(|db| {
        db.execute("UPDATE runtime_tasks SET revision=2,state='EXECUTING' WHERE task_id='fixture'", [])?;
        event_tx(db, "fixture", "PLAN_ACCEPTED", json!({"revision":2}))?;
        for (node, scope) in [("independent", json!(["beta.txt"])),
                              ("qualify", json!(["apps/cortex-workspace-slint-android"]))] {
            db.execute("INSERT INTO runtime_nodes VALUES ('fixture',2,?,'worker-backend-dev','Work',
                '[]',?,'execution','pending',NULL,NULL)", (node, scope.to_string()))?;
        }
        Ok(())
    }).unwrap();
    store
        .read(|db| {
            assert!(!pending_dependencies(db, "fixture", 2, "independent")?);
            assert!(pending_dependencies(db, "fixture", 2, "qualify")?);
            Ok(())
        })
        .unwrap();
    assert_eq!(
        integrate_ready(&store, "fixture", &owner).unwrap_err().code(),
        "assignment_worktree_target_busy"
    );
    assert!(!root.join(SHELL).exists());
    assert_eq!(questions(&store), 0);

    // The earlier member releases its writers: the transfer lands on the next pass.
    store
        .write(|db| {
            event_tx(db, "peer", "SPRINT_PARALLEL_WRITER_RELEASED",
                json!({"batch_id":"batch","draft_id":"draft-two"}))?;
            Ok(())
        })
        .unwrap();
    integrate_ready(&store, "fixture", &owner).unwrap();
    assert_eq!(fs::read(root.join(SHELL)).unwrap(), b"phone shell\n");
    assert!(!copy.path().exists(), "the transferred copy is removed");
    store
        .read(|db| {
            require_integrated(db, "fixture")?;
            assert!(!pending_dependencies(db, "fixture", 2, "qualify")?);
            assert!(busy_transfer::planning_summary(db, "fixture")?.is_empty());
            Ok(())
        })
        .unwrap();
    assert_eq!(questions(&store), 0);
}

#[test]
fn a_kept_transfer_that_meets_a_real_refusal_is_kept_separately_by_the_runtime() {
    let fixture = Fixture::new();
    let (store, owner, _copy) = busy_sprint_copy(&fixture, false, false);
    assert!(integrate_ready(&store, "fixture", &owner).is_err());
    set_task_state(&store, "PLANNING");
    assert!(store.write(|db| hold_submission_tx(db, "fixture")).unwrap().is_none());
    store
        .write(|db| {
            assert!(busy_transfer::kept_on(db, "fixture", Some("a1"))?);
            busy_transfer::record_refusal(db, "fixture", "a1", "assignment_worktree_conflict")?;
            assert!(!busy_transfer::kept_on(db, "fixture", Some("a1"))?);
            Ok(())
        })
        .unwrap();
    // No longer kept: the runtime keeps the copy separately itself, records why and
    // judges the plan; no consultation and no owner question.
    let held = store.write(|db| hold_submission_tx(db, "fixture")).unwrap();
    assert!(held.is_none(), "{held:?}");
    assert!(events_of(&store, "ASSIGNMENT_WORKTREE_CONSULTATION_REQUESTED").is_empty());
    let decided = events_of(&store, "CHECKOUT_DISPOSITION_DECIDED_BY_RUNTIME");
    assert_eq!(decided.len(), 1);
    assert_eq!(decided[0]["decision"], "preserve_separate");
    assert_eq!(questions(&store), 0);
    assert!(store.read(|db| busy_transfer::planning_summary(db, "fixture")).unwrap()
        .iter().any(|entry| entry["status"] == "kept_separately"));
}

#[test]
fn an_earlier_member_waiting_for_this_task_does_not_deadlock_the_transfer() {
    let fixture = Fixture::new();
    // `parity_phone` is ready but its claim waits for this task's running `docs` writer,
    // while this task's completed copy would wait for `parity_phone`.
    let (store, owner, _copy) = busy_sprint_copy(&fixture, true, true);
    let root = store.key().checkout_root().to_owned();
    store
        .read(|db| {
            let conflict = crate::scheduler::policy::write_conflict(db, "peer")?.unwrap();
            assert_eq!(conflict["node"], "parity_phone");
            assert_eq!(conflict["holder_task"], "fixture");
            Ok(())
        })
        .unwrap();
    integrate_ready(&store, "fixture", &owner).unwrap();
    assert_eq!(fs::read(root.join(SHELL)).unwrap(), b"phone shell\n");
    let resolved = events_of(&store, "ASSIGNMENT_WORKTREE_WAIT_CYCLE_RESOLVED");
    assert_eq!(resolved.len(), 1);
    assert_eq!(resolved[0]["holder"], "peer");
    assert_eq!(questions(&store), 0);
}

#[test]
fn a_failed_attempts_copy_is_kept_separately_without_an_owner_question() {
    let fixture = Fixture::new();
    let (store, trees, owner) = setup(&fixture);
    select_ordinary(&store, &["a1"]);
    let copy = provision(&store, "fixture", &owner, "a1", &trees).unwrap();
    let plan = copy.worktree.clone().unwrap();
    fs::write(copy.path().join("alpha.txt"), "first emulator attempt\n").unwrap();
    settle(&store, "a1");
    store
        .write(|db| {
            db.execute(
                "UPDATE runtime_nodes SET status='failed',result_json=NULL WHERE assignment_ref='a1'",
                [],
            )?;
            db.execute(
                "UPDATE runtime_nodes SET status='cancelled',result_json=NULL WHERE task_id='fixture' AND assignment_ref IS NOT 'a1'",
                [],
            )?;
            Ok(())
        })
        .unwrap();
    set_task_state(&store, "PLANNING");
    let held = store.write(|db| hold_submission_tx(db, "fixture")).unwrap();
    assert!(held.is_none(), "the plan is judged: {held:?}");
    assert_eq!(questions(&store), 0);
    assert!(events_of(&store, "ASSIGNMENT_WORKTREE_CONSULTATION_REQUESTED").is_empty());
    let retired = events_of(&store, "ASSIGNMENT_WORKTREE_RETIRED");
    assert_eq!(retired.len(), 1);
    assert_eq!(retired[0]["reason"], busy_transfer::UNACCEPTED);
    assert_eq!(retired[0]["closed_by"], "runtime");
    assert_eq!(retired[0]["node_status"], "failed");
    // Non-destructive: the folder, its work and the branch stay, also after cleanup.
    let report = cleanup::reconcile(&store, Some(&trees)).unwrap();
    assert_eq!((report.removed, report.pruned), (0, 0), "{:?}", report.retained);
    assert_eq!(
        fs::read(plan.path.join("alpha.txt")).unwrap(),
        b"first emulator attempt\n"
    );
    assert!(branch_exists(store.key().checkout_root(), &plan.branch));
    assert_eq!(
        fs::read(store.key().checkout_root().join("alpha.txt")).unwrap(),
        b"base alpha\n"
    );
    store
        .read(|db| {
            assert_eq!(
                disposition::require_purge_safe(db, "fixture").unwrap_err().code(),
                "assignment_worktree_retained_checkout"
            );
            let summary = busy_transfer::planning_summary(db, "fixture")?;
            assert_eq!(summary.len(), 1);
            assert_eq!(summary[0]["status"], "kept_separately");
            assert_eq!(summary[0]["path"], plan.path.to_str().unwrap());
            Ok(())
        })
        .unwrap();
}

#[test]
fn cancelled_rebound_checkpoint_does_not_block_a_plan_or_lose_a_completed_transfer() {
    assert_cancelled_rebound_checkpoint_settles(json!({
        "revision":1,"node":"second","previous_assignment":"checkpoint-successor",
        "failure_class":"dependency_checkpoint"
    }), true);
}

#[test]
fn cancelled_dependency_checkpoint_event_settles_without_blocking_a_completed_transfer() {
    // This is the event emitted by waits::dependency when it clears the node's
    // assignment, including for a copy rebound from an earlier checkpoint.
    assert_cancelled_rebound_checkpoint_settles(json!({
        "revision":1,"node":"second","assignment_ref":"checkpoint-successor",
        "reason":"dependency_checkpoint","wait_id":"dependency-wait"
    }), true);
}

#[test]
fn cancelled_checkpoint_cannot_use_an_ambiguous_or_unrelated_retry() {
    for retry in [
        json!({"revision":1,"node":"second","assignment_ref":"checkpoint-successor",
            "reason":"some_other_retry"}),
        json!({"revision":1,"node":"second","assignment_ref":"checkpoint-successor",
            "previous_assignment":"another-assignment","reason":"dependency_checkpoint"}),
        json!({"revision":2,"node":"second","assignment_ref":"checkpoint-successor",
            "reason":"dependency_checkpoint"}),
    ] {
        assert_cancelled_rebound_checkpoint_settles(retry, false);
    }
}

fn assert_cancelled_rebound_checkpoint_settles(retry: serde_json::Value, should_settle: bool) {
    let fixture = Fixture::new();
    let (store, owner, completed) = busy_sprint_copy(&fixture, false, false);
    let trees = fixture.0.join("worktrees");
    store.write(|db| {
        db.execute("INSERT INTO runtime_nodes VALUES ('fixture',1,'second','worker-backend-dev','Work',
            '[]','[\"beta.txt\"]','execution','running','a2',NULL)", [])?;
        event_tx(db, "fixture", "ASSIGNMENT_CREATED", json!({
            "revision":1,"node":"second","assignment_ref":"a2"
        }))?;
        Ok(())
    }).unwrap();
    select_ordinary(&store, &["a2"]);
    let checkpoint = provision(&store, "fixture", &owner, "a2", &trees).unwrap();
    fs::write(checkpoint.path().join("beta.txt"), "unfinished checkpoint work\n").unwrap();
    settle(&store, "a2");
    let observed = checkpoint_observation(checkpoint.worktree.as_ref().unwrap()).unwrap();
    store.write(|db| {
        db.execute("UPDATE runtime_nodes SET assignment_ref='checkpoint-successor',status='running',result_json=NULL
            WHERE task_id='fixture' AND node_id='second'", [])?;
        event_tx(db, "fixture", "ASSIGNMENT_CREATED", json!({
            "revision":1,"node":"second","assignment_ref":"checkpoint-successor"
        }))?;
        rebind_checkpoint(db, "fixture", 1, "second", "a2", "checkpoint-successor", owner.epoch, &observed)
    }).unwrap();
    settle(&store, "checkpoint-successor");
    store.write(|db| {
        event_tx(db, "fixture", "ASSIGNMENT_RETRIED", retry.clone())?;
        db.execute("UPDATE runtime_nodes SET status='cancelled',assignment_ref=NULL,result_json=NULL
            WHERE task_id='fixture' AND node_id='second'", [])?;
        Ok(())
    }).unwrap();
    assert_eq!(integrate_ready(&store, "fixture", &owner).unwrap_err().code(),
        "assignment_worktree_target_busy");
    set_task_state(&store, "PLANNING");

    for _ in 0..2 {
        let held = store.write(|db| hold_submission_tx(db, "fixture")).unwrap();
        if !should_settle {
            assert!(held.is_some(), "an unbound retry cannot authorize settlement");
            assert!(events_of(&store, "ASSIGNMENT_WORKTREE_RETIRED").is_empty());
            assert_eq!(questions(&store), 0);
            assert!(checkpoint.path().exists());
            assert_eq!(events_of(&store, busy_transfer::KEPT).len(), 1);
            return;
        }
        assert!(held.is_none(), "runtime-owned copies must not block planning: {held:?}");
    }
    assert_eq!(questions(&store), 0);
    let retired = events_of(&store, "ASSIGNMENT_WORKTREE_RETIRED");
    assert_eq!(retired.len(), 1);
    assert_eq!(retired[0]["assignment_ref"], "checkpoint-successor");
    assert_eq!(retired[0]["reason"], busy_transfer::UNACCEPTED);
    assert_eq!(events_of(&store, busy_transfer::KEPT).len(), 1);
    assert_eq!(fs::read(checkpoint.path().join("beta.txt")).unwrap(), b"unfinished checkpoint work\n");
    assert!(!store.key().checkout_root().join(SHELL).exists());

    store.write(|db| {
        db.execute("UPDATE runtime_tasks SET revision=2,state='EXECUTING' WHERE task_id='fixture'", [])?;
        event_tx(db, "fixture", "PLAN_ACCEPTED", json!({"revision":2}))?;
        event_tx(db, "peer", "SPRINT_PARALLEL_WRITER_RELEASED",
            json!({"batch_id":"batch","draft_id":"draft-two"}))?;
        Ok(())
    }).unwrap();
    integrate_ready(&store, "fixture", &owner).unwrap();
    assert_eq!(fs::read(store.key().checkout_root().join(SHELL)).unwrap(), b"phone shell\n");
    assert!(!completed.path().exists());
    assert!(checkpoint.path().exists(), "cancelled work stays in custody");
    assert_eq!(questions(&store), 0);
}

/// A completed copy built an ignored package its result names.
fn declared_output_copy(
    fixture: &Fixture,
) -> (Store, PathBuf, ownership::OwnerEpoch, ExecutionCheckout) {
    let (store, trees, owner) = setup(fixture);
    let root = store.key().checkout_root().to_owned();
    fs::write(root.join(".gitignore"), "/.cortex-dev/\n/.workspace-build/\n").unwrap();
    git(&root, &["add", ".gitignore"]);
    git(&root, &["commit", "-qm", "Ignore build output"]);
    select_ordinary(&store, &["a1"]);
    let copy = provision(&store, "fixture", &owner, "a1", &trees).unwrap();
    fs::write(copy.path().join("alpha.txt"), "shell source\n").unwrap();
    fs::create_dir_all(copy.path().join(".workspace-build/slint-android")).unwrap();
    fs::write(copy.path().join(APK), b"fresh package").unwrap();
    settle(&store, "a1");
    store
        .write(|db| {
            db.execute(
                "UPDATE runtime_nodes SET result_json=? WHERE assignment_ref='a1'",
                [json!({"artifacts":[APK]}).to_string()],
            )?;
            Ok(())
        })
        .unwrap();
    (store, trees, owner, copy)
}

const APK: &str = ".workspace-build/slint-android/cortex-workspace-native-debug.apk";

#[test]
fn a_declared_ignored_output_is_copied_into_the_destination_by_the_runtime() {
    let fixture = Fixture::new();
    let (store, _trees, owner, copy) = declared_output_copy(&fixture);
    let root = store.key().checkout_root().to_owned();
    integrate_ready(&store, "fixture", &owner).unwrap();
    assert_eq!(fs::read(root.join("alpha.txt")).unwrap(), b"shell source\n");
    assert_eq!(fs::read(root.join(APK)).unwrap(), b"fresh package");
    let copied = events_of(&store, "ASSIGNMENT_WORKTREE_IGNORED_OUTPUT_COPIED");
    assert_eq!(copied.len(), 1);
    assert_eq!(copied[0]["path"], APK);
    assert!(copied[0]["replaced"].is_null());
    assert!(!copy.path().exists(), "the transferred copy is removed");
    assert_eq!(questions(&store), 0);

    // A later copy may replace the version the runtime itself wrote there.
    let trees = fixture.0.join("worktrees");
    select_ordinary(&store, &["a2"]);
    let again = provision(&store, "fixture", &owner, "a2", &trees).unwrap();
    fs::write(again.path().join("beta.txt"), "rebuilt\n").unwrap();
    fs::create_dir_all(again.path().join(".workspace-build/slint-android")).unwrap();
    fs::write(again.path().join(APK), b"rebuilt package").unwrap();
    settle(&store, "a2");
    store
        .write(|db| {
            db.execute(
                "UPDATE runtime_nodes SET result_json=? WHERE assignment_ref='a2'",
                [json!({"artifacts":[APK]}).to_string()],
            )?;
            Ok(())
        })
        .unwrap();
    integrate_ready(&store, "fixture", &owner).unwrap();
    assert_eq!(fs::read(root.join(APK)).unwrap(), b"rebuilt package");
    let copied = events_of(&store, "ASSIGNMENT_WORKTREE_IGNORED_OUTPUT_COPIED");
    assert_eq!(copied.len(), 2);
    assert!(copied[1]["replaced"].is_array());
}

#[test]
fn a_declared_output_that_conflicts_with_an_unknown_destination_file_is_kept_apart() {
    let fixture = Fixture::new();
    let (store, trees, owner, copy) = declared_output_copy(&fixture);
    let root = store.key().checkout_root().to_owned();
    fs::create_dir_all(root.join(".workspace-build/slint-android")).unwrap();
    fs::write(root.join(APK), b"owner package").unwrap();
    integrate_ready(&store, "fixture", &owner).unwrap();
    assert_eq!(fs::read(root.join("alpha.txt")).unwrap(), b"shell source\n");
    assert_eq!(fs::read(root.join(APK)).unwrap(), b"owner package");
    assert_eq!(fs::read(copy.path().join(APK)).unwrap(), b"fresh package");
    assert!(events_of(&store, "ASSIGNMENT_WORKTREE_IGNORED_OUTPUT_COPIED").is_empty());
    let retained = events_of(&store, "ASSIGNMENT_WORKTREE_IGNORED_RETAINED");
    assert_eq!(retained.len(), 1);
    assert!(retained[0]["keep_both"][APK].is_object());
    assert_eq!(questions(&store), 0);
    // Both versions stay: the copy holding the other one is not removed.
    let report = cleanup::reconcile(&store, Some(&trees)).unwrap();
    assert_eq!(report.removed, 0, "{:?}", report.retained);
    assert!(copy.path().join(APK).exists());
}

/// Observed `repair_native_header` case: a copy provisioned from a dirty checkout
/// carries the checkout's uncommitted files. Only the worker's own delta against that
/// seed is its work: unchanged seeded files outside the node's scope are neither
/// "outside scope" nor transferred (the checkout's newer edits stay), while a seeded
/// file the worker itself changed outside its scope is a real refusal.
#[test]
fn seeded_files_outside_the_scope_are_not_the_workers_changes() {
    for worker_touches_seed in [false, true] {
        let fixture = Fixture::new();
        let (store, trees, owner) = setup(&fixture);
        let root = store.key().checkout_root().to_owned();
        select_ordinary(&store, &["a1"]);
        fs::write(root.join("beta.txt"), "owner work in progress\n").unwrap();
        let copy = provision(&store, "fixture", &owner, "a1", &trees).unwrap();
        assert_eq!(
            fs::read(copy.path().join("beta.txt")).unwrap(),
            b"owner work in progress\n"
        );
        fs::write(copy.path().join("alpha.txt"), "header repaired\n").unwrap();
        if worker_touches_seed {
            fs::write(copy.path().join("beta.txt"), "worker edit outside scope\n").unwrap();
        }
        fs::write(root.join("beta.txt"), "owner moved on\n").unwrap();
        settle(&store, "a1");
        let result = integrate(&store, "fixture", &owner, "a1");
        if worker_touches_seed {
            assert_eq!(result.unwrap_err().code(), "assignment_worktree_outside_scope");
            assert_eq!(fs::read(root.join("alpha.txt")).unwrap(), b"base alpha\n");
        } else {
            result.unwrap();
            assert_eq!(fs::read(root.join("alpha.txt")).unwrap(), b"header repaired\n");
            let integrated = events_of(&store, "ASSIGNMENT_WORKTREE_INTEGRATED");
            assert_eq!(integrated[0]["paths"], json!(["alpha.txt"]));
        }
        assert_eq!(fs::read(root.join("beta.txt")).unwrap(), b"owner moved on\n");
    }
}

/// Owner store 2026-12-11: a completed copy changed a file an earlier, still-writing
/// sprint member holds (`SHELL`, in the peer's unstarted `parity_phone` scope) and a
/// file no other work holds (`NOTES`). The peer also runs a host command throughout.
const NOTES: &str = "docs/notes.md";

fn held_and_free_copy(fixture: &Fixture) -> (Store, ownership::OwnerEpoch, ExecutionCheckout) {
    let (store, trees, owner) = setup(fixture);
    let (_peer, mut batch) = sprint_pair(&store);
    batch["cohort"] = serde_json::Value::Null;
    batch["members"] = json!(["draft-two", "draft-one"]);
    store.write(|db| {
        for task in ["peer", "fixture"] {
            event_tx(db, task, "SPRINT_PARALLEL_ADMITTED", batch.clone())?;
        }
        db.execute("UPDATE runtime_nodes SET node_id='settings',scope_json=? WHERE assignment_ref='peer-a'",
            [json!(["crates/workspace-slint-ui/ui"]).to_string()])?;
        db.execute("INSERT INTO runtime_nodes VALUES ('peer',1,'parity_phone','worker-backend-dev','Phone parity',
            ?,?,'execution','pending',NULL,NULL)",
            (json!(["settings"]).to_string(),
             json!(["crates/workspace-slint-ui/ui","apps/cortex-workspace-slint-android"]).to_string()))?;
        db.execute("UPDATE runtime_nodes SET node_id='shell',scope_json=? WHERE assignment_ref='a1'",
            [json!(["apps/cortex-workspace-slint-android", NOTES]).to_string()])?;
        event_tx(db, "fixture", "ASSIGNMENT_WORKTREE_SELECTED", json!({
            "assignment_ref":"a1","revision":1,"ordinary_isolation":true,"sprint_dirty_batch":"batch",
        }))?;
        // The earlier member's command is still running in the shared checkout.
        event_tx(db, "peer", "NATIVE_COMMAND_STARTED", json!({"argv":["cargo","test"],"ref":"peer-command"}))?;
        Ok(())
    }).unwrap();
    let copy = provision(&store, "fixture", &owner, "a1", &trees).unwrap();
    fs::create_dir_all(copy.path().join(SHELL).parent().unwrap()).unwrap();
    fs::write(copy.path().join(SHELL), "phone shell\n").unwrap();
    fs::create_dir_all(copy.path().join(NOTES).parent().unwrap()).unwrap();
    fs::write(copy.path().join(NOTES), "pairing notes\n").unwrap();
    settle(&store, "a1");
    (store, owner, copy)
}

fn copy_state(store: &Store) -> String {
    store
        .read(|db| {
            Ok(db.query_row(
                "SELECT state FROM assignment_worktrees WHERE task_id='fixture' AND assignment_ref='a1'",
                [],
                |row| row.get(0),
            )?)
        })
        .unwrap()
}

#[test]
fn a_copy_transfers_its_free_files_while_an_earlier_member_still_writes_the_others() {
    let fixture = Fixture::new();
    let (store, owner, _copy) = held_and_free_copy(&fixture);
    let root = store.key().checkout_root().to_owned();
    assert_eq!(
        integrate_ready(&store, "fixture", &owner).unwrap_err().code(),
        "assignment_worktree_target_busy"
    );
    // The free file is in the checkout; the held one waits, named with its holder.
    assert_eq!(fs::read(root.join(NOTES)).unwrap(), b"pairing notes\n");
    assert!(!root.join(SHELL).exists());
    assert_eq!(copy_state(&store), "bound");
    let partial = events_of(&store, PARTIALLY_INTEGRATED);
    assert_eq!(partial.len(), 1);
    assert_eq!(partial[0]["paths"], json!([NOTES]));
    let deferred = events_of(&store, "ASSIGNMENT_WORKTREE_INTEGRATION_DEFERRED");
    let last = deferred.last().unwrap();
    assert_eq!(last["destination_holders"], json!(["peer"]));
    assert_eq!(last["waiting_on"], json!([{"holder_task":"peer","paths":[SHELL]}]));

    // Another pass while the holder still writes changes nothing and records nothing new.
    assert!(integrate_ready(&store, "fixture", &owner).is_err());
    assert_eq!(events_of(&store, PARTIALLY_INTEGRATED).len(), 1);
    assert_eq!(events_of(&store, "ASSIGNMENT_WORKTREE_INTEGRATION_DEFERRED").len(), deferred.len());
    assert_eq!(questions(&store), 0);

    // The card names the holder and how many files wait.
    let checkout = root.to_str().unwrap();
    store
        .write(|db| {
            db.execute("INSERT INTO acp_host_sessions VALUES ('session-one',?,'fixture','{}','{}','[]','now',NULL)",
                [checkout])?;
            let card = crate::projections::task_detail(db, "project", checkout, "draft-one")?.unwrap();
            assert!(card.warnings.iter().any(|w| w == "waiting_for_integration"), "{card:?}");
            assert_eq!(card.wait_reason.as_deref(), Some("Waiting for «draft» to finish writing 1 file"));
            let wait = card.files_wait.unwrap();
            assert_eq!(wait.holder_task_id, "draft-two");
            assert_eq!(wait.paths, vec![SHELL.to_owned()]);
            Ok(())
        })
        .unwrap();
}

#[test]
fn a_held_file_transfers_on_the_first_pass_after_its_holder_releases_it() {
    let fixture = Fixture::new();
    let (store, owner, copy) = held_and_free_copy(&fixture);
    let root = store.key().checkout_root().to_owned();
    assert!(integrate_ready(&store, "fixture", &owner).is_err());
    assert!(!root.join(SHELL).exists());

    // The earlier member releases its writers: the very next pass lands the held file.
    store
        .write(|db| {
            event_tx(db, "peer", "SPRINT_PARALLEL_WRITER_RELEASED",
                json!({"batch_id":"batch","draft_id":"draft-two"}))?;
            Ok(())
        })
        .unwrap();
    integrate_ready(&store, "fixture", &owner).unwrap();
    assert_eq!(fs::read(root.join(SHELL)).unwrap(), b"phone shell\n");
    assert_eq!(fs::read(root.join(NOTES)).unwrap(), b"pairing notes\n");
    assert!(!copy.path().exists(), "the transferred copy is removed");
    let integrated = events_of(&store, "ASSIGNMENT_WORKTREE_INTEGRATED");
    assert_eq!(integrated.len(), 1);
    assert_eq!(integrated[0]["already_present"], json!([NOTES]));
    store
        .read(|db| {
            require_integrated(db, "fixture")?;
            assert!(busy_transfer::named_wait(db, "fixture")?.is_none());
            Ok(())
        })
        .unwrap();
    assert_eq!(questions(&store), 0);
}

#[test]
fn the_watchdog_leaves_a_copy_waiting_for_a_named_active_holder_alone() {
    use crate::lifecycle::scheduling_watchdog::{check, registered_wait, Check, IDLE_SECS};
    let fixture = Fixture::new();
    let (store, owner, _copy) = held_and_free_copy(&fixture);
    assert!(integrate_ready(&store, "fixture", &owner).is_err());
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    let later = now + IDLE_SECS * 10;
    store
        .read(|db| {
            assert_eq!(registered_wait(db, "fixture")?, Some("integration_wait"));
            assert_eq!(check(db, "fixture", later)?, Check::Quiet("integration_wait"));
            Ok(())
        })
        .unwrap();
    // A holder that ended names no wait: the watchdog looks at the task again.
    store
        .write(|db| {
            db.execute("UPDATE runtime_tasks SET state='COMPLETED' WHERE task_id='peer'", [])?;
            Ok(())
        })
        .unwrap();
    store
        .read(|db| {
            assert!(busy_transfer::named_wait(db, "fixture")?.is_none());
            assert_ne!(registered_wait(db, "fixture")?, Some("integration_wait"));
            Ok(())
        })
        .unwrap();
}

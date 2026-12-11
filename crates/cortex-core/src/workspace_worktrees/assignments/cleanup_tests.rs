fn branch_exists(root: &Path, name: &str) -> bool {
    std::process::Command::new("/usr/bin/git")
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .current_dir(root)
        .args(["show-ref", "--verify", "--quiet", &format!("refs/heads/{name}")])
        .status()
        .unwrap()
        .success()
}

fn registered(root: &Path, path: &Path) -> bool {
    let out = std::process::Command::new("/usr/bin/git")
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .current_dir(root)
        .args(["worktree", "list", "--porcelain"])
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout).contains(&format!("worktree {}\n", path.display()))
}

fn set_task_state(store: &Store, state: &str) {
    store
        .write(|db| {
            db.execute(
                "UPDATE runtime_tasks SET state=? WHERE task_id='fixture'",
                [state],
            )?;
            Ok(())
        })
        .unwrap();
}

fn removal_events(store: &Store, kind: &str) -> Vec<serde_json::Value> {
    store
        .read(|db| {
            let mut statement = db.prepare(
                "SELECT payload_json FROM runtime_events WHERE task_id='fixture' AND type=? ORDER BY id",
            )?;
            let rows = statement
                .query_map([kind], |row| row.get::<_, String>(0))?
                .collect::<Result<Vec<_>, _>>()?;
            Ok(rows)
        })
        .unwrap()
        .into_iter()
        .map(|raw| serde_json::from_str(&raw).unwrap())
        .collect()
}

fn big_ignored_output(copy: &Path) {
    // `.cortex-dev/` is ignored by the fixture project, like target/ or node_modules/.
    fs::create_dir_all(copy.join(".cortex-dev/target")).unwrap();
    fs::write(copy.join(".cortex-dev/target/artifact.bin"), vec![7u8; 256 * 1024]).unwrap();
}

#[test]
fn integrated_copy_is_removed_with_its_branch_and_records_reclaimed_bytes() {
    let fixture = Fixture::new();
    let (store, trees, owner) = setup(&fixture);
    let a = provision(&store, "fixture", &owner, "a1", &trees).unwrap();
    let _peer = provision(&store, "fixture", &owner, "a2", &trees).unwrap();
    settle(&store, "a2");
    let plan = a.worktree.clone().unwrap();
    fs::write(a.path().join("alpha.txt"), "changed alpha\n").unwrap();
    big_ignored_output(a.path());
    settle(&store, "a1");
    integrate(&store, "fixture", &owner, "a1").unwrap();
    assert!(plan.path.exists() && branch_exists(store.key().checkout_root(), &plan.branch));
    let report = cleanup::remove_integrated(&store, "fixture").unwrap();
    assert_eq!((report.removed, report.retained.len()), (1, 0));
    assert!(report.reclaimed_bytes >= 256 * 1024);
    assert!(!plan.path.exists());
    assert!(!registered(store.key().checkout_root(), &plan.path));
    assert!(!branch_exists(store.key().checkout_root(), &plan.branch));
    let done = removal_events(&store, "ASSIGNMENT_WORKTREE_REMOVED");
    assert_eq!(done.len(), 1);
    assert_eq!(done[0]["reason"], "integrated");
    assert_eq!(done[0]["branch_deleted"], true);
    assert!(done[0]["reclaimed_bytes"].as_u64().unwrap() >= 256 * 1024);
    // The result stays in the destination and a second pass has nothing to do.
    assert_eq!(
        fs::read_to_string(store.key().checkout_root().join("alpha.txt")).unwrap(),
        "changed alpha\n"
    );
    let again = cleanup::reconcile(&store, Some(&trees)).unwrap();
    assert_eq!((again.removed, again.pruned, again.retained.len()), (0, 0, 0));
}

#[test]
fn integrate_ready_removes_the_integrated_copy_without_a_separate_call() {
    let fixture = Fixture::new();
    let (store, trees, owner) = setup(&fixture);
    let a = provision(&store, "fixture", &owner, "a1", &trees).unwrap();
    let _peer = provision(&store, "fixture", &owner, "a2", &trees).unwrap();
    settle(&store, "a2");
    let plan = a.worktree.clone().unwrap();
    fs::write(a.path().join("alpha.txt"), "changed alpha\n").unwrap();
    settle(&store, "a1");
    integrate_ready(&store, "fixture", &owner).unwrap();
    assert!(!plan.path.exists());
    assert!(!branch_exists(store.key().checkout_root(), &plan.branch));
}

#[test]
fn ordinary_route_integrated_copy_is_removed() {
    let fixture = Fixture::new();
    let (store, trees, owner) = setup(&fixture);
    store
        .write(|db| {
            event_tx(db, "fixture", "ASSIGNMENT_WORKTREE_SELECTED",
                json!({"assignment_ref":"a1","revision":1,"ordinary_isolation":true}))?;
            Ok(())
        })
        .unwrap();
    let a = provision(&store, "fixture", &owner, "a1", &trees).unwrap();
    let _peer = provision(&store, "fixture", &owner, "a2", &trees).unwrap();
    settle(&store, "a2");
    let plan = a.worktree.clone().unwrap();
    assert!(plan.ordinary_baseline.is_some());
    fs::write(a.path().join("alpha.txt"), "ordinary alpha\n").unwrap();
    big_ignored_output(a.path());
    settle(&store, "a1");
    integrate(&store, "fixture", &owner, "a1").unwrap();
    let report = cleanup::remove_integrated(&store, "fixture").unwrap();
    assert_eq!((report.removed, report.retained.len()), (1, 0), "{:?}", report.retained);
    assert!(!plan.path.exists());
    assert!(!branch_exists(store.key().checkout_root(), &plan.branch));
}

#[test]
fn integrated_copy_changed_afterwards_is_kept() {
    let fixture = Fixture::new();
    let (store, trees, owner) = setup(&fixture);
    let a = provision(&store, "fixture", &owner, "a1", &trees).unwrap();
    let _peer = provision(&store, "fixture", &owner, "a2", &trees).unwrap();
    settle(&store, "a2");
    fs::write(a.path().join("alpha.txt"), "changed alpha\n").unwrap();
    settle(&store, "a1");
    integrate(&store, "fixture", &owner, "a1").unwrap();
    fs::write(a.path().join("alpha.txt"), "edited after the transfer\n").unwrap();
    let report = cleanup::remove_integrated(&store, "fixture").unwrap();
    assert_eq!(report.removed, 0);
    assert_eq!(report.retained.len(), 1);
    assert!(a.path().join("alpha.txt").exists());
    assert!(removal_events(&store, "ASSIGNMENT_WORKTREE_REMOVED").is_empty());
}

#[test]
fn cancelled_task_keeps_unintegrated_copy_until_the_integration_decision_then_removes_it() {
    let fixture = Fixture::new();
    let (store, trees, owner) = setup(&fixture);
    let a = provision(&store, "fixture", &owner, "a1", &trees).unwrap();
    let b = provision(&store, "fixture", &owner, "a2", &trees).unwrap();
    let (plan_a, plan_b) = (a.worktree.clone().unwrap(), b.worktree.clone().unwrap());
    fs::write(a.path().join("alpha.txt"), "unintegrated alpha\n").unwrap();
    big_ignored_output(b.path());
    settle(&store, "a1");
    settle(&store, "a2");
    set_task_state(&store, "CANCELLED");
    for _ in 0..2 {
        let report = cleanup::reconcile(&store, Some(&trees)).unwrap();
        assert!(plan_a.path.exists(), "unintegrated changes are never discarded");
        assert!(branch_exists(store.key().checkout_root(), &plan_a.branch));
        assert!(report.retained.iter().any(|kept| kept["assignment_ref"] == "a1"
            && kept["reason"] == "assignment_worktree_unintegrated_changes"));
        // The unchanged sibling was removed on the first pass.
        assert!(!plan_b.path.exists(), "{:?}", report.retained);
        assert!(!branch_exists(store.key().checkout_root(), &plan_b.branch));
    }
    // The owner's decision requires the integration; once transferred the copy goes.
    set_task_state(&store, "EXECUTING");
    integrate(&store, "fixture", &owner, "a1").unwrap();
    set_task_state(&store, "CANCELLED");
    let report = cleanup::reconcile(&store, Some(&trees)).unwrap();
    assert_eq!(report.removed, 1);
    assert!(!plan_a.path.exists());
    assert!(!branch_exists(store.key().checkout_root(), &plan_a.branch));
}

#[test]
fn owner_retained_checkout_is_never_removed() {
    let fixture = Fixture::new();
    let (store, trees, owner) = setup(&fixture);
    let b = provision(&store, "fixture", &owner, "a2", &trees).unwrap();
    let plan = b.worktree.clone().unwrap();
    settle(&store, "a2");
    set_task_state(&store, "CANCELLED");
    store
        .write(|db| {
            event_tx(db, "fixture", "ASSIGNMENT_WORKTREE_RETIRED",
                json!({"revision":1,"assignment_ref":"a2","checkout_id":plan.id,
                    "reason":"owner_retained_checkout"}))?;
            Ok(())
        })
        .unwrap();
    let report = cleanup::reconcile(&store, Some(&trees)).unwrap();
    assert_eq!(report.removed, 0);
    assert!(plan.path.exists());
}

#[test]
fn paused_task_keeps_unintegrated_copies_but_removes_integrated_ones() {
    let fixture = Fixture::new();
    let (store, trees, owner) = setup(&fixture);
    let a = provision(&store, "fixture", &owner, "a1", &trees).unwrap();
    let b = provision(&store, "fixture", &owner, "a2", &trees).unwrap();
    let (plan_a, plan_b) = (a.worktree.clone().unwrap(), b.worktree.clone().unwrap());
    fs::write(a.path().join("alpha.txt"), "changed alpha\n").unwrap();
    fs::write(b.path().join("beta.txt"), "unintegrated beta\n").unwrap();
    settle(&store, "a2");
    settle(&store, "a1");
    integrate(&store, "fixture", &owner, "a1").unwrap();
    set_task_state(&store, "PAUSED");
    let report = cleanup::reconcile(&store, Some(&trees)).unwrap();
    assert_eq!(report.removed, 1);
    assert!(!plan_a.path.exists());
    // Resume needs the bound copy, changed or not.
    assert!(plan_b.path.exists());
    assert!(branch_exists(store.key().checkout_root(), &plan_b.branch));
}

#[test]
fn reconciler_removes_clean_orphans_prunes_missing_directories_and_keeps_work() {
    let fixture = Fixture::new();
    let (store, trees, owner) = setup(&fixture);
    let root = store.key().checkout_root().to_owned();
    let head = {
        let out = std::process::Command::new("/usr/bin/git")
            .env_clear().env("PATH", "/usr/bin:/bin").current_dir(&root)
            .args(["rev-parse", "HEAD"]).output().unwrap();
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    };
    let orphan = |name: &str| {
        let path = trees.join(name);
        git(&root, &["worktree", "add", "-q", "-b", &format!("cw/{name}"), path.to_str().unwrap(), &head]);
        path
    };
    let clean = orphan("assignment-clean000001");
    let dirty = orphan("assignment-dirty000002");
    fs::write(dirty.join("alpha.txt"), "someone's work\n").unwrap();
    let committed = orphan("review-commit00003");
    fs::write(committed.join("new.txt"), "committed work\n").unwrap();
    git(&committed, &["add", "new.txt"]);
    git(&committed, &["commit", "-qm", "Unique commit"]);
    let foreign = {
        let path = trees.join("keep-me");
        git(&root, &["worktree", "add", "-q", "-b", "feature/keep", path.to_str().unwrap(), &head]);
        path
    };
    // A recorded copy whose directory vanished.
    let a = provision(&store, "fixture", &owner, "a1", &trees).unwrap();
    let _peer = provision(&store, "fixture", &owner, "a2", &trees).unwrap();
    settle(&store, "a2");
    let plan = a.worktree.clone().unwrap();
    fs::write(a.path().join("alpha.txt"), "changed alpha\n").unwrap();
    settle(&store, "a1");
    integrate(&store, "fixture", &owner, "a1").unwrap();
    // integrate_ready was not used, so the copy is still present; delete it by hand.
    fs::remove_dir_all(&plan.path).unwrap();
    assert!(registered(&root, &plan.path));

    let report = cleanup::reconcile(&store, Some(&trees)).unwrap();
    assert!(!clean.exists());
    assert!(!branch_exists(&root, "cw/assignment-clean000001"));
    assert!(dirty.exists() && branch_exists(&root, "cw/assignment-dirty000002"));
    assert!(committed.exists() && branch_exists(&root, "cw/review-commit00003"));
    assert!(foreign.exists() && branch_exists(&root, "feature/keep"));
    assert!(report.retained.iter().any(|kept| kept["reason"] == "worktree_dirty"));
    assert!(report
        .retained
        .iter()
        .any(|kept| kept["reason"] == "worktree_unintegrated_commits"));
    assert_eq!(report.pruned, 1);
    assert!(!registered(&root, &plan.path));
    assert!(!branch_exists(&root, &plan.branch));
    let done = removal_events(&store, "ASSIGNMENT_WORKTREE_REMOVED");
    assert_eq!(done.len(), 1);
    assert_eq!(done[0]["directory_missing"], true);
}

#[test]
fn interrupted_removal_resumes_without_a_second_proof() {
    let fixture = Fixture::new();
    let (store, trees, owner) = setup(&fixture);
    let a = provision(&store, "fixture", &owner, "a1", &trees).unwrap();
    let _peer = provision(&store, "fixture", &owner, "a2", &trees).unwrap();
    settle(&store, "a2");
    let plan = a.worktree.clone().unwrap();
    fs::write(a.path().join("alpha.txt"), "changed alpha\n").unwrap();
    settle(&store, "a1");
    integrate(&store, "fixture", &owner, "a1").unwrap();
    // The intent was recorded and the directory half removed before a crash.
    let logical = store.key().checkout_root().to_owned();
    let (found, _, _) = store.read(|db| cleanup::candidates(db, &logical, None)).unwrap();
    assert_eq!(found.len(), 1);
    store.write(|db| cleanup::begin(db, &logical, &found[0])).unwrap();
    fs::remove_dir_all(plan.path.join(".git")).ok();
    fs::remove_file(plan.path.join("alpha.txt")).unwrap();
    let report = cleanup::reconcile(&store, Some(&trees)).unwrap();
    assert_eq!(report.removed, 1, "{:?}", report.retained);
    assert!(!plan.path.exists());
    assert!(!registered(&logical, &plan.path));
    assert!(!branch_exists(&logical, &plan.branch));
}

/// A cancelled first node whose copy holds unintegrated work, with the coordinator's
/// checkout question open. Returns the question id and the copy's plan.
/// A copy with unique work whose checkout question an earlier release left open: the
/// owner-only discard options of that question still apply.
fn discard_fixture(fixture: &Fixture) -> (Store, PathBuf, ownership::OwnerEpoch, String, Worktree) {
    let (store, trees, owner, question, plan) = discard_fixture_with(fixture, false, true);
    (store, trees, owner, question.expect("owner question"), plan)
}

/// `in_project`: the same files were since committed in the project's own HEAD, as when a
/// copy was a snapshot of owner work that landed. Then the runtime asks nothing.
/// `earlier_question`: an earlier release had already opened the owner's checkout question.
fn discard_fixture_with(
    fixture: &Fixture,
    in_project: bool,
    earlier_question: bool,
) -> (Store, PathBuf, ownership::OwnerEpoch, Option<String>, Worktree) {
    let (store, trees, owner) = setup(fixture);
    store
        .write(|db| {
            event_tx(db, "fixture", "ASSIGNMENT_CREATED",
                json!({"assignment_ref":"a1","node":"first","revision":1}))?;
            event_tx(db, "fixture", "ASSIGNMENT_WORKTREE_SELECTED",
                json!({"assignment_ref":"a1","revision":1,"ordinary_isolation":true}))?;
            Ok(())
        })
        .unwrap();
    let source = provision(&store, "fixture", &owner, "a1", &trees).unwrap();
    let plan = source.worktree.clone().unwrap();
    fs::write(source.path().join("alpha.txt"), "retained work\n").unwrap();
    fs::write(source.path().join("new-file.txt"), "untracked work\n").unwrap();
    settle(&store, "a1");
    if in_project {
        let root = store.key().checkout_root().to_owned();
        fs::write(root.join("alpha.txt"), "retained work\n").unwrap();
        fs::write(root.join("new-file.txt"), "untracked work\n").unwrap();
        for args in [
            vec!["add", "alpha.txt", "new-file.txt"],
            vec!["-c", "user.name=t", "-c", "user.email=t@example.invalid", "commit", "-qm", "owner work landed"],
        ] {
            assert!(std::process::Command::new("/usr/bin/git")
                .env_clear()
                .env("PATH", "/usr/bin:/bin")
                .current_dir(&root)
                .args(args)
                .status()
                .unwrap()
                .success());
        }
    }
    // The node's result was accepted: only accepted work reaches an owner decision.
    store.write(|db| {
        db.execute("UPDATE runtime_tasks SET revision=2 WHERE task_id='fixture'", [])?;
        event_tx(db, "fixture", "PLAN_ACCEPTED", json!({"revision":2}))?;
        db.execute("INSERT INTO runtime_nodes VALUES ('fixture',2,'overlapping','worker-backend-dev','Work',
            '[]','[\"alpha.txt\"]','execution','pending',NULL,NULL)", [])?;
        Ok(())
    }).unwrap();
    let earlier = earlier_question.then(|| store.write(|db| {
        disposition::earlier_release_question_tx(db, "fixture", "a1", "assignment_worktree_unintegrated")
    }).unwrap().expect("earlier question"));
    integrate_ready(&store, "fixture", &owner).unwrap();
    let question = store.read(|db| Ok(db.query_row(
        "SELECT id FROM pending_questions WHERE task_id='fixture' AND status='open'", [], |r| r.get::<_, String>(0),
    ).optional()?)).unwrap();
    assert_eq!(question, earlier);
    (store, trees, owner, question, plan)
}

#[test]
fn a_bound_copy_the_owner_removed_by_hand_is_closed_by_the_runtime_when_nothing_was_accepted_from_it() {
    let fixture = Fixture::new();
    let (store, trees, owner) = setup(&fixture);
    let a = provision(&store, "fixture", &owner, "a1", &trees).unwrap();
    let plan = a.worktree.clone().unwrap();
    let root = store.key().checkout_root().to_owned();
    fs::remove_dir_all(&plan.path).unwrap();
    assert!(registered(&root, &plan.path));
    let report = cleanup::reconcile(&store, Some(&trees)).unwrap();
    assert_eq!(report.pruned, 1, "{:?}", report.retained);
    assert!(!registered(&root, &plan.path));
    assert!(!branch_exists(&root, &plan.branch));
    let done = removal_events(&store, "ASSIGNMENT_WORKTREE_REMOVED");
    assert_eq!(done.len(), 1);
    assert_eq!(done[0]["reason"], "bound_worktree_removed_outside_cortex_no_unique_work");
}

#[test]
fn a_bound_copy_removed_by_hand_after_its_result_was_accepted_is_not_closed_silently() {
    let fixture = Fixture::new();
    let (store, trees, owner) = setup(&fixture);
    let a = provision(&store, "fixture", &owner, "a1", &trees).unwrap();
    let _peer = provision(&store, "fixture", &owner, "a2", &trees).unwrap();
    settle(&store, "a2");
    let plan = a.worktree.clone().unwrap();
    fs::write(a.path().join("alpha.txt"), "changed alpha\n").unwrap();
    settle(&store, "a1");
    fs::remove_dir_all(&plan.path).unwrap();
    let report = cleanup::reconcile(&store, Some(&trees)).unwrap();
    assert_eq!(report.pruned, 0);
    assert!(removal_events(&store, "ASSIGNMENT_WORKTREE_REMOVED").is_empty());
}

#[test]
fn a_copy_whose_content_already_landed_is_retired_by_the_runtime_without_asking() {
    let fixture = Fixture::new();
    let (store, trees, _owner, question, plan) = discard_fixture_with(&fixture, true, false);
    assert!(question.is_none(), "no owner question for a copy with no unique work");
    let disposed = removal_events(&store, "ASSIGNMENT_WORKTREE_AUTO_DISPOSED");
    assert_eq!(disposed.len(), 1);
    assert_eq!(disposed[0]["path"], plan.path.to_str().unwrap());
    assert!(disposed[0]["why"].as_str().unwrap().contains("already present"));
    assert_eq!(removal_events(&store, "ASSIGNMENT_WORKTREE_DISCARD_DECIDED")[0]["decided_by"], "runtime");
    let report = cleanup::reconcile(&store, Some(&trees)).unwrap();
    assert_eq!(report.removed, 1, "{:?}", report.retained);
    assert!(!plan.path.exists());
    assert!(!branch_exists(store.key().checkout_root(), &plan.branch));
}

#[test]
fn a_copy_with_unique_work_is_kept_separately_by_the_runtime_and_never_discarded() {
    let fixture = Fixture::new();
    let (store, trees, _owner, question, plan) = discard_fixture_with(&fixture, false, false);
    assert!(question.is_none(), "no owner question about a copy");
    assert!(removal_events(&store, "ASSIGNMENT_WORKTREE_AUTO_DISPOSED").is_empty());
    assert!(removal_events(&store, "ASSIGNMENT_WORKTREE_DISCARD_DECIDED").is_empty());
    let retired = removal_events(&store, "ASSIGNMENT_WORKTREE_RETIRED");
    assert_eq!(retired.len(), 1);
    assert_eq!(retired[0]["reason"], "runtime_retained_checkout");
    assert_eq!(retired[0]["closed_by"], "runtime");
    let decided = removal_events(&store, "CHECKOUT_DISPOSITION_DECIDED_BY_RUNTIME");
    assert_eq!(decided.len(), 1);
    assert_eq!(decided[0]["decision"], "preserve_separate");
    assert!(decided[0]["why"].as_str().unwrap().contains("untouched"));
    let unique = store
        .read(|db| {
            let (_, plan_raw): (i64, String) = db.query_row(
                "SELECT 1,plan_json FROM assignment_worktrees WHERE task_id='fixture' LIMIT 1", [], |r| Ok((r.get(0)?, r.get(1)?)))?;
            let tree: Worktree = serde_json::from_str(&plan_raw)?;
            tree.unique_work(store.key().checkout_root())
        })
        .unwrap();
    assert_eq!(unique.files, vec!["alpha.txt".to_owned(), "new-file.txt".to_owned()]);
    // The cleanup pass never removes the kept copy: its work stays untouched.
    for _ in 0..2 {
        assert_eq!(cleanup::reconcile(&store, Some(&trees)).unwrap().removed, 0);
    }
    assert!(plan.path.exists());
    assert_eq!(fs::read_to_string(plan.path.join("alpha.txt")).unwrap(), "retained work\n");
    assert!(branch_exists(store.key().checkout_root(), &plan.branch));
}

fn question_options(store: &Store, question: &str) -> Vec<serde_json::Value> {
    store
        .read(|db| {
            Ok(db.query_row("SELECT options_json FROM pending_questions WHERE id=?", [question], |r| {
                r.get::<_, String>(0)
            })?)
        })
        .map(|raw| serde_json::from_str(&raw).unwrap())
        .unwrap()
}

fn discard_index(options: &[serde_json::Value], patch: bool) -> usize {
    let action = if patch { "discard_worktree_save_patch" } else { "discard_worktree" };
    options.iter().position(|o| o["action"] == action).expect("discard option")
}

fn owner_selects(store: &Store, question: &str, index: usize) -> CoreResult<bool> {
    let options = question_options(store, question);
    let label = options[index]["label"].as_str().unwrap().to_owned();
    store.write(|db| crate::lifecycle::waits::answer_selected_tx(
        db, "fixture", question, &label, "elicitation", None, Some(index)))
}

#[test]
fn discard_offers_the_owner_what_will_be_lost_and_nothing_is_removed_before_the_decision() {
    let fixture = Fixture::new();
    let (store, trees, _owner, question, plan) = discard_fixture(&fixture);
    let options = question_options(&store, &question);
    let plain = &options[discard_index(&options, false)];
    assert_eq!(plain["destructive"], true);
    assert_eq!(plain["discard"]["files"], json!(["alpha.txt", "new-file.txt"]));
    assert_eq!(plain["discard"]["file_count"], 2);
    assert_eq!(plain["discard"]["save_patch"], false);
    assert!(plain["discard"]["bytes"].as_u64().unwrap() > 0);
    assert_eq!(options[discard_index(&options, true)]["discard"]["save_patch"], true);
    assert!(options.iter().all(|o| o["recommended"] != true || o["destructive"] != true));
    for _ in 0..2 {
        let report = cleanup::reconcile(&store, Some(&trees)).unwrap();
        assert_eq!(report.removed, 0);
        assert!(plan.path.exists());
    }
    assert!(branch_exists(store.key().checkout_root(), &plan.branch));
    assert!(removal_events(&store, "ASSIGNMENT_WORKTREE_DISCARD_DECIDED").is_empty());
}

#[test]
fn owner_discard_removes_the_copy_branch_and_directory_and_records_the_digest() {
    let fixture = Fixture::new();
    let (store, trees, _owner, question, plan) = discard_fixture(&fixture);
    let options = question_options(&store, &question);
    let index = discard_index(&options, false);
    let shown = options[index]["discard"]["digest"].as_str().unwrap().to_owned();
    assert!(owner_selects(&store, &question, index).unwrap());
    let decided = removal_events(&store, "ASSIGNMENT_WORKTREE_DISCARD_DECIDED");
    assert_eq!(decided.len(), 1);
    assert_eq!(decided[0]["decided_by"], "owner");
    assert_eq!(decided[0]["file_list_digest"], shown);
    assert_eq!(decided[0]["save_patch"], false);
    let report = cleanup::reconcile(&store, Some(&trees)).unwrap();
    assert_eq!(report.removed, 1, "{:?}", report.retained);
    assert!(!plan.path.exists());
    assert!(!registered(store.key().checkout_root(), &plan.path));
    assert!(!branch_exists(store.key().checkout_root(), &plan.branch));
    let removed = removal_events(&store, "ASSIGNMENT_WORKTREE_REMOVED");
    assert_eq!(removed[0]["reason"], "owner_discard");
    assert!(removed[0]["patch_path"].is_null());
}

#[test]
fn owner_discard_with_patch_saves_every_change_to_the_task_attachments_first() {
    let fixture = Fixture::new();
    let (store, trees, _owner, question, plan) = discard_fixture(&fixture);
    let options = question_options(&store, &question);
    assert!(owner_selects(&store, &question, discard_index(&options, true)).unwrap());
    let report = cleanup::reconcile(&store, Some(&trees)).unwrap();
    assert_eq!(report.removed, 1, "{:?}", report.retained);
    assert!(!plan.path.exists());
    let removed = removal_events(&store, "ASSIGNMENT_WORKTREE_REMOVED");
    let saved = PathBuf::from(removed[0]["patch_path"].as_str().unwrap());
    assert!(saved.starts_with(store.key().directory().join("fixture").join("attachments")));
    let patch = fs::read_to_string(&saved).unwrap();
    assert!(patch.contains("+retained work") && patch.contains("+untracked work"), "{patch}");
    assert_eq!(removed[0]["patch_sha256"], crate::digest(patch.as_bytes()));
}

#[test]
fn discard_is_refused_when_the_copy_changed_after_the_owner_saw_it() {
    let fixture = Fixture::new();
    let (store, trees, _owner, question, plan) = discard_fixture(&fixture);
    let options = question_options(&store, &question);
    let index = discard_index(&options, false);
    fs::write(plan.path.join("late.txt"), "written after the question\n").unwrap();
    assert_eq!(owner_selects(&store, &question, index).unwrap_err().code(),
        "assignment_worktree_disposition_stale");
    assert!(plan.path.exists());
    assert!(removal_events(&store, "ASSIGNMENT_WORKTREE_DISCARD_DECIDED").is_empty());
    let _ = trees;
}

#[test]
fn models_and_the_runtime_cannot_choose_discard() {
    let fixture = Fixture::new();
    let (store, trees, owner, question, plan) = discard_fixture(&fixture);
    let options = question_options(&store, &question);
    let index = discard_index(&options, false);
    let label = options[index]["label"].as_str().unwrap().to_owned();
    // Free text or a label without the owner's selected option never discards.
    assert!(store.write(|db| crate::lifecycle::waits::answer_selected_tx(
        db, "fixture", &question, &label, "text", None, None)).is_err());
    // The technical-timeout marker refuses a question that carries a destructive option.
    store.write(|db| {
        let form = crate::lifecycle::waits::QuestionForm {
            question: "Which?".into(), description: None,
            options: options.clone(),
        };
        assert!(!crate::lifecycle::waits::technical_timeout::mark_open_tx(
            db, "fixture", "k", &[question.clone()], &[form], &[true])?);
        Ok(())
    }).unwrap();
    // The coordinator's recovery tool has no discard decision and its authored action list lacks one.
    let spec = include_str!("../../../../cortex-engine/schema/tools.json");
    assert!(!spec.contains("discard_worktree"));
    let _ = owner;
    assert!(plan.path.exists());
    assert_eq!(cleanup::reconcile(&store, Some(&trees)).unwrap().removed, 0);
    assert!(plan.path.exists());
}

#[test]
fn a_project_folder_without_git_reconciles_without_error() {
    let fixture = Fixture::new();
    let (store, trees, _owner) = setup(&fixture);
    let root = store.key().checkout_root().to_owned();
    fs::rename(root.join(".git"), root.join(".git-away")).unwrap();
    let report = cleanup::reconcile(&store, Some(&trees)).unwrap();
    assert_eq!((report.removed, report.pruned, report.retained.len()), (0, 0, 0));
}

#[test]
fn a_failing_checkout_listing_is_reported_and_does_not_abort_the_pass() {
    let fixture = Fixture::new();
    let (store, trees, _owner) = setup(&fixture);
    let root = store.key().checkout_root().to_owned();
    fs::write(root.join(".git").join("HEAD"), "garbage\n").unwrap();
    let report = cleanup::reconcile(&store, Some(&trees)).unwrap();
    assert!(report.retained.iter().any(|kept| kept["intended"] == "unrecorded_scan"
        && kept["reason"] == "worktree_git_failed"), "{:?}", report.retained);
}

#[test]
fn paused_task_keeps_a_clean_copy_and_its_orphan_but_a_closed_task_does_not() {
    let fixture = Fixture::new();
    let (store, trees, owner) = setup(&fixture);
    let root = store.key().checkout_root().to_owned();
    let a = provision(&store, "fixture", &owner, "a1", &trees).unwrap();
    let plan = a.worktree.clone().unwrap();
    set_task_state(&store, "PAUSED");
    let report = cleanup::reconcile(&store, Some(&trees)).unwrap();
    assert_eq!(report.removed, 0);
    assert!(plan.path.exists() && branch_exists(&root, &plan.branch));
    assert!(report.retained.iter().any(|kept| kept["reason"] == "paused_task"));
    // The row is settled, yet the paused task's store still names the path: a
    // clean registered copy there is not an orphan to remove.
    // The row no longer names this path, but the paused task still owns its branch.
    store.write(|db| {
        db.execute("UPDATE assignment_worktrees SET plan_json=json_set(plan_json,'$.path','/elsewhere')", [])?;
        Ok(())
    }).unwrap();
    let referenced = store
        .read(|db| cleanup::unrecorded(db, &root, Some(&trees), &mut Vec::new()))
        .unwrap();
    assert!(referenced.is_empty());
    // Once the task is closed the same clean copy is an orphan to remove.
    set_task_state(&store, "CANCELLED");
    let orphans = store
        .read(|db| cleanup::unrecorded(db, &root, Some(&trees), &mut Vec::new()))
        .unwrap();
    assert_eq!(orphans.len(), 1);
}

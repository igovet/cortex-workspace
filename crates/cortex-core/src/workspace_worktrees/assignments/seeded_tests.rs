// Copies provisioned from a project checkout with uncommitted work in progress.

/// The live case: the project checkout holds another task's uncommitted work when a1's
/// copy is provisioned (ordinary isolation), so the copy is seeded with it. The worker
/// applies `worker_edit` (if any), its node is stopped without a result and its process
/// ends; the owner keeps editing the project checkout, so the seeded content is in neither
/// HEAD nor the checkout any more. The task replans and submits a plan. Returns the plan
/// hold (if the submission was held) and the copy.
fn seeded_fixture(
    fixture: &Fixture,
    worker_edit: Option<(&str, &str)>,
) -> (Store, PathBuf, Option<serde_json::Value>, Worktree) {
    let (store, trees, owner) = setup(fixture);
    let root = store.key().checkout_root().to_owned();
    fs::write(root.join("beta.txt"), "owner work in progress\n").unwrap();
    fs::write(root.join("owner-notes.txt"), "untracked owner notes\n").unwrap();
    store
        .write(|db| {
            event_tx(db, "fixture", "ASSIGNMENT_WORKTREE_SELECTED",
                json!({"assignment_ref":"a1","revision":1,"ordinary_isolation":true}))?;
            Ok(())
        })
        .unwrap();
    let source = provision(&store, "fixture", &owner, "a1", &trees).unwrap();
    let plan = source.worktree.clone().unwrap();
    assert_eq!(
        fs::read_to_string(plan.path.join("beta.txt")).unwrap(),
        "owner work in progress\n",
        "provisioning seeds the copy with the checkout's uncommitted state"
    );
    if let Some((path, text)) = worker_edit {
        fs::write(plan.path.join(path), text).unwrap();
    }
    settle(&store, "a1");
    store
        .write(|db| {
            db.execute(
                "UPDATE runtime_nodes SET status='cancelled',result_json=NULL WHERE assignment_ref='a1'",
                [],
            )?;
            event_tx(db, "fixture", "NATIVE_DRIVER_STOPPED",
                json!({"reason":"native_continuation_unavailable"}))?;
            Ok(())
        })
        .unwrap();
    fs::write(root.join("beta.txt"), "owner work moved on\n").unwrap();
    fs::write(root.join("owner-notes.txt"), "owner notes moved on\n").unwrap();
    set_task_state(&store, "PLANNING");
    let held = store.write(|db| hold_submission_tx(db, "fixture")).unwrap();
    (store, trees, held, plan)
}

fn open_questions(store: &Store) -> i64 {
    store
        .read(|db| {
            Ok(db.query_row(
                "SELECT count(*) FROM pending_questions WHERE task_id='fixture' AND status='open'",
                [],
                |r| r.get(0),
            )?)
        })
        .unwrap()
}

#[test]
fn a_copy_holding_only_its_seeded_checkout_state_is_closed_by_the_runtime_without_asking() {
    let fixture = Fixture::new();
    let (store, trees, held, plan) = seeded_fixture(&fixture, None);
    // Judged without the seed, the copy shows unique work: its seeded files match neither
    // HEAD nor the project checkout any more (this is what used to open the owner question).
    let unique = plan.unique_work(store.key().checkout_root()).unwrap();
    assert_eq!(unique.files, vec!["beta.txt".to_owned(), "owner-notes.txt".to_owned()]);
    assert!(unique.commits.is_empty());
    assert!(held.is_none(), "the plan is not held: {held:?}");
    assert_eq!(open_questions(&store), 0, "no owner question for a copy that holds only its seed");
    assert!(removal_events(&store, "USER_QUESTION_REQUESTED").is_empty());
    assert!(removal_events(&store, "ASSIGNMENT_WORKTREE_CONSULTATION_STARTED").is_empty());
    let retired = removal_events(&store, "ASSIGNMENT_WORKTREE_RETIRED");
    assert_eq!(retired.len(), 1, "{retired:?}");
    assert_eq!(retired[0]["reason"], seeded::REASON);
    assert_eq!(retired[0]["closed_by"], "runtime");
    assert_eq!(retired[0]["checkout_id"], plan.id.as_str());
    assert_eq!(retired[0]["folder_left_in_place"], true);
    assert_eq!(retired[0]["seeded_files"], 2);
    assert_eq!(retired[0]["seed_digest"].as_str().unwrap().len(), 64);
    assert!(removal_events(&store, "ASSIGNMENT_WORKTREE_DISCARD_DECIDED").is_empty());
    assert!(!store.read(|db| unsettled(db, "fixture")).unwrap());
    assert!(store.write(|db| hold_submission_tx(db, "fixture")).unwrap().is_none());
    // Non-destructive: while the task runs the folder, its seeded content and the branch stay.
    let report = cleanup::reconcile(&store, Some(&trees)).unwrap();
    assert_eq!((report.removed, report.pruned), (0, 0), "{:?}", report.retained);
    assert_eq!(
        fs::read_to_string(plan.path.join("beta.txt")).unwrap(),
        "owner work in progress\n"
    );
    assert!(branch_exists(store.key().checkout_root(), &plan.branch));
    // The project checkout is untouched.
    assert_eq!(
        fs::read_to_string(store.key().checkout_root().join("beta.txt")).unwrap(),
        "owner work moved on\n"
    );
}

/// A cancelled attempt's work beyond the seed is not closed as a seed; the runtime keeps
/// it separately (folder and branch stay) without asking the owner.
fn assert_kept_separately(store: &Store, held: Option<serde_json::Value>, plan: &Worktree) {
    assert!(held.is_none(), "the plan is judged: {held:?}");
    assert_eq!(open_questions(store), 0);
    let retired = removal_events(store, "ASSIGNMENT_WORKTREE_RETIRED");
    assert_eq!(retired.len(), 1, "{retired:?}");
    assert_eq!(retired[0]["reason"], busy_transfer::UNACCEPTED);
    assert_eq!(retired[0]["folder_left_in_place"], true);
    assert!(removal_events(store, "ASSIGNMENT_WORKTREE_DISCARD_DECIDED").is_empty());
    assert!(plan.path.exists());
    assert!(branch_exists(store.key().checkout_root(), &plan.branch));
}

#[test]
fn a_seeded_copy_whose_worker_changed_a_seeded_file_is_not_closed_as_its_seed() {
    let fixture = Fixture::new();
    let (store, _trees, held, plan) =
        seeded_fixture(&fixture, Some(("beta.txt", "worker edit on top of the seed\n")));
    assert_kept_separately(&store, held, &plan);
}

#[test]
fn a_seeded_copy_with_a_change_beside_the_seed_is_not_closed_as_its_seed() {
    let fixture = Fixture::new();
    let (store, _trees, held, plan) =
        seeded_fixture(&fixture, Some(("alpha.txt", "worker result\n")));
    assert_kept_separately(&store, held, &plan);
}

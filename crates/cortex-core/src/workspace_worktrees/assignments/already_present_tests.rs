// Included in `assignments::tests`. A copy whose output the destination already
// holds byte for byte (an earlier copy of the same evidence, the observed emulator
// case) transfers nothing for those paths and is integrated without a conflict.

const EVIDENCE: &str = ".design-evidence/s18/qualify/shot.txt";

/// `a1` writes `alpha.txt` and a declared ignored evidence file, and the destination
/// already holds both with the same bytes; `partial` adds a new file in scope that
/// the destination does not have yet.
fn already_present_copy(
    fixture: &Fixture,
    partial: bool,
) -> (Store, ownership::OwnerEpoch, ExecutionCheckout) {
    let (store, trees, owner) = setup(fixture);
    let root = store.key().checkout_root().to_owned();
    fs::write(
        root.join(".gitignore"),
        "/.cortex-dev/\n/.design-evidence/\n",
    )
    .unwrap();
    git(&root, &["add", ".gitignore"]);
    git(&root, &["commit", "-qm", "ignore evidence"]);
    store
        .write(|db| {
            db.execute(
                "UPDATE runtime_nodes SET scope_json=? WHERE assignment_ref='a1'",
                [json!(["alpha.txt", "notes/**", ".design-evidence/s18/qualify"]).to_string()],
            )?;
            event_tx(
                db,
                "fixture",
                "ASSIGNMENT_WORKTREE_SELECTED",
                json!({"assignment_ref":"a1","revision":1,"ordinary_isolation":true}),
            )?;
            Ok(())
        })
        .unwrap();
    let copy = provision(&store, "fixture", &owner, "a1", &trees).unwrap();
    let _peer = provision(&store, "fixture", &owner, "a2", &trees).unwrap();
    settle(&store, "a2");
    for base in [copy.path(), root.as_path()] {
        fs::write(base.join("alpha.txt"), "qualified alpha\n").unwrap();
        fs::create_dir_all(base.join(EVIDENCE).parent().unwrap()).unwrap();
        fs::write(base.join(EVIDENCE), "emulator screenshot\n").unwrap();
    }
    if partial {
        fs::create_dir_all(copy.path().join("notes")).unwrap();
        fs::write(copy.path().join("notes/result.md"), "new note\n").unwrap();
    }
    settle(&store, "a1");
    (store, owner, copy)
}

fn integrated_payload(store: &Store) -> serde_json::Value {
    store
        .read(|db| {
            let raw: String = db.query_row(
                "SELECT payload_json FROM runtime_events
                 WHERE task_id='fixture' AND type='ASSIGNMENT_WORKTREE_INTEGRATED'",
                [],
                |row| row.get(0),
            )?;
            Ok(serde_json::from_str(&raw)?)
        })
        .unwrap()
}

#[test]
fn a_copy_whose_outputs_are_already_present_integrates_without_a_conflict() {
    let fixture = Fixture::new();
    let (store, owner, copy) = already_present_copy(&fixture, false);
    let root = store.key().checkout_root().to_owned();
    let plan = copy.worktree.clone().unwrap();
    integrate(&store, "fixture", &owner, "a1").unwrap();
    let payload = integrated_payload(&store);
    assert_eq!(payload["already_present"], json!([EVIDENCE, "alpha.txt"]));
    assert_eq!(
        fs::read_to_string(root.join("alpha.txt")).unwrap(),
        "qualified alpha\n"
    );
    assert_eq!(
        fs::read_to_string(root.join(EVIDENCE)).unwrap(),
        "emulator screenshot\n"
    );
    for kind in [
        "ASSIGNMENT_WORKTREE_TRANSFER_CONFLICT",
        "ASSIGNMENT_WORKTREE_TRANSFER_REFUSED",
        "ASSIGNMENT_WORKTREE_CONSULTATION_REQUESTED",
    ] {
        assert!(events_of(&store, kind).is_empty(), "{kind}");
    }
    let questions: i64 = store
        .read(|db| {
            Ok(db.query_row(
                "SELECT count(*) FROM pending_questions WHERE task_id='fixture'",
                [],
                |row| row.get(0),
            )?)
        })
        .unwrap();
    assert_eq!(questions, 0);
    // The copy is retired as an ordinary integrated copy.
    let report = cleanup::remove_integrated(&store, "fixture").unwrap();
    assert_eq!(
        (report.removed, report.retained.len()),
        (1, 0),
        "{:?}",
        report.retained
    );
    assert!(!plan.path.exists());
}

#[test]
fn identical_paths_are_skipped_and_the_rest_of_the_copy_transfers() {
    let fixture = Fixture::new();
    let (store, owner, _copy) = already_present_copy(&fixture, true);
    let root = store.key().checkout_root().to_owned();
    integrate(&store, "fixture", &owner, "a1").unwrap();
    let payload = integrated_payload(&store);
    assert_eq!(payload["already_present"], json!([EVIDENCE, "alpha.txt"]));
    assert_eq!(
        fs::read_to_string(root.join("notes/result.md")).unwrap(),
        "new note\n"
    );
    assert!(payload["path_hashes"].get("notes/result.md").is_some());
    assert!(events_of(&store, "ASSIGNMENT_WORKTREE_TRANSFER_REFUSED").is_empty());
}

#[test]
fn a_different_destination_version_is_still_a_conflict() {
    let fixture = Fixture::new();
    let (store, owner, _copy) = already_present_copy(&fixture, false);
    let root = store.key().checkout_root().to_owned();
    fs::write(root.join("alpha.txt"), "owner's own alpha\n").unwrap();
    assert_eq!(
        integrate(&store, "fixture", &owner, "a1")
            .unwrap_err()
            .code(),
        "assignment_worktree_conflict"
    );
    assert_eq!(
        fs::read_to_string(root.join("alpha.txt")).unwrap(),
        "owner's own alpha\n"
    );
}

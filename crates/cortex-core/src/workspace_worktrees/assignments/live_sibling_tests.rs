// Included in `assignments::tests`. One node of a task completes while a sibling
// still writes in its own copy, and the destination branch moves meanwhile.

fn select_ordinary(store: &Store, assignments: &[&str]) {
    store
        .write(|db| {
            for assignment in assignments {
                event_tx(
                    db,
                    "fixture",
                    "ASSIGNMENT_WORKTREE_SELECTED",
                    json!({
                        "assignment_ref":assignment,"revision":1,"ordinary_isolation":true
                    }),
                )?;
            }
            Ok(())
        })
        .unwrap();
}

/// The sibling's engine is still running: its worker slot is reserved.
fn hold_live(store: &Store, assignment: &str) {
    let attempt = format!("attempt-{assignment}");
    store
        .write(|db| {
            db.execute(
                "INSERT INTO capacity_reservations VALUES
                 (?,'fixture','fixture',?,?,'worker','reserved','now','now',NULL)",
                (&attempt, assignment, &attempt),
            )?;
            Ok(())
        })
        .unwrap();
}

fn head_of(root: &Path) -> String {
    let output = std::process::Command::new("/usr/bin/git")
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .current_dir(root)
        .args(["rev-parse", "HEAD"])
        .output()
        .unwrap();
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

fn worktree_state(store: &Store, assignment: &str) -> String {
    store
        .read(|db| {
            Ok(db.query_row(
                "SELECT state FROM assignment_worktrees WHERE assignment_ref=?",
                [assignment],
                |row| row.get(0),
            )?)
        })
        .unwrap()
}

fn node_status(store: &Store, assignment: &str) -> String {
    store
        .read(|db| {
            Ok(db.query_row(
                "SELECT status FROM runtime_nodes WHERE assignment_ref=?",
                [assignment],
                |row| row.get(0),
            )?)
        })
        .unwrap()
}

fn events_of(store: &Store, kind: &str) -> Vec<serde_json::Value> {
    store
        .read(|db| {
            let mut statement = db.prepare(
                "SELECT payload_json FROM runtime_events WHERE task_id='fixture' AND type=? ORDER BY id",
            )?;
            let rows = statement
                .query_map([kind], |row| row.get::<_, String>(0))?
                .collect::<Result<Vec<_>, _>>()?;
            Ok(rows
                .iter()
                .map(|raw| serde_json::from_str(raw).unwrap())
                .collect())
        })
        .unwrap()
}

/// Observed sequence: two parallel copies, an owner commit to other files
/// lands on the branch, one node completes while the other still writes.
#[test]
fn completed_copy_integrates_after_an_unrelated_commit_while_its_sibling_keeps_writing() {
    let fixture = Fixture::new();
    let (store, trees, owner) = setup(&fixture);
    let root = store.key().checkout_root().to_path_buf();
    select_ordinary(&store, &["a1", "a2"]);
    let emu = provision(&store, "fixture", &owner, "a1", &trees).unwrap();
    let phone = provision(&store, "fixture", &owner, "a2", &trees).unwrap();
    hold_live(&store, "a2");
    fs::write(phone.path().join("beta.txt"), "phone in progress\n").unwrap();
    fs::write(emu.path().join("alpha.txt"), "emulator evidence\n").unwrap();
    settle(&store, "a1");
    fs::write(root.join("unrelated.txt"), "owner commit\n").unwrap();
    git(&root, &["add", "--", "unrelated.txt"]);
    git(&root, &["commit", "-qm", "Owner commit while copies work"]);
    let head = head_of(&root);

    integrate_ready(&store, "fixture", &owner).unwrap();

    assert_eq!(
        fs::read(root.join("alpha.txt")).unwrap(),
        b"emulator evidence\n"
    );
    assert_eq!(fs::read(root.join("beta.txt")).unwrap(), b"base beta\n");
    assert_eq!(head_of(&root), head);
    assert_eq!(worktree_state(&store, "a1"), "integrated");
    assert_eq!(worktree_state(&store, "a2"), "bound");
    assert_eq!(node_status(&store, "a2"), "running");
    assert_eq!(
        fs::read(phone.path().join("beta.txt")).unwrap(),
        b"phone in progress\n"
    );
    let integrated = events_of(&store, "ASSIGNMENT_WORKTREE_INTEGRATED");
    assert_eq!(integrated.len(), 1);
    assert_eq!(integrated[0]["target_head"], head);
    assert!(events_of(&store, "ASSIGNMENT_WORKTREE_INTEGRATION_DEFERRED").is_empty());
}

/// A commit that changed a transferred file is rebased onto: a clean text
/// merge applies, and an overlapping edit becomes a recorded conflict for the
/// resolver instead of an unexplained refusal.
#[test]
fn committed_change_to_a_transferred_file_merges_with_the_completed_copy() {
    for overlapping in [false, true] {
        let fixture = Fixture::new();
        let (store, trees, owner) = setup(&fixture);
        let root = store.key().checkout_root().to_path_buf();
        fs::write(root.join("alpha.txt"), "one\ntwo\nthree\nfour\nfive\n").unwrap();
        git(&root, &["commit", "-qam", "Multi-line alpha"]);
        select_ordinary(&store, &["a1"]);
        let copy = provision(&store, "fixture", &owner, "a1", &trees).unwrap();
        fs::write(
            copy.path().join("alpha.txt"),
            "one\ntwo\nthree\nfour\nfive (copy)\n",
        )
        .unwrap();
        settle(&store, "a1");
        let committed = if overlapping {
            "one\ntwo\nthree\nfour\nfive (owner)\n"
        } else {
            "one (owner)\ntwo\nthree\nfour\nfive\n"
        };
        fs::write(root.join("alpha.txt"), committed).unwrap();
        git(&root, &["commit", "-qam", "Owner edits alpha"]);
        let head = head_of(&root);

        let result = integrate(&store, "fixture", &owner, "a1");
        if overlapping {
            assert_eq!(result.unwrap_err().code(), "assignment_worktree_conflict");
            assert_eq!(
                fs::read_to_string(root.join("alpha.txt")).unwrap(),
                committed
            );
            assert_eq!(
                fs::read_to_string(copy.path().join("alpha.txt")).unwrap(),
                "one\ntwo\nthree\nfour\nfive (copy)\n"
            );
            let conflicts = events_of(&store, "ASSIGNMENT_WORKTREE_CONFLICT");
            assert_eq!(conflicts.len(), 1);
            assert_eq!(conflicts[0]["target_head"], head);
            assert_eq!(conflicts[0]["paths"], json!(["alpha.txt"]));
            assert!(store
                .read(|db| active_conflict(db, "fixture"))
                .unwrap()
                .is_some());
        } else {
            result.unwrap();
            assert_eq!(
                fs::read_to_string(root.join("alpha.txt")).unwrap(),
                "one (owner)\ntwo\nthree\nfour\nfive (copy)\n"
            );
            let integrated = events_of(&store, "ASSIGNMENT_WORKTREE_INTEGRATED");
            assert_eq!(integrated[0]["target_head"], head);
            assert_eq!(integrated[0]["three_way"], true);
        }
    }
}

/// A refused transfer of one completed copy never stops the task: while a
/// sibling's worker is live the copy waits (`CheckoutWait`), and only after the
/// sibling finishes does the refusal take its ordinary route.
#[test]
fn refused_transfer_waits_for_a_live_sibling_instead_of_stopping_it() {
    let fixture = Fixture::new();
    let (store, trees, owner) = setup(&fixture);
    let root = store.key().checkout_root().to_path_buf();
    select_ordinary(&store, &["a1", "a2"]);
    let emu = provision(&store, "fixture", &owner, "a1", &trees).unwrap();
    let phone = provision(&store, "fixture", &owner, "a2", &trees).unwrap();
    hold_live(&store, "a2");
    fs::write(phone.path().join("beta.txt"), "phone in progress\n").unwrap();
    fs::write(emu.path().join("alpha.txt"), "emulator evidence\n").unwrap();
    settle(&store, "a1");
    // A real refusal: the destination no longer has the recorded branch checked out.
    git(&root, &["checkout", "-q", "-b", "elsewhere"]);

    for _ in 0..2 {
        assert_eq!(
            integrate_ready(&store, "fixture", &owner)
                .unwrap_err()
                .code(),
            "assignment_worktree_target_busy"
        );
    }
    let deferred = events_of(&store, "ASSIGNMENT_WORKTREE_INTEGRATION_DEFERRED");
    assert_eq!(deferred.len(), 1);
    assert_eq!(deferred[0]["reason"], "assignment_worktree_conflict");
    assert_eq!(deferred[0]["waiting_for"], json!(["a2"]));
    assert_eq!(worktree_state(&store, "a1"), "bound");
    assert_eq!(node_status(&store, "a2"), "running");
    assert_eq!(fs::read(root.join("alpha.txt")).unwrap(), b"base alpha\n");
    assert_eq!(
        fs::read(phone.path().join("beta.txt")).unwrap(),
        b"phone in progress\n"
    );
    assert!(events_of(&store, "ASSIGNMENT_WORKTREE_CONSULTATION_REQUESTED").is_empty());

    // The branch returns before the sibling ends: the waiting copy integrates.
    git(&root, &["checkout", "-q", "-"]);
    integrate_ready(&store, "fixture", &owner).unwrap();
    assert_eq!(worktree_state(&store, "a1"), "integrated");
    assert_eq!(
        fs::read(root.join("alpha.txt")).unwrap(),
        b"emulator evidence\n"
    );
    assert_eq!(node_status(&store, "a2"), "running");
}

/// With no live sibling left, a refusal is not deferred.
#[test]
fn refused_transfer_without_live_siblings_is_not_deferred() {
    let fixture = Fixture::new();
    let (store, trees, owner) = setup(&fixture);
    let root = store.key().checkout_root().to_path_buf();
    select_ordinary(&store, &["a1"]);
    let emu = provision(&store, "fixture", &owner, "a1", &trees).unwrap();
    fs::write(emu.path().join("alpha.txt"), "emulator evidence\n").unwrap();
    settle(&store, "a1");
    git(&root, &["checkout", "-q", "-b", "elsewhere"]);
    assert_ne!(
        integrate_ready(&store, "fixture", &owner)
            .err()
            .map(|error| error.code()),
        Some("assignment_worktree_target_busy")
    );
    assert!(events_of(&store, "ASSIGNMENT_WORKTREE_INTEGRATION_DEFERRED").is_empty());
    assert_eq!(worktree_state(&store, "a1"), "bound");
}

/// A sibling whose node already failed is not live, even while its worker slot
/// still waits for observed process exit: the refusal is not deferred behind it.
#[test]
fn refused_transfer_does_not_wait_for_a_failed_sibling() {
    let fixture = Fixture::new();
    let (store, trees, owner) = setup(&fixture);
    let root = store.key().checkout_root().to_path_buf();
    select_ordinary(&store, &["a1", "a2"]);
    let emu = provision(&store, "fixture", &owner, "a1", &trees).unwrap();
    provision(&store, "fixture", &owner, "a2", &trees).unwrap();
    hold_live(&store, "a2");
    store
        .write(|db| {
            db.execute(
                "UPDATE runtime_nodes SET status='failed' WHERE assignment_ref='a2'",
                [],
            )?;
            Ok(())
        })
        .unwrap();
    fs::write(emu.path().join("alpha.txt"), "emulator evidence\n").unwrap();
    settle(&store, "a1");
    git(&root, &["checkout", "-q", "-b", "elsewhere"]);
    assert_ne!(
        integrate_ready(&store, "fixture", &owner)
            .err()
            .map(|error| error.code()),
        Some("assignment_worktree_target_busy")
    );
    assert!(events_of(&store, "ASSIGNMENT_WORKTREE_INTEGRATION_DEFERRED").is_empty());
    assert_eq!(worktree_state(&store, "a1"), "bound");
}

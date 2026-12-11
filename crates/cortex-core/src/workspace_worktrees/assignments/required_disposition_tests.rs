// An earlier release asked the owner about a copy and the owner kept its transfer
// required. That answer stays in force: a clean transfer is integrated, and one that
// conflicts with a later owner change is kept separately by the runtime, never asked
// about again.
#[test]
fn an_earlier_required_transfer_is_integrated_when_clean() {
    exercise_required_disposition(false);
}

#[test]
fn an_earlier_required_transfer_that_conflicts_is_kept_separately_by_the_runtime() {
    exercise_required_disposition(true);
}

fn exercise_required_disposition(conflict: bool) {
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
        // The first node's result was accepted.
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
    let first = store
        .write(|db| {
            disposition::earlier_release_question_tx(db, "fixture", "a1", "assignment_worktree_unintegrated")
        })
        .unwrap()
        .expect("earlier question");
    integrate_ready(&store, "fixture", &owner).unwrap();
    assert!(store
        .write(|db| crate::lifecycle::waits::answer_selected_tx(
            db,
            "fixture",
            &first,
            "Keep integration required",
            "elicitation",
            None,
            Some(1),
        ))
        .unwrap());
    let key = store.key().clone();
    drop(store);
    let store = Store::open(key, OpenMode::Initialize).unwrap();
    let owner = store
        .write(|db| ownership::acquire_tx(db, "fixture", "resumed-owner", Some(owner.epoch)))
        .unwrap();
    assert!(store
        .read(|db| required_disposition(db, "fixture"))
        .unwrap());
    assert!(store
        .read(|db| pending_dependencies(db, "fixture", 2, "overlapping"))
        .unwrap());
    let root = store.key().checkout_root();
    if conflict {
        fs::write(root.join("alpha.txt"), "owner change\n").unwrap();
    }
    integrate_ready(&store, "fixture", &owner).unwrap();
    integrate_ready(&store, "fixture", &owner).unwrap();
    store
        .read(|db| {
            assert!(!required_disposition(db, "fixture")?);
            assert!(!pending_disposition(db, "fixture")?);
            assert!(!pending_dependencies(db, "fixture", 2, "overlapping")?);
            let open: i64 = db.query_row(
                "SELECT count(*) FROM pending_questions WHERE task_id='fixture' AND status='open'",
                [],
                |row| row.get(0),
            )?;
            assert_eq!(open, 0, "no new owner question");
            let integrated: i64 = db.query_row(
                "SELECT count(*) FROM runtime_events WHERE task_id='fixture' AND type='ASSIGNMENT_WORKTREE_INTEGRATED'",
                [],
                |row| row.get(0),
            )?;
            let kept: i64 = db.query_row(
                "SELECT count(*) FROM runtime_events WHERE task_id='fixture'
                 AND type='ASSIGNMENT_WORKTREE_RETIRED'
                 AND json_extract(payload_json,'$.reason')='runtime_retained_checkout'",
                [],
                |row| row.get(0),
            )?;
            assert_eq!((integrated, kept), if conflict { (0, 1) } else { (1, 0) });
            Ok(())
        })
        .unwrap();
    if conflict {
        // Both versions survive untouched.
        assert_eq!(
            fs::read_to_string(root.join("alpha.txt")).unwrap(),
            "owner change\n"
        );
        assert_eq!(
            fs::read_to_string(source.path().join("alpha.txt")).unwrap(),
            "retained work\n"
        );
    } else {
        assert_eq!(
            fs::read_to_string(root.join("alpha.txt")).unwrap(),
            "retained work\n"
        );
        store.read(|db| require_integrated(db, "fixture")).unwrap();
    }
}

// A copy whose ignored build output cannot be transferred is kept separately with that
// output; nothing lands in the project and no owner question is opened.
#[test]
fn an_unobserved_ignored_output_stays_with_its_copy_kept_by_the_runtime() {
    let fixture = Fixture::new();
    let (store, trees, owner) = setup(&fixture);
    let root = store.key().checkout_root();
    fs::write(root.join(".gitignore"), "*.apk\n").unwrap();
    git(root, &["add", ".gitignore"]);
    git(root, &["commit", "-qm", "Ignore build output"]);
    store
        .write(|db| {
            event_tx(db, "fixture", "ASSIGNMENT_WORKTREE_SELECTED",
                json!({"assignment_ref":"a1","revision":1,"ordinary_isolation":true}))?;
            Ok(())
        })
        .unwrap();
    let source = provision(&store, "fixture", &owner, "a1", &trees).unwrap();
    fs::write(source.path().join("app.apk"), b"retained ignored bytes").unwrap();
    settle(&store, "a1");
    store
        .write(|db| {
            db.execute("UPDATE runtime_tasks SET revision=2 WHERE task_id='fixture'", [])?;
            event_tx(db, "fixture", "PLAN_ACCEPTED", json!({"revision":2}))?;
            Ok(())
        })
        .unwrap();
    integrate_ready(&store, "fixture", &owner).unwrap();
    integrate_ready(&store, "fixture", &owner).unwrap();
    store
        .read(|db| {
            assert!(!pending_disposition(db, "fixture")?);
            assert!(!unsettled(db, "fixture")?);
            let counts: (i64, i64, i64) = db.query_row(
                "SELECT sum(type='USER_QUESTION_REQUESTED'),sum(type='ASSIGNMENT_WORKTREE_INTEGRATED'),
                        sum(type='CHECKOUT_DISPOSITION_DECIDED_BY_RUNTIME')
                 FROM runtime_events WHERE task_id='fixture'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )?;
            assert_eq!(counts, (0, 0, 1));
            Ok(())
        })
        .unwrap();
    assert!(!root.join("app.apk").exists());
    assert_eq!(
        fs::read(source.path().join("app.apk")).unwrap(),
        b"retained ignored bytes"
    );
}

// A checkout card an earlier release opened as the runtime is parked and settled by the
// runtime itself on the next consultation pass: the copy is kept separately, without a
// coordinator turn and without a new owner question.
#[test]
fn an_earlier_runtime_checkout_card_is_settled_by_the_runtime() {
    let fixture = Fixture::new();
    let (store, trees, owner) = setup(&fixture);
    let source = provision(&store, "fixture", &owner, "a1", &trees).unwrap();
    fs::write(source.path().join("alpha.txt"), "preserved work\n").unwrap();
    settle(&store, "a1");
    store.write(|db| {
        db.execute("UPDATE runtime_tasks SET revision=2 WHERE task_id='fixture'", [])?;
        event_tx(db, "fixture", "PLAN_ACCEPTED", json!({"revision":2}))?;
        let old = disposition::earlier_release_question_tx(db, "fixture", "a1", "assignment_worktree_unintegrated")?
            .expect("earlier question");
        db.execute("UPDATE runtime_events SET payload_json=json_set(payload_json,'$.asked_by','runtime')
            WHERE task_id='fixture' AND type='USER_QUESTION_REQUESTED'
              AND json_extract(payload_json,'$.question_id')=?", [&old])?;
        Ok(())
    }).unwrap();
    let key = store.key().clone();
    drop(store);
    let store = Store::open(key, OpenMode::Initialize).unwrap();
    assert!(store
        .write(|db| consultation::begin(db, "fixture", &owner))
        .unwrap()
        .is_none());
    store.read(|db| {
        let (open, superseded): (i64, i64) = db.query_row(
            "SELECT sum(status='open'),sum(status='superseded') FROM pending_questions WHERE task_id='fixture'",
            [], |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        assert_eq!((open, superseded), (0, 1));
        let types: Vec<String> = db.prepare(
            "SELECT type FROM runtime_events WHERE task_id='fixture' AND type IN
              ('ASSIGNMENT_WORKTREE_CONSULTATION_STARTED','ASSIGNMENT_WORKTREE_CONSULTATION_SETTLED',
               'CHECKOUT_DISPOSITION_DECIDED_BY_RUNTIME','ASSIGNMENT_WORKTREE_RETIRED') ORDER BY id",
        )?.query_map([], |row| row.get(0))?.collect::<Result<_, _>>()?;
        assert_eq!(types, ["ASSIGNMENT_WORKTREE_CONSULTATION_SETTLED",
            "CHECKOUT_DISPOSITION_DECIDED_BY_RUNTIME", "ASSIGNMENT_WORKTREE_RETIRED"]);
        let outcome: String = db.query_row(
            "SELECT json_extract(payload_json,'$.outcome') FROM runtime_events
             WHERE task_id='fixture' AND type='ASSIGNMENT_WORKTREE_CONSULTATION_SETTLED'",
            [], |row| row.get(0),
        )?;
        assert_eq!(outcome, "runtime_preserved");
        assert!(!unsettled(db, "fixture")?);
        Ok(())
    }).unwrap();
    assert_eq!(fs::read_to_string(source.path().join("alpha.txt")).unwrap(), "preserved work\n");
}

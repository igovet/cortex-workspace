#[test]
fn reproducible_source_only_outputs_retire_without_an_owner_question() {
    exercise_reproducible_checkout(None);
}

#[test]
fn reproducible_markers_do_not_hide_declared_or_unproved_outputs() {
    for case in [
        "declared",
        "symlink-marker",
        "unknown",
        "bad-npm",
        "bad-venv",
    ] {
        exercise_reproducible_checkout(Some(case));
    }
}

fn exercise_reproducible_checkout(blocker: Option<&str>) {
    let fixture = Fixture::new();
    let (store, trees, owner) = setup(&fixture);
    let canonical = store.key().checkout_root();
    let npm = "apps/nested/frontend";
    let venv = "apps/nested/python/environment";
    let build = "apps/nested/rust/out";
    let tag = b"Signature: 8a477f597d28d172789f06886806bc55\n";
    let lock = json!({
        "name":"fixture","lockfileVersion":3,"packages":{
            "":{"name":"fixture","dependencies":{"demo":"1.0.0"}},
            "node_modules/demo":{
                "version":"1.0.0","resolved":"https://registry.npmjs.org/demo/-/demo-1.0.0.tgz",
                "integrity":"sha512-fixture",
            }
        }
    });
    fs::create_dir_all(canonical.join(npm)).unwrap();
    fs::write(
        canonical.join(npm).join("package-lock.json"),
        lock.to_string(),
    )
    .unwrap();
    fs::write(
        canonical.join(".gitignore"),
        "node_modules/\n/apps/nested/python/environment/\n/apps/nested/rust/out/\n",
    )
    .unwrap();
    git(canonical, &["add", "."]);
    git(
        canonical,
        &["commit", "-qm", "Declare fixture package inputs"],
    );
    store
        .write(|db| {
            event_tx(
                db,
                "fixture",
                "ASSIGNMENT_WORKTREE_SELECTED",
                json!({
                    "assignment_ref":"a1","revision":1,"ordinary_isolation":true,
                }),
            )?;
            Ok(())
        })
        .unwrap();
    let source = provision(&store, "fixture", &owner, "a1", &trees).unwrap();
    let source_root = source.path();
    for dir in [
        format!("{npm}/node_modules/.bin"),
        format!("{npm}/node_modules/demo/bin"),
        format!("{venv}/bin"),
        format!("{venv}/lib/python3.13/site-packages/demo"),
        format!("{build}/debug/deps"),
    ] {
        fs::create_dir_all(source_root.join(dir)).unwrap();
    }
    let mut hidden = lock.clone();
    hidden["packages"].as_object_mut().unwrap().remove("");
    if blocker == Some("bad-npm") {
        hidden["packages"]["node_modules/demo"]["version"] = json!("2.0.0");
    }
    fs::write(
        source_root
            .join(npm)
            .join("node_modules/.package-lock.json"),
        hidden.to_string(),
    )
    .unwrap();
    fs::write(
        source_root.join(npm).join("node_modules/demo/bin/main.js"),
        b"locally installed",
    )
    .unwrap();
    std::os::unix::fs::symlink(
        "../demo/bin/main.js",
        source_root.join(npm).join("node_modules/.bin/demo"),
    )
    .unwrap();
    let config = if blocker == Some("bad-venv") {
        "home = garbage\n"
    } else {
        "home = /usr/bin\ninclude-system-site-packages = false\nversion = 3.13.2\n"
    };
    fs::write(source_root.join(venv).join("pyvenv.cfg"), config).unwrap();
    std::os::unix::fs::symlink(
        "/usr/bin/python3",
        source_root.join(venv).join("bin/python"),
    )
    .unwrap();
    std::os::unix::fs::symlink("lib", source_root.join(venv).join("lib64")).unwrap();
    fs::write(
        source_root
            .join(venv)
            .join("lib/python3.13/site-packages/demo/__init__.py"),
        b"local wheel",
    )
    .unwrap();
    if blocker == Some("symlink-marker") {
        let marker = fixture.0.join("valid-tag");
        fs::write(&marker, tag).unwrap();
        std::os::unix::fs::symlink(marker, source_root.join(build).join("CACHEDIR.TAG")).unwrap();
    } else {
        fs::write(source_root.join(build).join("CACHEDIR.TAG"), tag).unwrap();
    }
    let artifact = format!("{build}/debug/deps/deliverable.apk");
    fs::write(source_root.join(&artifact), b"fixture build output").unwrap();
    if blocker == Some("unknown") {
        fs::write(
            source_root.join(venv).join("owner-notes.txt"),
            b"owner authored",
        )
        .unwrap();
    }
    // A real source-only install is safe, as is a distinct canonical build cache.
    fs::create_dir_all(canonical.join(build).join("debug/deps")).unwrap();
    fs::write(canonical.join(&artifact), b"other build output").unwrap();

    settle(&store, "a1");
    store
        .write(|db| {
            db.execute(
                "UPDATE runtime_nodes SET status='cancelled',result_json=NULL
             WHERE task_id='fixture' AND revision=1 AND node_id='first'",
                [],
            )?;
            let goal = if blocker == Some("declared") {
                format!("Deliver {artifact}")
            } else {
                "Continue with the remaining source work".to_owned()
            };
            db.execute(
                "UPDATE runtime_tasks SET revision=2,goal=? WHERE task_id='fixture'",
                [&goal],
            )?;
            event_tx(db, "fixture", "PLAN_ACCEPTED", json!({"revision":2}))?;
            Ok(())
        })
        .unwrap();
    integrate_ready(&store, "fixture", &owner).unwrap();
    store
        .read(|db| {
            // A cancelled attempt never reaches the owner: a copy the runtime cannot
            // retire is kept separately (folder and branch stay), unasked.
            assert!(!pending_disposition(db, "fixture")?);
            if blocker.is_none() {
                require_integrated(db, "fixture")?;
                let retained: String = db.query_row(
                    "SELECT payload_json FROM runtime_events WHERE task_id='fixture'
                 AND type='ASSIGNMENT_WORKTREE_IGNORED_RETAINED'",
                    [],
                    |row| row.get(0),
                )?;
                let payload: serde_json::Value = serde_json::from_str(&retained)?;
                assert_eq!(
                    payload["directories"],
                    json!([format!("{npm}/node_modules"), venv, build])
                );
                assert_eq!(
                    disposition::require_purge_safe(db, "fixture")
                        .unwrap_err()
                        .code(),
                    "assignment_worktree_retained_checkout"
                );
            } else {
                let kept: String = db.query_row(
                    "SELECT json_extract(payload_json,'$.reason') FROM runtime_events
                     WHERE task_id='fixture' AND type='ASSIGNMENT_WORKTREE_RETIRED'",
                    [],
                    |row| row.get(0),
                )?;
                assert_eq!(kept, busy_transfer::UNACCEPTED);
                assert_eq!(
                    disposition::require_purge_safe(db, "fixture")
                        .unwrap_err()
                        .code(),
                    "assignment_worktree_retained_checkout"
                );
            }
            Ok(())
        })
        .unwrap();
    assert_eq!(
        fs::read(source_root.join(&artifact)).unwrap(),
        b"fixture build output"
    );
    assert_eq!(
        fs::read(canonical.join(&artifact)).unwrap(),
        b"other build output"
    );
    assert!(!canonical.join(npm).join("node_modules").exists());
    assert!(!canonical.join(venv).exists());
}

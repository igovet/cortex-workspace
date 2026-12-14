//! A retained checkout wait can dispatch an isolated worker with its current inputs.
use super::handoff_pump::{events, node, wait, DIAGNOSTIC};
use super::*;
use rusqlite::OptionalExtension;

pub(super) fn git(root: &Path, args: &[&str]) -> String {
    let output = std::process::Command::new("/usr/bin/git")
        .args(args)
        .current_dir(root)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

pub(super) async fn start(
    service: &Service,
    project: &str,
    description: &str,
    key: &str,
) -> CoreResult<String> {
    let created = service
        .workspace(command(
            project,
            "tasks.create",
            json!(project),
            &format!("create-{key}"),
            json!({"description":description,"checkout":{"kind":"main"}}),
        ))
        .await?;
    let card = created["target"]
        .as_str()
        .expect("created draft")
        .to_owned();
    service
        .workspace(command(
            project,
            "tasks.start",
            json!(card),
            &format!("start-{key}"),
            json!({}),
        ))
        .await?;
    Ok(card)
}

pub(super) async fn runtime_task(store: &Store, card: &str) -> String {
    wait("draft binds to a runtime task", || {
        store.read(|db| {
            Ok(db.query_row(
                "SELECT e.runtime_task_id FROM workspace_tasks w JOIN workspace_executions e USING(execution_id)
                 WHERE w.task_id=?",
                [card], |r| r.get::<_, String>(0),
            ).optional()?)
        }).unwrap()
    }).await
}

async fn visible_wait(
    service: &Service,
    project: &str,
    card: &str,
    node_id: &str,
    reason: &str,
) -> CoreResult<bool> {
    let task = service
        .native_query(json!({
            "protocol":{"major":2,"mapping":2},"requestId":"check-lease-wait",
            "projectId":project,"operation":"tasks.get","payload":{"id":card}
        }))
        .await?;
    let waits = task["data"]["value"]["orchestrationWaits"].as_array();
    assert_eq!(task["data"]["value"]["taskId"], card, "{task}");
    Ok(waits.is_some_and(|waits| {
        waits
            .iter()
            .any(|entry| entry["node"] == node_id && entry["reason"] == reason)
    }))
}

pub(super) async fn run() -> CoreResult<()> {
    let fixture = Fixture::new();
    let root = fixture.0.join("project");
    for (name, body) in [
        ("scenario.txt", "main-review-lease-hold"),
        ("target.txt", "committed target\n"),
        ("input.txt", "committed input\n"),
        ("staged.txt", "committed stage\n"),
        ("review.txt", "before review\n"),
        ("expected-review.txt", "review change\n"),
        (
            "expected-target.txt",
            "owner dirty content\nworker change\n",
        ),
    ] {
        std::fs::write(root.join(name), body)?;
    }
    git(&root, &["add", "-A"]);
    git(
        &root,
        &[
            "-c",
            "user.name=Lease Fixture",
            "-c",
            "user.email=lease@invalid",
            "commit",
            "-qm",
            "base",
        ],
    );
    let head = git(&root, &["rev-parse", "HEAD"]);
    std::fs::write(root.join("target.txt"), "owner dirty content\n")?;
    std::fs::write(root.join("input.txt"), "current dirty input\n")?;
    std::fs::write(root.join("staged.txt"), "owner staged content\n")?;
    git(&root, &["add", "staged.txt"]);
    std::fs::write(root.join("untracked.txt"), "owner untracked content\n")?;
    std::fs::create_dir(root.join(".dirty-inputs"))?;
    for number in 0..92 {
        std::fs::write(
            root.join(format!(".dirty-inputs/{number}")),
            number.to_string(),
        )?;
    }
    let config = fixture.config();
    std::fs::create_dir(&config.state_dir)?;
    std::fs::write(
        config.state_dir.join("machine.json"),
        json!({"worktreeRoot":fixture.0.join("isolated")}).to_string(),
    )?;
    let service = Service::bind_native(config, Arc::new(Routes)).await?;
    let project = service.register(&root, "Checkout lease fixture").await?["projectId"]
        .as_str()
        .unwrap()
        .to_owned();
    service.activate(&project).await?;
    let runner = tokio::spawn(service.clone().serve());
    let store = fixture.store();
    let review_card = start(&service, &project, "Review the separate change", "review").await?;
    let review_task = runtime_task(&store, &review_card).await;
    *DIAGNOSTIC.lock().unwrap() = Some((root.clone(), review_task.clone()));
    let review_packet = wait("checkout-bound review opens", || {
        if !root.join(".git/main-review-held").exists() {
            return None;
        }
        events(&store, &review_task, "REVIEW_PACKET").pop()
    })
    .await;
    assert_eq!(
        review_packet.1["binding"]["kind"], "checkout",
        "{review_packet:?}"
    );
    assert!(events(&store, &review_task, "NATIVE_WRITER_TURN_CHANGES")
        .iter()
        .any(|(_, event)| event["changed_paths_reason"] == "turn_outcome_unknown"));
    let writer_card = start(&service, &project, "Resolve first use check", "writer").await?;
    let writer = runtime_task(&store, &writer_card).await;
    wait("old plan is accepted before its next advance", || {
        root.join(".git/main-review-admission-held")
            .exists()
            .then_some(())
    })
    .await;
    // Simulate the durable wait written by an older service before this fixture's first advance.
    let historic_wait = store.write(|db| {
        let state: String = db.query_row(
            "SELECT state FROM runtime_tasks WHERE task_id=?",
            [&writer],
            |r| r.get(0),
        )?;
        assert_eq!(state, "PLAN_READY");
        cortex_core::access::switch_tx(db, &writer, "auto", "lease-fixture", "acp_set_mode")?;
        cortex_core::lifecycle::event_tx(
            db,
            &writer,
            "NATIVE_WRITE_CONFLICT_WAITING",
            json!({
                "node":"resolve_first_use_check","holder_task":review_task,
                "paths":[root.join("target.txt")]
            }),
        )
    })?;
    assert!(
        visible_wait(
            &service,
            &project,
            &writer_card,
            "resolve_first_use_check",
            "file_scope"
        )
        .await?
    );
    *DIAGNOSTIC.lock().unwrap() = Some((root.clone(), writer.clone()));
    std::fs::write(root.join(".git/main-review-admission-release"), "")?;
    let selected = wait(
        "retained wait is followed by isolated assignment selection",
        || events(&store, &writer, "ASSIGNMENT_WORKTREE_SELECTED").pop(),
    )
    .await;
    assert!(selected.0 > historic_wait);
    assert_eq!(selected.1["ordinary_isolation"], true, "{selected:?}");
    wait(
        "isolated worker reads dirty inputs, writes and submits",
        || {
            node(&store, &writer, "resolve_first_use_check")
                .filter(|(status, _, _)| status == "completed")
        },
    )
    .await;
    let bound = events(&store, &writer, "ASSIGNMENT_WORKTREE_BOUND")
        .pop()
        .unwrap();
    assert_eq!(bound.1["assignment_ref"], selected.1["assignment_ref"]);
    assert!(
        !visible_wait(
            &service,
            &project,
            &writer_card,
            "resolve_first_use_check",
            "file_scope"
        )
        .await?
    );
    assert!(events(&store, &writer, "ASSIGNMENT_WORKTREE_INTEGRATED").is_empty());
    assert!(events(&store, &review_task, "VERIFICATION_PASSED").is_empty());
    assert_eq!(
        std::fs::read_to_string(root.join("target.txt"))?,
        "owner dirty content\n"
    );
    let review_running: bool = store.read(|db| {
        Ok(db.query_row(
            "SELECT EXISTS(SELECT 1 FROM runtime_tasks t JOIN runtime_nodes n USING(task_id)
              JOIN delegation_provisioning p ON p.task_id=t.task_id AND p.idempotency_key=n.assignment_ref
              WHERE t.task_id=? AND t.state='REVIEWING' AND n.stage='review'
                AND n.status='running' AND p.status='ready')",
            [&review_task], |r| r.get(0),
        )?)
    })?;
    assert!(review_running);
    std::fs::write(root.join(".git/main-review-release"), "")?;
    let checked = wait("original checkout review verifies", || {
        events(&store, &review_task, "VERIFICATION_PASSED").pop()
    })
    .await;
    let integrated = wait("isolated edit integrates after the original hold", || {
        events(&store, &writer, "ASSIGNMENT_WORKTREE_INTEGRATED").pop()
    })
    .await;
    assert!(checked.0 < integrated.0);
    wait("integrated edit passes its own verification", || {
        events(&store, &writer, "VERIFICATION_PASSED").pop()
    })
    .await;
    assert_eq!(
        std::fs::read_to_string(root.join("target.txt"))?,
        "owner dirty content\nworker change\n"
    );
    assert_eq!(
        std::fs::read_to_string(root.join("input.txt"))?,
        "current dirty input\n"
    );
    assert_eq!(
        std::fs::read_to_string(root.join("untracked.txt"))?,
        "owner untracked content\n"
    );
    assert_eq!(
        git(&root, &["diff", "--cached", "--name-only"]),
        "staged.txt"
    );
    assert_eq!(git(&root, &["show", ":staged.txt"]), "owner staged content");
    assert_eq!(git(&root, &["rev-parse", "HEAD"]), head);
    service.stop().await?;
    runner.await.unwrap()?;
    *DIAGNOSTIC.lock().unwrap() = None;
    Ok(())
}

pub(super) async fn four_editors(overlap: bool) -> CoreResult<()> {
    use sha2::{Digest, Sha256};
    let hash = |s: &str| format!("{:x}", Sha256::digest(s.as_bytes()));
    let fixture = Fixture::new();
    let root = fixture.0.join("project");
    let base = (0..60)
        .map(|i| format!("line {i:02}\n"))
        .collect::<String>();
    let path = "four-way.txt";
    for (name, body) in [
        (path, base.as_str()),
        (
            "scenario.txt",
            if overlap {
                "four-editor-hold-conflict"
            } else {
                "four-editor-hold-clean"
            },
        ),
        ("fixture-root.txt", root.to_str().unwrap()),
        ("review.txt", "before review\n"),
        ("expected-review.txt", "review change\n"),
        ("owner-staged.txt", "baseline\n"),
    ] {
        std::fs::write(root.join(name), body)?;
    }
    git(&root, &["add", "-A"]);
    git(
        &root,
        &[
            "-c",
            "user.name=Merge Fixture",
            "-c",
            "user.email=merge@invalid",
            "commit",
            "-qm",
            "Exact base",
        ],
    );
    std::fs::write(root.join("owner-staged.txt"), "owner staging\n")?;
    git(&root, &["add", "owner-staged.txt"]);
    let index = git(&root, &["ls-files", "--stage"]);
    let head = git(&root, &["rev-parse", "HEAD"]);
    let config = fixture.config();
    std::fs::create_dir(&config.state_dir)?;
    std::fs::write(
        config.state_dir.join("machine.json"),
        json!({"worktreeRoot":fixture.0.join("isolated")}).to_string(),
    )?;
    let service = Service::bind_native(config, Arc::new(Routes)).await?;
    let project = service
        .register(&root, "Four independent working copies")
        .await?["projectId"]
        .as_str()
        .unwrap()
        .to_owned();
    service.activate(&project).await?;
    let runner = tokio::spawn(service.clone().serve());
    let store = fixture.store();
    let guard = start(&service, &project, "Hold canonical review", "guard").await?;
    let guard = runtime_task(&store, &guard).await;
    *DIAGNOSTIC.lock().unwrap() = Some((root.clone(), guard.clone()));
    wait("canonical checkout review is running", || {
        root.join(".git/main-review-held").exists().then(|| {
            assert_eq!(
                events(&store, &guard, "REVIEW_PACKET").last().unwrap().1["binding"]["kind"],
                "checkout"
            );
        })
    })
    .await;
    let mut tasks = Vec::new();
    for i in 0..4 {
        let card = start(
            &service,
            &project,
            &format!("Edit one independent block {i}"),
            &format!("editor-{i}"),
        )
        .await?;
        let task = runtime_task(&store, &card).await;
        assert!(!tasks.iter().any(|(id, _)| id == &task));
        tasks.push((task, card));
    }
    let mut bindings = std::collections::BTreeSet::new();
    let mut copies = Vec::new();
    for (i, (task, _)) in tasks.iter().enumerate() {
        *DIAGNOSTIC.lock().unwrap() = Some((root.clone(), task.clone()));
        let bound = wait(
            "distinct isolated checkout is bound and worker is held",
            || {
                if root.join(format!(".git/four-editor-{i}-held")).exists() {
                    events(&store, task, "ASSIGNMENT_WORKTREE_BOUND").pop()
                } else {
                    None
                }
            },
        )
        .await;
        let copy: String = store.read(|db| {
            Ok(db.query_row(
                "SELECT json_extract(plan_json,'$.path') FROM assignment_worktrees
              WHERE task_id=? AND state='bound'",
                [task],
                |row| row.get(0),
            )?)
        })?;
        let copy = PathBuf::from(copy);
        assert_ne!(copy, root);
        assert!(bindings.insert(copy.clone()));
        let block = if overlap && i == 3 { 2 } else { 2 + i * 15 };
        let incoming = base.replace(&format!("line {block:02}"), &format!("edit from {i}"));
        assert_eq!(std::fs::read_to_string(copy.join(path))?, incoming);
        copies.push((copy, block, incoming, bound.0));
    }
    assert_eq!(std::fs::read_to_string(root.join(path))?, base);
    std::fs::write(root.join(".git/main-review-release"), "")?;
    let checked = wait("guard review is settled", || {
        events(&store, &guard, "VERIFICATION_PASSED").pop()
    })
    .await;
    let mut expected = base.clone();
    let mut integration_events = Vec::new();
    let mut conflict_event = None;
    for (i, ((task, card), (copy, block, incoming, bound))) in tasks.iter().zip(&copies).enumerate()
    {
        *DIAGNOSTIC.lock().unwrap() = Some((root.clone(), task.clone()));
        std::fs::write(root.join(format!(".git/four-editor-{i}-release")), "")?;
        if overlap && i == 3 {
            let conflict = wait(
                "shared block conflicts with the earlier integrated version",
                || events(&store, task, "ASSIGNMENT_WORKTREE_CONFLICT").pop(),
            )
            .await;
            assert!(*bound < conflict.0);
            let versions = &conflict.1["files"][0];
            assert_eq!(versions["path"], path);
            assert_eq!(versions["base_sha256"], hash(&base));
            assert_eq!(versions["target_sha256"], hash(&expected));
            assert_eq!(versions["source_sha256"], hash(incoming));
            assert!(events(&store, task, "ASSIGNMENT_WORKTREE_INTEGRATED").is_empty());
            conflict_event = Some(conflict.0);
        } else {
            let integrated = wait("isolated edit integrates", || {
                events(&store, task, "ASSIGNMENT_WORKTREE_INTEGRATED").pop()
            })
            .await;
            assert!(*bound < integrated.0 && checked.0 < integrated.0);
            expected = expected.replace(&format!("line {block:02}"), &format!("edit from {i}"));
            assert_eq!(integrated.1["path_hashes"][path], hash(&expected));
            assert_eq!(integrated.1["three_way"], i > 0);
            integration_events.push(integrated.0);
            let verified = wait("integrated edit passes canonical verification", || {
                events(&store, task, "VERIFICATION_PASSED").pop()
            })
            .await;
            assert!(integrated.0 < verified.0);
        }
        let visible = service
            .native_query(json!({
                "protocol":{"major":2,"mapping":2},"requestId":"four-editors",
                "projectId":project,"operation":"tasks.get","payload":{"id":card}
            }))
            .await?;
        assert_eq!(
            visible["data"]["value"]["taskId"].as_str(),
            Some(card.as_str())
        );
        assert_eq!(std::fs::read_to_string(root.join(path))?, expected);
        assert_eq!(std::fs::read_to_string(copy.join(path))?, *incoming);
        assert_eq!(git(&root, &["ls-files", "--stage"]), index);
        assert_eq!(git(&root, &["rev-parse", "HEAD"]), head);
    }
    println!(
        "{}",
        json!({
            "probe":"four-editors","changed_path":path,"overlap":overlap,
            "checkout_bind_events":copies.iter().map(|(_,_,_,event)|*event).collect::<Vec<_>>(),
            "integration_events":integration_events,"conflict_event":conflict_event,
            "canonical_content_sha256":hash(&expected),"index_unchanged":true,
            "separate_isolated_checkouts":bindings.len()
        })
    );
    if let Some(script) = std::env::var_os("CORTEX_FOUR_EDITOR_BROWSER") {
        let status = tokio::process::Command::new("node")
            .arg(script)
            .arg(service.socket_path())
            .arg(&project)
            .arg(if overlap { "conflict" } else { "clean" })
            .args(tasks.iter().map(|(_, card)| card))
            .status()
            .await?;
        assert!(
            status.success(),
            "four-editor browser observation failed: {status}"
        );
    }
    service.stop().await?;
    runner.await.unwrap()?;
    *DIAGNOSTIC.lock().unwrap() = None;
    Ok(())
}

pub(super) async fn review_during_writer() -> CoreResult<()> {
    let fixture = Fixture::new();
    let root = fixture.0.join("project");
    std::fs::create_dir(root.join("files"))?;
    for (name, body) in [
        ("scenario.txt", "review-writer-overlap-hold"),
        ("files/shared.txt", "committed bytes\n"),
        ("files/peer-only.txt", "unrelated bytes\n"),
        ("expected-reviewed.txt", "previous outcome\n"),
        ("expected-peer.txt", "peer output\n"),
        ("fixture-root.txt", root.to_str().unwrap()),
    ] {
        std::fs::write(root.join(name), body)?;
    }
    git(&root, &["add", "-A"]);
    git(
        &root,
        &[
            "-c",
            "user.name=Review Fixture",
            "-c",
            "user.email=review@invalid",
            "commit",
            "-qm",
            "base",
        ],
    );

    let config = fixture.config();
    std::fs::create_dir(&config.state_dir)?;
    std::fs::write(
        config.state_dir.join("machine.json"),
        json!({"worktreeRoot":fixture.0.join("isolated")}).to_string(),
    )?;
    let service = Service::bind_native(config, Arc::new(Routes)).await?;
    let project = service.register(&root, "Review overlap fixture").await?["projectId"]
        .as_str()
        .unwrap()
        .to_owned();
    service.activate(&project).await?;
    let runner = tokio::spawn(service.clone().serve());
    let store = fixture.store();
    let review_card = start(
        &service,
        &project,
        "Check the previous outcome read only",
        "recheck",
    )
    .await?;
    let review = runtime_task(&store, &review_card).await;
    *DIAGNOSTIC.lock().unwrap() = Some((root.clone(), review.clone()));
    wait("read-only recheck executes after its baseline", || {
        (root.join(".git/recheck-entered").exists()
            && !events(&store, &review, "EXECUTION_BASELINE").is_empty())
        .then_some(())
    })
    .await;
    std::fs::write(root.join("files/shared.txt"), "previous outcome\n")?;
    // Load the interrupted-outcome evidence an older native session retained.
    store.write(|db| {
        cortex_core::lifecycle::event_tx(
            db,
            &review,
            "NATIVE_PROJECT_CHANGED",
            json!({
                "path":"files/shared.txt","operation":"modified",
                "sha256":"ec1ea12fed8ec331e3fa5dcd6f51ed4109a23ab4865221f387ad0e1645a44ed7"
            }),
        )?;
        cortex_core::lifecycle::event_tx(
            db,
            &review,
            "NATIVE_WRITER_TURN_CHANGES",
            json!({
                "turn":"prior-unobserved-writer","native_mutation":true,
                "changed_paths_complete":false,"changed_paths_reason":"turn_outcome_unknown"
            }),
        )?;
        Ok(())
    })?;
    let writer_card = start(&service, &project, "Composer Markdown writer", "composer").await?;
    let writer = runtime_task(&store, &writer_card).await;
    let (_, writer_assignment, _) = wait("overlapping composer is active on main", || {
        if !root.join(".git/composer-entered").exists() {
            return None;
        }
        node(&store, &writer, "composer_markdown").filter(|(status, _, _)| status == "running")
    })
    .await;
    let historic_wait = store.write(|db| {
        cortex_core::lifecycle::event_tx(
            db,
            &review,
            "NATIVE_WRITE_CONFLICT_WAITING",
            json!({
                "node":"review","holder_task":writer,"holder_node":"composer_markdown",
                "holder_assignment":writer_assignment,"paths":[root]
            }),
        )
    })?;
    std::fs::write(root.join(".git/recheck-release"), "")?;
    let started = wait("reviewer reads while the composer is still active", || {
        root.join(".git/reviewer-entered")
            .exists()
            .then(|| events(&store, &review, "REVIEW_STARTED").pop())
            .flatten()
    })
    .await;
    assert!(started.0 > historic_wait);
    assert_eq!(
        node(&store, &writer, "composer_markdown").unwrap().0,
        "running"
    );
    let review_root = PathBuf::from(std::fs::read_to_string(root.join(".git/reviewer-entered"))?);
    assert_ne!(review_root, root);
    assert!(events(&store, &writer, "ASSIGNMENT_WORKTREE_SELECTED").is_empty());
    let selected = events(&store, &review, "REVIEW_WORKTREE_SELECTED")
        .pop()
        .unwrap();
    let bound = events(&store, &review, "REVIEW_WORKTREE_BOUND")
        .pop()
        .unwrap();
    assert!(historic_wait < selected.0 && selected.0 < bound.0 && bound.0 < started.0);
    let packet = events(&store, &review, "REVIEW_PACKET").pop().unwrap();
    // Unknown turn attribution retains the declared-scope binding: the exact
    // reviewed file must match, while the composer's unrelated file is context.
    assert_eq!(packet.1["binding"]["kind"], "task_files", "{packet:?}");
    assert_eq!(
        packet.1["binding"]["scope"], "declared_scopes",
        "{packet:?}"
    );
    assert_eq!(
        packet.1["binding"]["scopes"],
        json!(["files/shared.txt"]),
        "{packet:?}"
    );
    assert_eq!(
        packet.1["binding"]["paths"],
        json!(["files/shared.txt"]),
        "{packet:?}"
    );
    assert_eq!(
        packet.1["binding"]["reason"], "turn_outcome_unknown",
        "{packet:?}"
    );
    assert!(events(&store, &review, "REVIEW_WORKTREE_DEFERRED").is_empty());
    assert_eq!(
        std::fs::read_to_string(root.join("files/peer-only.txt"))?,
        "unrelated peer bytes\n"
    );

    std::fs::write(root.join(".git/composer-release"), "")?;
    wait(
        "overlapping writer changes the canonical reviewed file",
        || {
            (std::fs::read_to_string(root.join("files/shared.txt"))
                .ok()?
                .as_str()
                == "peer output\n")
                .then_some(())
        },
    )
    .await;
    assert_eq!(
        std::fs::read_to_string(review_root.join("files/shared.txt"))?,
        "previous outcome\n"
    );
    assert_eq!(
        std::fs::read_to_string(root.join("files/peer-only.txt"))?,
        "unrelated peer bytes\n"
    );
    std::fs::write(root.join(".git/review-release"), "")?;
    let rejected = wait("canonical verification rejects old reviewed bytes", || {
        events(&store, &review, "VERIFICATION_REVISION_CHANGED").pop()
    })
    .await;
    assert!(rejected.0 > started.0);
    assert!(events(&store, &review, "WORKER_COMPLETED")
        .iter()
        .any(|(id, event)| *id > started.0
            && *id < rejected.0
            && event["assignment_ref"] == started.1["assignment_ref"]));
    assert!(events(&store, &review, "VERIFICATION_PASSED").is_empty());
    service.stop().await?;
    runner.await.unwrap()?;
    *DIAGNOSTIC.lock().unwrap() = None;
    Ok(())
}

pub(super) async fn hybrid_sprint() -> CoreResult<()> {
    use base64::Engine as _;
    let png = base64::engine::general_purpose::STANDARD
        .decode(peer::SPRINT_FIXTURE_PNG)
        .expect("valid PNG fixture");
    let fixture = Fixture::new();
    let root = fixture.0.join("project");
    std::fs::create_dir(root.join(".design-evidence"))?;
    std::fs::create_dir(root.join("native"))?;
    for (name, body) in [
        ("scenario.txt", "sprint-dirty-parallel-hold"),
        (".design-evidence/.keep", ""),
        ("native/.keep", ""),
        ("Cargo.lock", "committed lock data\n"),
        ("expected-lock.txt", "owner lock data\nworker lock update\n"),
        ("expected-native.txt", "pub const VERIFIED: bool = true;\n"),
        ("expected-emulator.txt", "emulator completed\n"),
        (".gitignore", "/.design-evidence/\n"),
    ] {
        std::fs::write(root.join(name), body)?;
    }
    std::fs::write(root.join("expected-design.png"), &png)?;
    git(&root, &["add", "-A"]);
    git(&root, &["add", "-f", ".design-evidence/.keep"]);
    git(
        &root,
        &[
            "-c",
            "user.name=Queue Fixture",
            "-c",
            "user.email=queue@invalid",
            "commit",
            "-qm",
            "base",
        ],
    );
    git(&root, &["branch", "-M", "main"]);
    let head = git(&root, &["rev-parse", "HEAD"]);
    std::fs::write(root.join("Cargo.lock"), "owner lock data\n")?;
    std::fs::write(root.join("owner-notes.txt"), "leave this untracked\n")?;
    let config = fixture.config();
    std::fs::create_dir(&config.state_dir)?;
    std::fs::write(
        config.state_dir.join("machine.json"),
        json!({"worktreeRoot":fixture.0.join("isolated")}).to_string(),
    )?;
    let service = Service::bind_native(config, Arc::new(Routes)).await?;
    let project = service.register(&root, "Dirty sprint checkout").await?["projectId"]
        .as_str()
        .unwrap()
        .to_owned();
    service.activate(&project).await?;
    let sprint = machine(
        &service,
        "product.sprint",
        &project,
        json!({
            "action":"create","description":"Run independent sprint checks","runMode":"hybrid",
            "targetBranch":"main","checkout":{"kind":"main"}
        }),
    )
    .await["sprintId"]
        .clone();
    let mut cards = Vec::new();
    for (key, description) in [
        ("emulator", "Check emulator and design artifacts"),
        ("native", "Implement native sprint checks"),
    ] {
        let reply = service
            .workspace(command(
                &project,
                "tasks.create",
                json!(project),
                &format!("dirty-sprint-{key}"),
                json!({"description":description,"checkout":{"kind":"main"}}),
            ))
            .await?;
        let card = reply["target"].as_str().unwrap().to_owned();
        machine(
            &service,
            "product.task",
            &project,
            json!({
                "action":"sprint","taskId":card,"sprintId":sprint,"dependencies":[]
            }),
        )
        .await;
        cards.push(card);
    }
    machine(
        &service,
        "product.sprint",
        &project,
        json!({
            "action":"patch","sprintId":sprint,"patch":{
                "planning":"created","materializedVersion":1,"queueState":"running","taskIds":cards
            }
        }),
    )
    .await;
    let runner = tokio::spawn(service.clone().serve());
    let store = fixture.store();
    let first = runtime_task(&store, &cards[0]).await;
    let second = runtime_task(&store, &cards[1]).await;
    *DIAGNOSTIC.lock().unwrap() = Some((root.clone(), second.clone()));
    let left = events(&store, &first, "SPRINT_PARALLEL_ADMITTED")
        .pop()
        .unwrap()
        .1;
    let right = events(&store, &second, "SPRINT_PARALLEL_ADMITTED")
        .pop()
        .unwrap()
        .1;
    assert!(left["batch_id"].is_string());
    assert_eq!(left["batch_id"], right["batch_id"]);
    assert_eq!(left["members"], json!(cards));
    assert_eq!(left["members"], right["members"]);
    assert!(left["cohort"].is_null() && right["cohort"].is_null());
    wait(
        "emulator worker and later member's accepted plan are both live",
        || {
            (root.join(".git/sprint-dirty-first-held").exists()
                && root.join(".git/sprint-dirty-admission-held").exists())
            .then_some(())
        },
    )
    .await;
    let retained = store.write(|db| {
        let state: String = db.query_row("SELECT state FROM runtime_tasks WHERE task_id=?", [&second], |row| row.get(0))?;
        assert_eq!(state, "PLAN_READY");
        cortex_core::lifecycle::event_tx(db, &second, "NATIVE_WRITE_CONFLICT_WAITING", json!({
            "node":"lock_step","holder_task":first,"paths":[root.join("Cargo.lock")],"sprint_settlement":true
        }))
    })?;
    assert_eq!(
        events(&store, &second, "NATIVE_WRITE_CONFLICT_WAITING")
            .pop()
            .unwrap()
            .0,
        retained
    );
    // The upgraded projection rechecks the old wait without displaying it as
    // a live checkout hold or inventing a dependency for either member.
    assert!(
        !visible_wait(
            &service,
            &project,
            &cards[1],
            "lock_step",
            "sprint_settlement"
        )
        .await?
    );
    std::fs::write(root.join(".git/sprint-dirty-release-admission"), "")?;
    wait(
        "both later-member writers finish in isolation during the emulator turn",
        || {
            ["lock_step", "native_step", "native_evidence"]
                .iter()
                .all(|id| {
                    node(&store, &second, id).is_some_and(|(state, _, _)| state == "completed")
                })
                .then_some(())
        },
    )
    .await;
    let mut selected = events(&store, &second, "ASSIGNMENT_WORKTREE_SELECTED");
    assert_eq!(selected.len(), 3, "{selected:?}");
    assert!(selected
        .iter()
        .all(|(id, row)| *id > retained && row["ordinary_isolation"] == true));
    let bound = events(&store, &second, "ASSIGNMENT_WORKTREE_BOUND");
    assert_eq!(bound.len(), 3);
    for (_, binding) in bound {
        let idx = selected
            .iter()
            .position(|(_, row)| row["assignment_ref"] == binding["assignment_ref"])
            .unwrap();
        selected.swap_remove(idx);
    }
    assert_eq!(node(&store, &first, "emulator_check").unwrap().0, "running");
    assert!(events(&store, &first, "SPRINT_PARALLEL_WRITER_RELEASED").is_empty());
    let transferred_before_release = wait(
        "disjoint effects reach the shared checkout during the emulator turn",
        || {
            let events = events(&store, &second, "ASSIGNMENT_WORKTREE_INTEGRATED");
            (events.len() == 3).then_some(events)
        },
    )
    .await;
    assert_eq!(node(&store, &first, "emulator_check").unwrap().0, "running");
    assert!(
        !visible_wait(
            &service,
            &project,
            &cards[1],
            "lock_step",
            "sprint_settlement"
        )
        .await?
    );
    assert_eq!(
        std::fs::read_to_string(root.join("Cargo.lock"))?,
        "owner lock data\nworker lock update\n"
    );
    assert!(root.join("native/new.rs").exists());
    assert!(root.join(".design-evidence/native.png").exists());

    std::fs::write(root.join(".git/sprint-dirty-release-first"), "")?;
    let first_check = wait("emulator and design artifacts pass verification", || {
        events(&store, &first, "VERIFICATION_PASSED").pop()
    })
    .await;
    wait(
        "earlier verified task reaches the Hybrid result boundary",
        || {
            events(&store, &first, "TASK_STATE_CHANGED")
                .iter()
                .any(|(_, row)| row["state"] == "COMPLETED")
                .then_some(())
        },
    )
    .await;
    let closed = machine(
        &service,
        "product.task",
        &project,
        json!({"action":"close","choice":"as_is","confirmed":true,"taskId":cards[0]}),
    )
    .await;
    assert_eq!(closed["done"], true, "{closed}");
    let release = wait("earlier hybrid writer releases the checkout", || {
        events(&store, &first, "SPRINT_PARALLEL_WRITER_RELEASED").pop()
    })
    .await;
    assert!(first_check.0 < release.0);
    let second_check = wait(
        "canonical native outputs pass independent verification",
        || events(&store, &second, "VERIFICATION_PASSED").pop(),
    )
    .await;
    let integrated = events(&store, &second, "ASSIGNMENT_WORKTREE_INTEGRATED");
    assert_eq!(integrated.len(), 3);
    assert_eq!(integrated, transferred_before_release);
    assert!(integrated
        .iter()
        .all(|(event, _)| *event < release.0 && *event < second_check.0));
    for task in [&first, &second] {
        assert!(!events(&store, task, "REVIEW_PACKET").is_empty());
        store.read(|db| {
            let (edges, accepted_reviews): (i64, i64) = db.query_row(
                "SELECT coalesce(sum(CASE WHEN n.stage='execution' THEN json_array_length(n.dependencies_json) END),0),
                    count(CASE WHEN n.stage='review' AND n.status='completed'
                        AND json_extract(n.result_json,'$.verdict')='APPROVE' THEN 1 END)
                 FROM runtime_nodes n JOIN runtime_tasks t USING(task_id)
                 WHERE n.task_id=? AND n.revision=t.revision",
                [task], |row| Ok((row.get(0)?, row.get(1)?)),
            )?;
            assert_eq!(edges, 0, "the old sprint wait added a dependency");
            assert_eq!(accepted_reviews, 1, "the verification must follow an accepted independent review");
            Ok(())
        })?;
    }
    for (path, expected) in [
        ("Cargo.lock", "owner lock data\nworker lock update\n"),
        ("native/new.rs", "pub const VERIFIED: bool = true;\n"),
        ("emulator.txt", "emulator completed\n"),
        ("owner-notes.txt", "leave this untracked\n"),
    ] {
        assert_eq!(std::fs::read_to_string(root.join(path))?, expected);
    }
    for path in [
        ".design-evidence/emulator.png",
        ".design-evidence/native.png",
    ] {
        assert_eq!(std::fs::read(root.join(path))?, png);
        assert_eq!(git(&root, &["check-ignore", path]), path);
    }
    assert_eq!(git(&root, &["rev-parse", "HEAD"]), head);
    assert!(git(&root, &["diff", "--cached", "--name-only"]).is_empty());
    service.stop().await?;
    runner.await.unwrap()?;
    *DIAGNOSTIC.lock().unwrap() = None;
    Ok(())
}

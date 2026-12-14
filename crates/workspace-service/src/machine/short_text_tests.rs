//! Injected runs only: no engine, CLI or model starts here. The ACP run itself
//! is covered with the no-model fake engine in `tests/short_text_engine.rs`.
use super::*;
use std::os::unix::fs::DirBuilderExt;
use std::sync::{Arc, Mutex as StdMutex};

fn temp(name: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "cw-short-text-{name}-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::DirBuilder::new()
        .mode(0o700)
        .recursive(true)
        .create(&root)
        .unwrap();
    root.canonicalize().unwrap()
}
fn route() -> ShortTextRoute {
    ShortTextRoute {
        engine: "claude-agent-acp".into(),
        model: "haiku".into(),
        connection: "cn_000000000001".into(),
        tier: "light",
        used: Some(10.0),
        reason: "least_used",
    }
}
/// A run that answers `answer` and keeps the prompt it was given.
fn answering(
    answer: std::result::Result<&'static str, &'static str>,
) -> (Chosen, Arc<StdMutex<String>>) {
    let seen = Arc::new(StdMutex::new(String::new()));
    let keep = seen.clone();
    let chosen = Chosen {
        route: route(),
        run: Box::new(move |prompt, _| {
            *keep.lock().unwrap() = prompt.to_owned();
            answer.map(str::to_owned)
        }),
    };
    (chosen, seen)
}
fn log_text(state: &Path) -> String {
    std::fs::read_to_string(state.join("logs/short-text.log")).unwrap_or_default()
}

#[test]
fn a_model_title_is_saved_as_generated_and_the_choice_is_logged_without_text() {
    let dir = temp("title");
    let state = dir.join("state");
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&state)
        .unwrap();
    let (c, seen) = answering(Ok("\"Title: Retry\u{202E} failed\u{200B} uploads.\""));
    let reply = title_job(
        &state,
        "project",
        "task_1",
        "PRIVATE uploads sometimes fail, please add a retry",
        Ok(c),
        || false,
        Duration::from_secs(10),
    );
    assert_eq!(reply["source"], "model");
    assert_eq!(reply["saved"], true);
    assert_eq!(reply["route"]["model"], "haiku");
    assert_eq!(reply["route"]["reason"], "least_used");
    assert!(seen
        .lock()
        .unwrap()
        .contains("PRIVATE uploads sometimes fail"));
    let saved = super::super::native::product(&state, "project").unwrap();
    // Bidirectional overrides and zero-width characters never reach a title.
    assert_eq!(saved["tasks"]["task_1"]["title"], "Retry failed uploads");
    assert_eq!(saved["tasks"]["task_1"]["titleState"], "generated");
    let log = log_text(&state);
    assert!(
        log.contains("short_text_selected") && log.contains("short_text_generated"),
        "{log}"
    );
    assert!(
        log.contains("\"model\":\"haiku\"") && log.contains("\"connection\":\"cn_000000000001\"")
    );
    assert!(
        !log.contains("PRIVATE") && !log.contains("Retry failed"),
        "{log}"
    );
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn without_a_route_or_an_answer_the_fallback_title_is_saved_as_not_generated() {
    let dir = temp("fallback");
    let state = dir.join("state");
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&state)
        .unwrap();
    let reply = title_job(
        &state,
        "project",
        "task_1",
        "make the \u{2066}upload\u{2069} retry on failure. Then log it.",
        Err("no_route"),
        || false,
        Duration::from_secs(1),
    );
    assert_eq!(reply["source"], "fallback");
    assert_eq!(reply["reason"], "no_route");
    let saved = super::super::native::product(&state, "project").unwrap();
    assert_eq!(
        saved["tasks"]["task_1"]["title"],
        "Make the upload retry on failure"
    );
    assert_eq!(saved["tasks"]["task_1"]["titleState"], "failed");
    assert!(log_text(&state).contains("\"outcome\":\"no_route\""));
    // A run that times out, asks for a permission or is refused falls back too.
    for reason in [
        "timeout",
        "permission_requested",
        "codex_hardening_unavailable",
    ] {
        let (c, _) = answering(Err(reason));
        let reply = title_job(
            &state,
            "project",
            "task_2",
            "x",
            Ok(c),
            || false,
            Duration::from_secs(1),
        );
        assert_eq!(
            (reply["source"].as_str(), reply["reason"].as_str()),
            (Some("fallback"), Some(reason))
        );
        assert!(log_text(&state).contains(&format!("\"outcome\":\"{reason}\"")));
    }
    // A retry may then replace the fallback.
    let (c, _) = answering(Ok("Upload retry"));
    let reply = title_job(
        &state,
        "project",
        "task_1",
        "x",
        Ok(c),
        || false,
        Duration::from_secs(10),
    );
    assert_eq!(reply["saved"], true);
    let saved = super::super::native::product(&state, "project").unwrap();
    assert_eq!(saved["tasks"]["task_1"]["titleState"], "generated");
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn an_owner_title_or_a_held_machine_lock_is_never_overwritten_or_waited_on() {
    let dir = temp("owner");
    let state = dir.join("state");
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&state)
        .unwrap();
    assert!(!save_title(
        &state,
        "project",
        "t",
        "Model",
        true,
        || true,
        Duration::from_secs(1)
    )
    .unwrap());
    settings::write_json(
        &product_path(&state, "project").unwrap(),
        &json!({"tasks":{"u":{"title":"Mine","titleState":"user"}}}),
    )
    .unwrap();
    assert!(!save_title(
        &state,
        "project",
        "u",
        "Model",
        true,
        || false,
        Duration::from_secs(1)
    )
    .unwrap());
    let held = settings::Lock::new(&state, "machine.lock").unwrap();
    let started = Instant::now();
    assert!(!save_title(
        &state,
        "project",
        "t",
        "Model",
        true,
        || false,
        Duration::from_millis(300)
    )
    .unwrap());
    assert!(started.elapsed() < Duration::from_secs(3));
    drop(held);
    let saved = super::super::native::product(&state, "project").unwrap();
    assert_eq!(saved["tasks"]["u"]["title"], "Mine");
    assert!(saved["tasks"]["t"].is_null());
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn answers_are_shaped_and_unusable_ones_rejected() {
    assert_eq!(
        title_of("```\nAdd dark mode\n```").as_deref(),
        Some("Add dark mode")
    );
    assert_eq!(
        title_of("# Task title: «Добавить тёмную тему»").as_deref(),
        Some("Добавить тёмную тему")
    );
    assert_eq!(title_of("   \n "), None);
    assert_eq!(title_of("\u{FEFF}\u{200B}\u{202A}"), None);
    assert!(title_of(&"word ".repeat(60)).unwrap().chars().count() <= 80);
    assert_eq!(fallback_title(""), "Untitled task");
    assert!(fallback_title(&"a".repeat(100)).ends_with('…'));
    for c in [
        '\u{202A}',
        '\u{202E}',
        '\u{2066}',
        '\u{2069}',
        '\u{200B}',
        '\u{200F}',
        '\u{FEFF}',
        '\u{061C}',
        '\u{E0001}',
    ] {
        assert!(is_format(c), "{c:?}");
    }
    for c in ['a', 'é', 'Ж', '…', ' ', '\u{00A0}'] {
        assert!(!is_format(c), "{c:?}");
    }
}

#[test]
fn integration_templates_use_git_identifiers_not_prose() {
    let changes = Changes {
        untracked: vec!["src/échantillon`\nя.rs".into()],
        ..Changes::default()
    };
    let draft = integration_text("pr", &changes);
    assert_eq!(draft["title"], "Update 1 file");
    assert_eq!(
        draft["body"],
        "Changed files:\n- `src/\\u{e9}chantillon\\u{60}\\u{a}\\u{44f}.rs` (new)"
    );
    let saved = saved_pr(None, "Texte saisi par le propriétaire".into());
    assert_eq!(saved["text"]["title"], "Apply task changes");
    assert_eq!(saved["text"]["body"], "Texte saisi par le propriétaire");
    assert_eq!(saved["source"], "saved");
}

#[test]
fn private_files_are_named_and_never_read() {
    for path in [
        ".env",
        ".env.local",
        "deploy/id_rsa",
        "id_dsa.pub",
        "keys/id_ecdsa",
        "id_ed25519",
        "tls/server.pem",
        "a.key",
        "store.p12",
        "cert.pfx",
        ".netrc",
        "web/.npmrc",
        ".pypirc",
        "infra/prod.tfvars",
        "terraform.tfstate",
        "terraform.tfstate.backup",
        "kubeconfig",
        "kubeconfig.yaml",
        ".kube/config",
        "home/.kube/config",
        "credentials",
        "aws/credentials.json",
        "gcp/service-account-prod.json",
        "service-account.json",
        ".htpasswd",
        "app.keystore",
        "release.jks",
        "my_secret.txt",
        "API_TOKEN",
        "Passwords.csv",
        // A well-known key name is a prefix: copies and public halves are still keys.
        "id_rsa_fake",
        "keys/ID_RSA.pub",
    ] {
        assert!(private_name(path), "{path}");
    }
    for path in [
        "src/main.rs",
        "README.md",
        "config/settings.toml",
        "kube/deploy.yaml",
        "docs/keys.md",
        "Cargo.toml",
        // Exact well-known names, never a substring of another name.
        "fake_id_rsa",
        "tests/rsa_test.py",
        "docs/notes.env.md",
    ] {
        assert!(!private_name(path), "{path}");
    }
}

fn sh(dir: &Path, args: &[&str]) {
    let status = std::process::Command::new("git")
        .args([
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@example.invalid",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("HOME", dir)
        .output()
        .unwrap();
    assert!(
        status.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&status.stderr)
    );
}
fn repository(dir: &Path) -> PathBuf {
    let repo = dir.join("repo");
    std::fs::create_dir(&repo).unwrap();
    sh(&repo, &["init", "-q", "-b", "main"]);
    std::fs::create_dir_all(repo.join("src")).unwrap();
    std::fs::write(repo.join("src/upload.rs"), "fn upload() {}\n").unwrap();
    std::fs::write(repo.join("README.md"), "readme\n").unwrap();
    sh(&repo, &["add", "."]);
    sh(&repo, &["commit", "-q", "-m", "base"]);
    sh(&repo, &["checkout", "-q", "-b", "cw/task"]);
    std::fs::write(
        repo.join("src/upload.rs"),
        "fn upload() { retry(3); }\nfn retry(n: u32) {}\n",
    )
    .unwrap();
    sh(&repo, &["commit", "-q", "-am", "work"]);
    std::fs::write(repo.join("README.md"), "readme\nRetries uploads.\n").unwrap();
    std::fs::write(repo.join(".env.local"), "TOKEN=do-not-send\n").unwrap();
    sh(&repo, &["add", ".env.local"]);
    std::fs::write(repo.join("notes.txt"), "untracked\n").unwrap();
    repo
}

#[tokio::test]
async fn squash_draft_uses_actual_text_but_not_private_files() {
    let dir = temp("integration");
    let state = dir.join("state");
    let repo = repository(&dir);
    let changes = changes(&repo, "squash", "main", &[], &mut Git::new())
        .await
        .unwrap();
    let (chosen, seen) = answering(Ok(
        "Subject: Retry uploads\n\nBody: Retry a failed upload up to three times.",
    ));
    let reply = integration_job(&state, "squash", Ok(changes), || Ok(chosen));
    assert_eq!(reply["source"], "model");
    assert!(reply["reason"].is_null());
    assert_eq!(reply["route"]["model"], "haiku");
    assert_eq!(
        reply["text"]["message"],
        "Retry uploads\n\nRetry a failed upload up to three times."
    );
    let prompt = seen.lock().unwrap();
    assert!(prompt.contains("src/upload.rs") && prompt.contains("+fn upload() { retry(3); }"));
    assert!(prompt.contains("notes.txt") && !prompt.contains("+untracked"));
    assert!(!prompt.contains(".env.local") && !prompt.contains("do-not-send"));
    std::fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn commit_fallback_has_a_reason_and_keeps_the_selected_paths() {
    let dir = temp("integration-fallback");
    let state = dir.join("state");
    let repo = repository(&dir);
    let pending = vec!["README.md".to_owned(), "notes.txt".to_owned()];
    for (chosen, reason) in [
        (Err("no_route"), "no_route"),
        (Ok(answering(Err("timeout")).0), "timeout"),
        (
            Ok(answering(Ok("Subject with no body")).0),
            "unusable_answer",
        ),
    ] {
        let changes = changes(&repo, "commit", "", &pending, &mut Git::new())
            .await
            .unwrap();
        assert!(changes.excerpt.contains("+Retries uploads."));
        assert!(!changes.excerpt.contains("retry(3)") && !changes.excerpt.contains("do-not-send"));
        let reply = integration_job(&state, "commit", Ok(changes), || chosen);
        assert_eq!(reply["source"], "fallback");
        assert_eq!(reply["reason"], reason);
        assert_eq!(
            reply["text"]["message"],
            "Update 2 files\n\nChanged files:\n- `README.md` (+1 -0)\n- `notes.txt` (new)"
        );
    }
    let changes = changes(&repo, "pr", "main", &[], &mut Git::new())
        .await
        .unwrap();
    let reply = integration_job(&state, "pr", Ok(changes), || {
        panic!("PR uses its existing draft path")
    });
    assert_eq!(reply["source"], "template");
    assert_eq!(reply["text"]["title"], "Update 4 files");
    let reply = integration_job(&state, "commit", Err(refuse("git_failed", "x")), || {
        panic!("no input")
    });
    assert_eq!(reply["reason"], "changes_unreadable");
    assert_eq!(reply["text"], json!({}));
    std::fs::remove_dir_all(&dir).unwrap();
}

fn git_routes() -> &'static StdMutex<Vec<(PathBuf, Chosen)>> {
    static ROUTES: OnceLock<StdMutex<Vec<(PathBuf, Chosen)>>> = OnceLock::new();
    ROUTES.get_or_init(Default::default)
}

pub(in crate::machine) fn set_git_route(root: &Path, chosen: Chosen) {
    git_routes().lock().unwrap().push((root.to_owned(), chosen));
}

pub(super) fn git_route(root: &Path) -> Option<std::result::Result<Chosen, &'static str>> {
    let mut routes = git_routes().lock().unwrap();
    let index = routes.iter().position(|(path, _)| path == root)?;
    Some(Ok(routes.swap_remove(index).1))
}

fn draft_config(base: &Path) -> crate::Config {
    crate::Config {
        runtime_dir: base.join("run"),
        state_dir: base.join("state"),
        allowed_root: base.to_owned(),
        launch: crate::LaunchSpec::bare(),
        request_timeout: Duration::from_secs(5),
        shutdown_timeout: Duration::from_millis(150),
        event_capacity: 128,
    }
}

async fn poll_draft(root: &Path, config: &crate::Config, job: &Value) -> Value {
    let poll = json!({"action":"short_text_poll","jobId":job});
    tokio::time::timeout(Duration::from_secs(8), async {
        loop {
            let result = run(root, "p", &config.state_dir, &poll, config)
                .await
                .unwrap();
            if result["state"] == "done" {
                break result;
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn checkout_commit_draft_is_taskless_and_uses_distinct_index_or_worktree_data() {
    let base = temp("checkout-draft");
    let root = repository(&base);
    let config = draft_config(&base);
    sh(&root, &["reset", "--", ".env.local"]);
    sh(&root, &["add", "--", "README.md"]);
    std::fs::write(
        root.join("README.md"),
        "readme\nAdds preview before upload.\n",
    )
    .unwrap();

    let mut prompts = Vec::new();
    for (expected, excluded) in [
        ("Retries uploads.", "Adds preview"),
        ("Adds preview", "Retries uploads."),
    ] {
        let (chosen, seen) = answering(Ok(
            "Explain upload behavior\n\nDescribe the upload change in detail.",
        ));
        set_git_route(&root, chosen);
        let started = run(
            &root,
            "p",
            &config.state_dir,
            &json!({"action":"draft_checkout_commit","checkoutId":"p:main"}),
            &config,
        )
        .await
        .unwrap();
        let wrong = json!({"action":"short_text_poll","jobId":started["jobId"],"taskId":"t"});
        assert_eq!(
            run(&root, "p", &config.state_dir, &wrong, &config)
                .await
                .unwrap_err()
                .code,
            "unknown_job"
        );
        let result = poll_draft(&root, &config, &started["jobId"]).await;
        assert_eq!(result["source"], "model");
        assert_eq!(
            result["text"]["message"],
            "Explain upload behavior\n\nDescribe the upload change in detail."
        );
        let prompt = seen.lock().unwrap().clone();
        assert!(prompt.contains(expected) && !prompt.contains(excluded));
        assert!(!prompt.contains(".env.local"));
        prompts.push(prompt);
        sh(&root, &["reset", "--", "README.md"]);
    }
    assert_ne!(prompts[0], prompts[1]);
    assert!(!prompts[0].contains("notes.txt") && prompts[1].contains("notes.txt"));
    std::fs::remove_dir_all(base).unwrap();
}

#[tokio::test]
async fn git_diff_prompt_is_bounded_and_filters_credential_like_lines() {
    let base = temp("bounded-draft");
    let root = repository(&base);
    sh(&root, &["reset", "--", ".env.local"]);
    let text = format!(
        "readme\npassword = \"example-do-not-send\"\n{}",
        "é fairly long line\n".repeat(1000)
    );
    std::fs::write(root.join("README.md"), text).unwrap();
    let changes = changes(&root, "checkout_commit", "", &[], &mut Git::new())
        .await
        .unwrap();
    assert!(changes.excerpt.len() <= MAX_PATCH);
    assert!(
        changes.excerpt.contains("[truncated]") && changes.excerpt.contains("+é fairly long line")
    );
    let prompt = commit_prompt(&changes);
    assert!(
        prompt.contains("[credential-like line omitted]")
            && !prompt.contains("example-do-not-send")
    );
    let generated = format!("  Markdown\n\n- {}\u{202E}", "é".repeat(6000));
    let body = push_body(&generated);
    assert!(body.starts_with("  Markdown\n\n- "));
    assert!(body.len() <= MAX_PUSH_SUMMARY && !body.contains('\u{202E}'));
    std::fs::remove_dir_all(base).unwrap();
}

#[test]
fn confirmed_push_summary_is_kept_whole_or_refused_never_shortened() {
    // Multi-byte text exactly at the byte limit, with an invisible control the
    // limit does not count, is kept whole without the control.
    let at_limit = format!(
        "  Markdown\n\n- {}",
        "é".repeat((MAX_PUSH_SUMMARY - 14) / 2)
    );
    assert_eq!(at_limit.len(), MAX_PUSH_SUMMARY);
    assert_eq!(
        confirmed_push_body(&format!("\u{202E}{at_limit}")).unwrap(),
        at_limit
    );
    let over = format!("{at_limit}é");
    assert_eq!(
        confirmed_push_body(&over).unwrap_err().code,
        "push_summary_too_long"
    );
    assert_eq!(confirmed_push_body("").unwrap(), "");
}

#[tokio::test]
async fn push_summary_model_gets_outgoing_subjects_bodies_and_stats_only() {
    let base = temp("outgoing");
    let root = repository(&base);
    let config = draft_config(&base);
    sh(&root, &["remote", "add", "origin", "./unused.git"]);
    assert_eq!(
        outgoing(&mut Git::new(), &root, "origin", "cw/task")
            .await
            .err()
            .unwrap()
            .code,
        "push_baseline_unavailable"
    );
    sh(
        &root,
        &["update-ref", "refs/remotes/origin/cw/task", "main"],
    );
    sh(
        &root,
        &[
            "commit",
            "--only",
            "-m",
            "Corriger le chargement",
            "-m",
            "Le chargement est réparé.",
            "-m",
            "token=not-for-the-model",
            "--",
            "README.md",
        ],
    );

    let (chosen, seen) = answering(Ok(
        "## Changes\n\nRetry uploads and explain loading behavior.",
    ));
    set_git_route(&root, chosen);
    let started = run(&root, "p", &config.state_dir, &json!({"action":"draft_push_summary","checkoutId":"p:main","remote":"origin","branch":"cw/task"}), &config).await.unwrap();
    let reply = poll_draft(&root, &config, &started["jobId"]).await;
    assert_eq!(reply["source"], "model");
    assert_eq!(
        reply["text"],
        json!({"body":"## Changes\n\nRetry uploads and explain loading behavior."})
    );
    let prompt = seen.lock().unwrap();
    for expected in [
        "Outgoing commit count: 2",
        "Subject: work",
        "Subject: Corriger le chargement",
        "Le chargement est réparé.",
        "1 file changed",
    ] {
        assert!(prompt.contains(expected), "missing {expected}");
    }
    for excluded in [
        "Subject: base",
        "not-for-the-model",
        "./unused.git",
        "+Retries uploads.",
    ] {
        assert!(!prompt.contains(excluded), "unexpected {excluded}");
    }
    sh(
        &root,
        &["update-ref", "refs/remotes/origin/cw/task", "HEAD"],
    );
    assert_eq!(
        outgoing(&mut Git::new(), &root, "origin", "cw/task")
            .await
            .err()
            .unwrap()
            .code,
        "no_outgoing_commits"
    );
    let reply = push_job(&config.state_dir, Ok("outgoing".to_owned()), || {
        Err("engine_unavailable")
    });
    assert_eq!(reply["source"], "fallback");
    assert_eq!(reply["reason"], "engine_unavailable");
    assert_eq!(reply["text"], json!({}));
    std::fs::remove_dir_all(base).unwrap();
}

#[tokio::test]
async fn push_context_caps_commit_count_and_utf8_bytes() {
    let base = temp("outgoing-bound");
    let root = repository(&base);
    sh(&root, &["remote", "add", "origin", "./unused.git"]);
    // New destination: use the other local refs of that remote, not all history.
    sh(&root, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
    sh(&root, &["reset", "--", ".env.local"]);
    for index in 0..=MAX_OUTGOING {
        sh(
            &root,
            &[
                "commit",
                "--allow-empty",
                "-qm",
                &format!("Outgoing fixture {index:02}"),
            ],
        );
    }
    let mut git = Git::new().local_draft();
    let read = outgoing(&mut git, &root, "origin", "cw/task")
        .await
        .unwrap();
    assert!(read.contains("Outgoing commit count: 21"));
    assert!(read.contains("Subject: Outgoing fixture 20"));
    assert!(!read.contains("Subject: Outgoing fixture 00"));
    assert!(read.ends_with(TRUNCATED));
    sh(
        &root,
        &[
            "commit",
            "--amend",
            "--allow-empty",
            "-qm",
            "Outgoing fixture 20",
            "-m",
            &"évidence for the summary\n".repeat(1200),
        ],
    );
    let read = outgoing(&mut git, &root, "origin", "cw/task")
        .await
        .unwrap();
    let context = read.split_once("Outgoing commit count: 21\n").unwrap().1;
    assert!(context.len() <= MAX_PUSH_CONTEXT && context.ends_with(TRUNCATED));
    assert!(context.contains("évidence for the summary"));
    std::fs::remove_dir_all(base).unwrap();
}

#[test]
fn a_job_runs_once_per_task_and_purpose_and_is_polled_by_id() {
    let (a, fresh) = begin("p-jobs", "t", "title");
    assert!(fresh);
    let (b, again) = begin("p-jobs", "t", "title");
    assert_eq!((a.as_str(), again), (b.as_str(), false));
    let (c, other) = begin("p-jobs", "t", "commit");
    assert!(other && c != a);
    finish(&a, json!({"state":"done"}));
    let (d, after) = begin("p-jobs", "t", "title");
    assert!(after && d != a);
}

#[test]
fn draft_jobs_are_shared_only_for_the_same_method_target_paths_and_remote() {
    let paths = vec!["a.rs".to_owned(), "b.rs".to_owned()];
    let base = integration_key("squash", "main", &[], "");
    for other in [
        integration_key("commit", "main", &[], ""),
        integration_key("pr", "main", &[], ""),
        integration_key("squash", "dev", &[], ""),
        integration_key("squash", "main", &paths, ""),
        integration_key("squash", "main", &[], "origin"),
    ] {
        assert_ne!(base, other);
    }
    assert_ne!(
        integration_key("commit", "main", &paths, ""),
        integration_key("commit", "main", &paths[..1], "")
    );
    assert_eq!(base, integration_key("squash", "main", &[], ""));
    // A squash and a commit draft of one task run as separate jobs.
    let (squash, _) = begin("p-keys", "t", &base);
    let (commit, fresh) = begin(
        "p-keys",
        "t",
        &integration_key("commit", "main", &paths, ""),
    );
    assert!(fresh && squash != commit);
    let (again, fresh) = begin("p-keys", "t", &base);
    assert_eq!((again.as_str(), fresh), (squash.as_str(), false));
}

// ---------------------------------------------------------------- a model that never answers

/// Projects whose title jobs run on a model that answers only once released, as an engine that never answers would.
#[derive(Clone, Default)]
struct HeldPeer {
    release: Arc<std::sync::atomic::AtomicBool>,
    dispatches: Arc<std::sync::atomic::AtomicUsize>,
}

#[derive(Clone)]
pub(super) struct TitleFixture {
    pub choose: Arc<dyn Fn() -> TitleAttempt + Send + Sync>,
    pub wait: Arc<dyn Fn(Duration) + Send + Sync>,
}

fn fixtures() -> &'static StdMutex<BTreeMap<PathBuf, TitleFixture>> {
    static FIXTURES: OnceLock<StdMutex<BTreeMap<PathBuf, TitleFixture>>> = OnceLock::new();
    FIXTURES.get_or_init(Default::default)
}

pub(super) fn title_fixture(root: &Path) -> Option<TitleFixture> {
    fixtures().lock().unwrap().get(root).cloned()
}

struct FixtureGuard(PathBuf);
impl FixtureGuard {
    fn install(root: &Path, fixture: TitleFixture) -> Self {
        assert!(fixtures()
            .lock()
            .unwrap()
            .insert(root.into(), fixture)
            .is_none());
        Self(root.into())
    }
}
impl Drop for FixtureGuard {
    fn drop(&mut self) {
        fixtures().lock().unwrap().remove(&self.0);
    }
}

fn held_attempt(peer: HeldPeer) -> TitleAttempt {
    (
        Ok(Chosen {
            route: route(),
            run: Box::new(move |_, budget| {
                use std::sync::atomic::Ordering::SeqCst;

                peer.dispatches.fetch_add(1, SeqCst);
                let until = Instant::now() + budget;
                while !peer.release.load(SeqCst) {
                    if Instant::now() >= until {
                        return Err("timeout");
                    }
                    std::thread::sleep(Duration::from_millis(20));
                }
                Err("timeout")
            }),
        }),
        None,
    )
}

/// A title job whose model never answers holds nothing the saved task, the board, its facts or the next save need: each
/// answers at once while the job still runs, and the job then ends with the description label as the task's title.
#[tokio::test]
async fn a_title_job_without_an_answer_delays_no_read_and_no_save() {
    use std::sync::atomic::Ordering::SeqCst;

    struct Scratch(PathBuf);
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let scratch = Scratch(temp("held-model"));
    let base = &scratch.0;
    let root = base.join("project");
    std::fs::create_dir(&root).unwrap();
    let root = root.canonicalize().unwrap();
    let config = crate::Config {
        runtime_dir: base.join("run"),
        state_dir: base.join("state"),
        allowed_root: base.clone(),
        launch: crate::LaunchSpec::bare(),
        request_timeout: Duration::from_secs(5),
        shutdown_timeout: Duration::from_millis(150),
        event_capacity: 128,
    };
    let peer = HeldPeer::default();
    let fake = peer.clone();
    let _fixture = FixtureGuard::install(
        &root,
        TitleFixture {
            choose: Arc::new(move || held_attempt(fake.clone())),
            wait: Arc::new(|_| panic!("an uncertain prompt must not be retried")),
        },
    );
    let service =
        crate::Service::bind_native(config, Arc::new(crate::native_runtime::UnqualifiedRoutes))
            .await
            .unwrap();
    let id = service.register(&root, "Held model").await.unwrap()["projectId"]
        .as_str()
        .unwrap()
        .to_owned();
    service.activate(&id).await.unwrap();
    let create = |request: &str, description: &str| {
        json!({"protocol":{"major":1,"minor":8},"projectId":id,"actorId":"owner","requestId":request,
            "operation":"tasks.create","target":id,"expectedVersion":"0","ownerEpoch":null,
            "payload":{"description":description,"checkout":{"kind":"main"}}})
    };
    let call = |op: &str, params: Value| -> super::super::MachineCall {
        serde_json::from_value(json!({"op":op,"projectId":id,"params":params})).unwrap()
    };
    // The New task and Knowledge and skills forms share the authenticated create
    // operation. A manual title must be visible before any subsequent write.
    for (key, description) in [
        ("direct", "Read the next page"),
        ("knowledge", "/harvest Document task readback"),
    ] {
        let mut command = create(key, description);
        command["protocol"]["minor"] = json!(17);
        command["payload"]["draftTitle"] = json!("  Manual title 📝  ");
        let receipt = service.workspace(command.clone()).await.unwrap();
        assert_eq!(receipt["outcome"], "recorded");
        assert_eq!(receipt["entityVersion"], "1");
        assert_eq!(service.workspace(command.clone()).await.unwrap(), receipt);
        let task = receipt["target"].as_str().unwrap();
        command["payload"]["draftTitle"] = json!("Another title");
        assert_eq!(
            service.workspace(command).await.unwrap()["outcome"],
            "payload_conflict"
        );
        for op in ["product.board", "product.read"] {
            let reply = service.machine(call(op, Value::Null)).await.unwrap();
            let record = &reply["result"]["tasks"][task];
            assert_eq!(record["title"], "Manual title 📝", "{op}");
            assert_eq!(record["titleState"], "user", "{op}");
        }
        let skipped = service
            .machine(call(
                "product.task",
                json!({"action":"generate_title","taskId":task}),
            ))
            .await
            .unwrap();
        assert_eq!(
            skipped["result"],
            json!({"jobId":null,"skipped":"owner_title"})
        );
    }
    for (minor, title) in [
        (16, json!("Unexpected on the older contract")),
        (17, json!("  \n ")),
        (17, json!("x".repeat(201))),
        (17, Value::Null),
    ] {
        let mut invalid = create("invalid", "Task not to be saved");
        invalid["protocol"]["minor"] = json!(minor);
        invalid["payload"]["draftTitle"] = title;
        let err = service.workspace(invalid).await.unwrap_err();
        assert_eq!(err.to_string(), "invalid_workspace_request");
    }
    assert_eq!(peer.dispatches.load(SeqCst), 0);

    let receipt = service
        .workspace(create("first", "Held title task. More text."))
        .await
        .unwrap();
    assert_eq!(receipt["outcome"], "recorded");
    let task = receipt["target"].as_str().unwrap().to_owned();
    // An ordinary untitled draft still dispatches the no-paid peer once.
    // Starting the job answers at once with its id.
    let started = Instant::now();
    let reply = service
        .machine(call(
            "product.task",
            json!({"action":"generate_title","taskId":task}),
        ))
        .await
        .unwrap();
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "{:?}",
        started.elapsed()
    );
    let job = reply["result"]["jobId"].as_str().unwrap().to_owned();
    let poll = || {
        call(
            "product.task",
            json!({"action":"short_text_poll","taskId":task,"jobId":job}),
        )
    };
    // While the model is silent every read and the next save answer promptly.
    for _ in 0..3 {
        for (op, params) in [
            ("product.read", Value::Null),
            ("product.board", Value::Null),
            ("product.facts", json!({"taskIds":[]})),
            ("product.facts", json!({"taskIds":[],"defer":true})),
            (
                "product.task",
                json!({"action":"short_text_poll","taskId":task,"jobId":job}),
            ),
        ] {
            let started = Instant::now();
            let reply = service.machine(call(op, params)).await.unwrap();
            assert_eq!(reply["ok"], true, "{op}: {reply}");
            assert!(
                started.elapsed() < Duration::from_secs(1),
                "{op} took {:?}",
                started.elapsed()
            );
        }
        let started = Instant::now();
        let saved = service
            .workspace(create(
                &format!("next-{}", started.elapsed().as_nanos()),
                "Another task",
            ))
            .await
            .unwrap();
        assert_eq!(saved["outcome"], "recorded");
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "tasks.create took {:?}",
            started.elapsed()
        );
        let read = service.machine(poll()).await.unwrap();
        assert_eq!(read["result"]["state"], "running", "{read}");
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
    // The model never answers: the job ends with the description label, saved as a title not generated.
    peer.release.store(true, SeqCst);
    let mut done = Value::Null;
    for _ in 0..200 {
        let read = service.machine(poll()).await.unwrap();
        if read["result"]["state"] == "done" {
            done = read["result"].clone();
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(done["source"], "fallback", "{done}");
    assert_eq!(done["saved"], true, "{done}");
    let product = service
        .machine(call("product.read", Value::Null))
        .await
        .unwrap();
    assert_eq!(
        product["result"]["tasks"][&task]["title"],
        "Held title task"
    );
    assert_eq!(product["result"]["tasks"][&task]["titleState"], "failed");
    assert_eq!(peer.dispatches.load(SeqCst), 1);
    service.stop().await.unwrap();
}

#[derive(Clone, Copy, Debug)]
enum TitleScenario {
    RecoverMemory,
    RecoverSlot,
    Memory,
    BusyCombined,
    Exhausted,
    Renamed,
    Purged,
}

#[derive(Debug, PartialEq, Eq)]
enum TitlePause {
    Admission,
    Backoff(Duration),
}

fn wait_for_title_socket_release(slot: &std::os::unix::net::SocketAddr) {
    use std::os::unix::net::UnixDatagram;

    // A parallel fork/exec may still hold a copied descriptor after close.
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        match UnixDatagram::unbound().unwrap().connect_addr(slot) {
            Err(error) if error.kind() == std::io::ErrorKind::ConnectionRefused => break,
            Err(error) => panic!("checking admission socket release failed: {error}"),
            Ok(()) => {
                assert!(Instant::now() < deadline, "admission socket not released");
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    }
}

fn recover_title_admission(
    namespace: &str,
    busy: bool,
    observe_pending: impl FnOnce(),
) -> std::result::Result<(), &'static str> {
    use crate::native_resources::short_text_admission_fixture;
    use std::{
        cell::Cell,
        future::Future,
        os::{
            linux::net::SocketAddrExt,
            unix::net::{SocketAddr, UnixDatagram},
        },
        task::{Context, Waker},
    };
    use tokio::time::Instant;

    tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .start_paused(true)
        .build()
        .unwrap()
        .block_on(async {
            let slot = SocketAddr::from_abstract_name(format!("{namespace}.engine.0")).unwrap();
            let held = busy.then(|| UnixDatagram::bind_addr(&slot).unwrap());
            let ample = 16 * 1024 * 1024;
            let available = Cell::new(if busy { ample } else { 64 * 1024 });
            let sampled = Cell::new(false);
            let deadline = Instant::now() + Duration::from_secs(2);
            let mut admission = Box::pin(short_text_admission_fixture(
                namespace,
                || {
                    sampled.set(true);
                    available.get()
                },
                deadline,
            ));
            assert!(admission
                .as_mut()
                .poll(&mut Context::from_waker(Waker::noop()))
                .is_pending());
            assert_eq!(sampled.get(), !busy);
            // Keep the first admission future and its clock parked while the
            // service is polled on the outer runtime.
            observe_pending();
            drop(held);
            wait_for_title_socket_release(&slot);
            available.set(ample);
            let permit = admission.await?;
            assert!(Instant::now() < deadline);
            drop(permit);
            Ok(())
        })
}

struct TitleScratch(PathBuf);
impl Drop for TitleScratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

async fn title_retry_scenario(scenario: TitleScenario) {
    use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};

    let scratch = TitleScratch(temp(&format!("retry-{scenario:?}")));
    let base = &scratch.0;
    let root = base.join("project");
    std::fs::create_dir(&root).unwrap();
    if matches!(scenario, TitleScenario::Purged) {
        sh(&root, &["init", "-q", "-b", "main"]);
        sh(&root, &["commit", "-q", "--allow-empty", "-m", "Fixture"]);
    }
    let state = base.join("state");
    let config = crate::Config {
        runtime_dir: base.join("run"),
        state_dir: state.clone(),
        allowed_root: base.clone(),
        launch: crate::LaunchSpec::bare(),
        request_timeout: Duration::from_secs(5),
        shutdown_timeout: Duration::from_millis(150),
        event_capacity: 128,
    };
    let (pause_tx, mut pause_rx) = tokio::sync::mpsc::unbounded_channel();
    let (resume_tx, resume_rx) = std::sync::mpsc::channel();
    let resume_rx = Arc::new(StdMutex::new(resume_rx));
    let admission_pause = pause_tx.clone();
    let admission_resume = resume_rx.clone();
    let recovers = matches!(
        scenario,
        TitleScenario::RecoverMemory | TitleScenario::RecoverSlot
    );
    let attempts = Arc::new(AtomicUsize::new(0));
    let calls = Arc::new(AtomicUsize::new(0));
    let counted_attempts = attempts.clone();
    let counted_calls = calls.clone();
    let namespace = format!("title-retry-{}", new_id());
    let combined_key = format!("classification-{namespace}");
    let key = combined_key.clone();
    let is_combined = matches!(scenario, TitleScenario::BusyCombined);
    let _fixture = FixtureGuard::install(
        &root,
        TitleFixture {
            choose: Arc::new(move || {
                let attempt = counted_attempts.fetch_add(1, SeqCst);
                let calls = counted_calls.clone();
                let namespace = namespace.clone();
                let admission_pause = admission_pause.clone();
                let admission_resume = admission_resume.clone();
                let chosen = Chosen {
                    route: route(),
                    run: Box::new(move |prompt, _| {
                        if recovers {
                            recover_title_admission(
                                &namespace,
                                matches!(scenario, TitleScenario::RecoverSlot),
                                || {
                                    admission_pause.send(TitlePause::Admission).unwrap();
                                    admission_resume
                                        .lock()
                                        .unwrap()
                                        .recv_timeout(Duration::from_secs(10))
                                        .unwrap();
                                },
                            )?;
                        }
                        if matches!(
                            scenario,
                            TitleScenario::Memory | TitleScenario::BusyCombined
                        ) {
                            use crate::native_resources::short_text_admission_fixture;
                            use tokio::time::Instant;
                            tokio::runtime::Builder::new_current_thread()
                                .enable_time()
                                .start_paused(true)
                                .build()
                                .unwrap()
                                .block_on(async {
                                    let healthy = || 16 * 1024 * 1024;
                                    let pressure = !is_combined && attempt == 0;
                                    // Observe the pressure sample before the first resample can
                                    // contend with a concurrent test process's fork/exec.
                                    let deadline = Instant::now()
                                        + if pressure {
                                            Duration::from_millis(10)
                                        } else {
                                            Duration::from_secs(2)
                                        };
                                    let occupied = if is_combined && attempt == 0 {
                                        Some(
                                            short_text_admission_fixture(
                                                &namespace, healthy, deadline,
                                            )
                                            .await
                                            .unwrap(),
                                        )
                                    } else {
                                        None
                                    };
                                    let result = short_text_admission_fixture(
                                        &namespace,
                                        || if pressure { 64 * 1024 } else { healthy() },
                                        deadline,
                                    )
                                    .await;
                                    drop(occupied);
                                    result.map(drop)
                                })?;
                        }
                        calls.fetch_add(1, SeqCst);
                        assert_eq!(prompt.contains("trace.log"), is_combined);
                        match scenario {
                            TitleScenario::Memory if attempt == 1 => Err("no_answer"),
                            TitleScenario::BusyCombined if attempt == 1 => {
                                Ok("Not a classification".into())
                            }
                            TitleScenario::Exhausted if attempt < 3 => Err("no_answer"),
                            TitleScenario::Renamed | TitleScenario::Purged if attempt == 0 => {
                                Err("no_answer")
                            }
                            TitleScenario::BusyCombined => Ok(CLASSIFIED_TITLE.into()),
                            _ => Ok("Retry failed uploads".into()),
                        }
                    }),
                };
                (Ok(chosen), is_combined.then(|| combined(&key)))
            }),
            wait: Arc::new(move |delay| {
                pause_tx.send(TitlePause::Backoff(delay)).unwrap();
                resume_rx
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(10))
                    .unwrap();
            }),
        },
    );
    let service =
        crate::Service::bind_native(config, Arc::new(crate::native_runtime::UnqualifiedRoutes))
            .await
            .unwrap();
    let id = service.register(&root, "Title retries").await.unwrap()["projectId"]
        .as_str()
        .unwrap()
        .to_owned();
    service.activate(&id).await.unwrap();
    let create = |request: &str| {
        json!({"protocol":{"major":1,"minor":8},
        "projectId":id,"actorId":"owner","requestId":request,"operation":"tasks.create",
        "target":id,"expectedVersion":"0","ownerEpoch":null,
        "payload":{"description":"Uploads fail. Retry them.","checkout":{"kind":"main"}}})
    };
    let receipt = service.workspace(create("title-retry")).await.unwrap();
    let task = receipt["target"].as_str().unwrap();
    let machine = |op: &str, params: Value| {
        let call = serde_json::from_value(json!({"op":op,"projectId":id,"params":params})).unwrap();
        service.machine(call)
    };
    let title = json!({"action":"generate_title","taskId":task});
    let start = machine("product.task", title.clone()).await.unwrap();
    let job = &start["result"]["jobId"];
    assert!(job.is_string(), "{start}");
    let mut poll = json!({"action":"short_text_poll","taskId":task,"jobId":job});
    let assert_pending = |poll: Value| async {
        assert_eq!(
            machine("product.task", poll).await.unwrap()["result"],
            json!({"state":"running"})
        );
        for op in ["product.read", "product.board"] {
            let reply = machine(op, Value::Null).await.unwrap();
            let record = &reply["result"]["tasks"][task];
            assert_eq!(record["title"], "Uploads fail", "{reply}");
            assert_eq!(record["titleState"], "pending");
        }
    };
    if recovers {
        let seen = tokio::time::timeout(Duration::from_secs(10), pause_rx.recv())
            .await
            .unwrap();
        assert_eq!(seen, Some(TitlePause::Admission));
        assert_pending(poll.clone()).await;
        assert_eq!(attempts.load(SeqCst), 1);
        assert_eq!(calls.load(SeqCst), 0);
        resume_tx.send(()).unwrap();
    }
    let delays = if recovers {
        &TITLE_BACKOFF[..0]
    } else if matches!(scenario, TitleScenario::Renamed | TitleScenario::Purged) {
        &TITLE_BACKOFF[..1]
    } else {
        &TITLE_BACKOFF[..]
    };
    for (index, &delay) in delays.iter().enumerate() {
        let seen = tokio::time::timeout(Duration::from_secs(10), pause_rx.recv())
            .await
            .unwrap();
        assert_eq!(seen, Some(TitlePause::Backoff(delay)));
        assert_eq!(attempts.load(SeqCst), index + 1);
        assert_eq!(machine("product.task", title.clone()).await.unwrap(), start);
        assert_pending(poll.clone()).await;
        if index == 0 {
            match scenario {
                TitleScenario::Memory | TitleScenario::BusyCombined => {
                    assert_eq!(calls.load(SeqCst), 0);
                    let reason = if is_combined {
                        "engine_start_busy"
                    } else {
                        "waiting_for_memory"
                    };
                    let log = log_text(&state);
                    assert!(log.contains(&format!("\"outcome\":\"{reason}\"")), "{log}");
                }
                TitleScenario::Renamed => {
                    let result = machine(
                        "product.task",
                        json!({
                            "action":"rename", "taskId":task,"title":"Owner title"
                        }),
                    )
                    .await
                    .unwrap();
                    assert_eq!(result["ok"], true, "{result}");
                }
                TitleScenario::Purged => {
                    for action in ["archive", "confirm_discard", "purge"] {
                        let result = machine(
                            "product.task",
                            json!({
                                "action":action,"taskId":task,"confirmed":true
                            }),
                        )
                        .await
                        .unwrap();
                        assert_eq!(result["ok"], true, "{result}");
                    }
                }
                TitleScenario::Exhausted => {}
                TitleScenario::RecoverMemory | TitleScenario::RecoverSlot => unreachable!(),
            }
        }
        resume_tx.send(()).unwrap();
    }
    let finished = |poll: Value| async {
        let poll = poll;
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let reply = machine("product.task", poll.clone()).await.unwrap();
                assert_eq!(reply["ok"], true, "{reply}");
                if reply["result"]["state"] == "done" {
                    break reply["result"].clone();
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap()
    };
    let done = finished(poll.clone()).await;
    let read = machine("product.read", Value::Null).await.unwrap();
    let record = &read["result"]["tasks"][task];
    match scenario {
        TitleScenario::RecoverMemory | TitleScenario::RecoverSlot => {
            assert_eq!(done["source"], "model");
            assert_eq!(done["saved"], true);
            assert_eq!(record["titleState"], "generated");
            assert_eq!(record["title"], "Retry failed uploads");
            assert_eq!(attempts.load(SeqCst), 1);
            assert_eq!(calls.load(SeqCst), 1);
            assert!(pause_rx.try_recv().is_err(), "unexpected title backoff");
        }
        TitleScenario::Memory | TitleScenario::BusyCombined => {
            assert_eq!(done["source"], "model");
            assert_eq!(done["saved"], true);
            assert_eq!(record["titleState"], "generated");
            assert_eq!(
                record["title"],
                if is_combined {
                    "Fix flaky upload retries"
                } else {
                    "Retry failed uploads"
                }
            );
            assert_eq!(attempts.load(SeqCst), 3);
            assert_eq!(calls.load(SeqCst), 2);
            if is_combined {
                assert_eq!(
                    crate::native_routes::classify::get(&combined_key)
                        .unwrap()
                        .intent,
                    "debugging"
                );
            }
        }
        TitleScenario::Exhausted => {
            assert_eq!(done["source"], "fallback");
            assert_eq!(done["reason"], "no_answer");
            assert_eq!(record["title"], "Uploads fail");
            assert_eq!(record["titleState"], "failed");
            assert_eq!(attempts.load(SeqCst), 3);
            assert_eq!(calls.load(SeqCst), 3);
            // Lose the volatile receipt, as on restart; replaying the initial RPC
            // still points at the completed job rather than dispatching a prompt.
            jobs().remove(job.as_str().unwrap());
            assert_eq!(machine("product.task", title.clone()).await.unwrap(), start);
            assert_eq!(finished(poll.clone()).await["source"], "fallback");
            let mut retry = title.clone();
            retry["retryOf"] = job.clone();
            let restarted = machine("product.task", retry.clone()).await.unwrap();
            assert_ne!(restarted["result"]["jobId"], *job);
            poll["jobId"] = restarted["result"]["jobId"].clone();
            assert_eq!(finished(poll.clone()).await["source"], "model");
            assert_eq!(machine("product.task", retry).await.unwrap(), restarted);
            assert_eq!(attempts.load(SeqCst), 4);
        }
        TitleScenario::Renamed => {
            assert_eq!(done["saved"], false);
            assert_eq!(record["titleState"], "user");
            assert_eq!(record["title"], "Owner title");
            assert_eq!(attempts.load(SeqCst), 1);
        }
        TitleScenario::Purged => {
            assert_eq!(done["saved"], false);
            assert!(record["purged"] == true || record.is_null(), "{record}");
            assert_eq!(attempts.load(SeqCst), 1);
        }
    }
    // A pre-dispatch claim is on disk before the engine runs. A new process
    // cannot tell which side of dispatch a lost job reached and must not replay it.
    if matches!(scenario, TitleScenario::Exhausted) {
        let orphan = service.workspace(create("interrupted")).await.unwrap();
        let other = orphan["target"].as_str().unwrap();
        let lost = new_id();
        assert!(claim_title(&state, &id, other, &lost, None, "Uploads fail", || false).unwrap());
        let reply = machine(
            "product.task",
            json!({"action":"generate_title","taskId":other}),
        )
        .await
        .unwrap();
        assert_eq!(reply["result"]["jobId"], lost);
        let poll = machine(
            "product.task",
            json!({"action":"short_text_poll","taskId":other,"jobId":lost}),
        )
        .await
        .unwrap();
        assert_eq!(poll["code"], "unknown_job");
        assert_eq!(attempts.load(SeqCst), 4);
    }
    service.stop().await.unwrap();
}

#[tokio::test]
async fn task_title_recovers_from_memory_pressure_without_retry() {
    title_retry_scenario(TitleScenario::RecoverMemory).await;
}

#[tokio::test]
async fn task_title_recovers_from_occupied_startup_slot_without_retry() {
    title_retry_scenario(TitleScenario::RecoverSlot).await;
}

#[tokio::test]
async fn three_task_titles_stay_pending_under_memory_pressure_and_finish_on_the_first_attempt() {
    use crate::{
        native_resources::short_text_admission_fixture,
        short_text_engine::{with_text_capacity, MAX_TEXT_RUNS},
    };
    use std::{
        cell::Cell,
        future::Future,
        os::{linux::net::SocketAddrExt, unix::net::SocketAddr},
        sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst},
        task::{Context, Poll, Waker},
    };
    use tokio::sync::Semaphore;

    const CASES: [(&str, &str); 3] = [
        ("Images", "Retry image uploads"),
        ("Videos", "Retry video uploads"),
        ("Archives", "Retry archive uploads"),
    ];
    let scratch = TitleScratch(temp("title-capacity"));
    let base = &scratch.0;
    let root = base.join("project");
    std::fs::create_dir(&root).unwrap();
    let state = base.join("state");
    let config = crate::Config {
        runtime_dir: base.join("run"),
        state_dir: state.clone(),
        allowed_root: base.clone(),
        launch: crate::LaunchSpec::bare(),
        request_timeout: Duration::from_secs(5),
        shutdown_timeout: Duration::from_millis(150),
        event_capacity: 128,
    };
    let namespace = format!("title-capacity-{}", new_id());
    let capacity = Arc::new(Semaphore::new(MAX_TEXT_RUNS));
    let healthy = Arc::new(AtomicBool::new(false));
    let attempts = Arc::new(AtomicUsize::new(0));
    let dispatches = Arc::new(CASES.map(|_| AtomicUsize::new(0)));
    let (observed, mut observations) = tokio::sync::mpsc::unbounded_channel();
    let _fixture = FixtureGuard::install(
        &root,
        TitleFixture {
            choose: Arc::new({
                let (namespace, capacity, healthy, attempts, dispatches) = (
                    namespace.clone(),
                    capacity.clone(),
                    healthy.clone(),
                    attempts.clone(),
                    dispatches.clone(),
                );
                move || {
                    attempts.fetch_add(1, SeqCst);
                    let (namespace, capacity, healthy, dispatches, observed) = (
                        namespace.clone(),
                        capacity.clone(),
                        healthy.clone(),
                        dispatches.clone(),
                        observed.clone(),
                    );
                    let chosen = Chosen {
                        route: route(),
                        run: Box::new(move |prompt, _| {
                            let index = CASES
                                .iter()
                                .position(|(tag, _)| prompt.contains(tag))
                                .unwrap();
                            tokio::runtime::Builder::new_current_thread()
                                .enable_time()
                                .start_paused(true)
                                .build()
                                .unwrap()
                                .block_on(async {
                                    let sampled = Cell::new(false);
                                    let mut run =
                                        Box::pin(with_text_capacity(&capacity, async |deadline| {
                                            let startup = short_text_admission_fixture(
                                                &namespace,
                                                || {
                                                    sampled.set(true);
                                                    if healthy.load(SeqCst) {
                                                        16 * 1024 * 1024
                                                    } else {
                                                        64 * 1024
                                                    }
                                                },
                                                deadline,
                                            )
                                            .await?;
                                            assert!(tokio::time::Instant::now() < deadline);
                                            dispatches[index].fetch_add(1, SeqCst);
                                            drop(startup);
                                            Ok(CASES[index].1.into())
                                        }));
                                    let first_poll =
                                        run.as_mut().poll(&mut Context::from_waker(Waker::noop()));
                                    let (resume, ready) = std::sync::mpsc::channel();
                                    observed
                                        .send((
                                            index,
                                            sampled.get(),
                                            first_poll.is_pending(),
                                            resume,
                                        ))
                                        .unwrap();
                                    match first_poll {
                                        Poll::Ready(result) => result,
                                        Poll::Pending => {
                                            // Freeze this attempt's clock until the service
                                            // has observed all three jobs pending.
                                            ready.recv_timeout(Duration::from_secs(10)).unwrap();
                                            run.await
                                        }
                                    }
                                })
                        }),
                    };
                    (Ok(chosen), None)
                }
            }),
            wait: Arc::new(|_| panic!("unexpected capacity backoff")),
        },
    );
    let service =
        crate::Service::bind_native(config, Arc::new(crate::native_runtime::UnqualifiedRoutes))
            .await
            .unwrap();
    let project = service.register(&root, "Title capacity").await.unwrap()["projectId"]
        .as_str()
        .unwrap()
        .to_owned();
    service.activate(&project).await.unwrap();
    let machine = |op: &str, params: Value| {
        let call =
            serde_json::from_value(json!({"op":op,"projectId":project,"params":params})).unwrap();
        service.machine(call)
    };

    let mut pending = Vec::new();
    for (index, (tag, _)) in CASES.iter().enumerate() {
        let receipt = service
            .workspace(json!({"protocol":{"major":1,"minor":8},
            "projectId":project,"actorId":"owner","requestId":format!("title-capacity-{index}"),
            "operation":"tasks.create","target":project,"expectedVersion":"0","ownerEpoch":null,
            "payload":{"description":format!("{tag} uploads fail. Retry them."),
                "checkout":{"kind":"main"}}}))
            .await
            .unwrap();
        let task = receipt["target"].as_str().unwrap().to_owned();
        let start = machine(
            "product.task",
            json!({"action":"generate_title","taskId":task}),
        )
        .await
        .unwrap();
        let job = start["result"]["jobId"].as_str().unwrap().to_owned();
        let (seen, sampled, waiting, resume) =
            tokio::time::timeout(Duration::from_secs(5), observations.recv())
                .await
                .unwrap()
                .unwrap();
        assert_eq!(seen, index);
        assert!(waiting, "job {index} refused instead of waiting");
        assert_eq!(
            sampled,
            index == 0,
            "the first job holds the host admission turn"
        );
        assert_eq!(capacity.available_permits(), 1_usize.saturating_sub(index));
        pending.push((task, job, resume));
    }

    assert_eq!(attempts.load(SeqCst), 3);
    assert!(dispatches.iter().all(|count| count.load(SeqCst) == 0));
    for (task, job, _) in &pending {
        let reply = machine(
            "product.task",
            json!({"action":"short_text_poll","taskId":task,"jobId":job}),
        )
        .await
        .unwrap();
        assert_eq!(reply["result"], json!({"state":"running"}));
    }
    for op in ["product.read", "product.board"] {
        let read = machine(op, Value::Null).await.unwrap();
        for ((task, job, _), (tag, _)) in pending.iter().zip(CASES) {
            let row = &read["result"]["tasks"][task];
            assert_eq!(row["title"], format!("{tag} uploads fail"));
            assert_eq!(row["titleState"], "pending");
            assert_eq!(row["titleJobId"], *job);
        }
    }
    assert!(!log_text(&state).contains("short_text_fallback"));

    healthy.store(true, SeqCst);
    for (task, job, resume) in &pending {
        resume.send(()).unwrap();
        let done = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let reply = machine(
                    "product.task",
                    json!({"action":"short_text_poll","taskId":task,"jobId":job}),
                )
                .await
                .unwrap();
                assert_eq!(reply["ok"], true, "{reply}");
                if reply["result"]["state"] == "done" {
                    break reply["result"].clone();
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(done["source"], "model");
        assert_eq!(done["saved"], true);
        assert!(done["reason"].is_null());
        for name in ["engine.0", "engine.turn"] {
            wait_for_title_socket_release(
                &SocketAddr::from_abstract_name(format!("{namespace}.{name}")).unwrap(),
            );
        }
    }

    for op in ["product.read", "product.board"] {
        let read = machine(op, Value::Null).await.unwrap();
        for ((task, job, _), (_, title)) in pending.iter().zip(CASES) {
            let row = &read["result"]["tasks"][task];
            assert_eq!(row["title"], title);
            assert_eq!(row["titleState"], "generated");
            assert_eq!(row["titleJobId"], *job);
        }
    }
    assert_eq!(attempts.load(SeqCst), 3);
    assert!(dispatches.iter().all(|count| count.load(SeqCst) == 1));
    assert_eq!(capacity.available_permits(), 2);
    let log = log_text(&state);
    assert!(
        !log.contains("short_text_fallback") && !log.contains("short_text_retry"),
        "{log}"
    );
    service.stop().await.unwrap();
}

#[tokio::test]
async fn memory_exhaustion_and_no_answer_retry_through_task_title_readback() {
    title_retry_scenario(TitleScenario::Memory).await;
}

#[tokio::test]
async fn busy_slot_and_unusable_combined_answer_retry_through_task_title_readback() {
    title_retry_scenario(TitleScenario::BusyCombined).await;
}

#[tokio::test]
async fn task_title_exhaustion_is_terminal_and_duplicate_calls_do_not_replay() {
    title_retry_scenario(TitleScenario::Exhausted).await;
}

#[tokio::test]
async fn task_title_retries_stop_after_an_owner_rename_or_purge() {
    title_retry_scenario(TitleScenario::Renamed).await;
    title_retry_scenario(TitleScenario::Purged).await;
}

fn sprint_state(name: &str, sprints: Value) -> (PathBuf, PathBuf) {
    let dir = temp(name);
    let state = dir.join("state");
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&state)
        .unwrap();
    let product = json!({"tasks":{},"sprints":sprints,"drafts":{},"messages":[],"comments":{}});
    settings::write_json(
        &super::super::native::product_path(&state, "project").unwrap(),
        &product,
    )
    .unwrap();
    (dir, state)
}

#[test]
fn a_model_sprint_title_is_saved_from_the_whole_sprint_text() {
    let (dir, state) = sprint_state(
        "sprint-title",
        json!([{"id":"sp_1","description":"first\nsecond","title":null}]),
    );
    let (c, seen) = answering(Ok("\"Title: Upload retries and logging.\""));
    let reply = sprint_title_job(
        &state,
        "project",
        "sp_1",
        "Fix uploads\nAlso add logging",
        Ok(c),
        Duration::from_secs(10),
    );
    assert_eq!(
        (reply["source"].as_str(), reply["saved"].as_bool()),
        (Some("model"), Some(true))
    );
    assert!(seen.lock().unwrap().contains("Also add logging"));
    let saved = super::super::native::product(&state, "project").unwrap();
    assert_eq!(saved["sprints"][0]["title"], "Upload retries and logging");
    assert_eq!(saved["sprints"][0]["titleState"], "generated");
    // A generated title is not replaced by a later job.
    let (c, _) = answering(Ok("Other"));
    let again = sprint_title_job(
        &state,
        "project",
        "sp_1",
        "x",
        Ok(c),
        Duration::from_secs(10),
    );
    assert_eq!(again["saved"], false);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn an_owner_sprint_title_is_never_overwritten() {
    let (dir, state) = sprint_state(
        "sprint-owner",
        json!([{"id":"sp_1","description":"d","title":"Mine","titleState":"user"}]),
    );
    let (c, _) = answering(Ok("Generated"));
    let reply = sprint_title_job(
        &state,
        "project",
        "sp_1",
        "d",
        Ok(c),
        Duration::from_secs(10),
    );
    assert_eq!(reply["saved"], false);
    let saved = super::super::native::product(&state, "project").unwrap();
    assert_eq!(saved["sprints"][0]["title"], "Mine");
    // Renaming through the sprint patch marks the title as the owner's.
    let (dir2, state2) = sprint_state(
        "sprint-rename",
        json!([{"id":"sp_2","description":"d","title":null,"queueState":"idle","taskIds":[]}]),
    );
    super::super::product::sprint(
        &state2,
        "project",
        &json!({"action":"patch","sprintId":"sp_2","patch":{"title":"Named"}}),
        None,
    )
    .unwrap();
    let (c, _) = answering(Ok("Generated"));
    assert_eq!(
        sprint_title_job(
            &state2,
            "project",
            "sp_2",
            "d",
            Ok(c),
            Duration::from_secs(10)
        )["saved"],
        false
    );
    let saved = super::super::native::product(&state2, "project").unwrap();
    assert_eq!(
        (
            saved["sprints"][0]["title"].as_str(),
            saved["sprints"][0]["titleState"].as_str()
        ),
        (Some("Named"), Some("user"))
    );
    std::fs::remove_dir_all(&dir).unwrap();
    std::fs::remove_dir_all(&dir2).unwrap();
}

#[test]
fn without_a_route_the_sprint_keeps_its_description_label_and_a_retry_may_name_it() {
    let (dir, state) = sprint_state(
        "sprint-fallback",
        json!([{"id":"sp_1","description":"d","title":null}]),
    );
    let reply = sprint_title_job(
        &state,
        "project",
        "sp_1",
        "Make uploads retry. Then log it.",
        Err("no_route"),
        Duration::from_secs(1),
    );
    assert_eq!(
        (
            reply["source"].as_str(),
            reply["reason"].as_str(),
            reply["saved"].as_bool()
        ),
        (Some("fallback"), Some("no_route"), Some(false))
    );
    assert_eq!(reply["label"], "Make uploads retry");
    let saved = super::super::native::product(&state, "project").unwrap();
    assert!(saved["sprints"][0]["title"].is_null() && saved["sprints"][0]["titleState"].is_null());
    let (c, _) = answering(Ok("Upload retry"));
    let retry = sprint_title_job(
        &state,
        "project",
        "sp_1",
        "d",
        Ok(c),
        Duration::from_secs(10),
    );
    assert_eq!(retry["saved"], true);
    let saved = super::super::native::product(&state, "project").unwrap();
    assert_eq!(saved["sprints"][0]["titleState"], "generated");
    std::fs::remove_dir_all(&dir).unwrap();
}

/// No prompt may ask for a reply in the owner's or task's language.
fn assert_english_only_instruction(prompt: &str, english: &str) {
    assert!(prompt.contains(english), "missing {english}");
    let lower = prompt.to_lowercase();
    for other in [
        "language of",
        "owner's language",
        "task language",
        "in russian",
        "по-русски",
        "на русском",
    ] {
        assert!(
            !lower.contains(other),
            "unexpected language instruction {other}"
        );
    }
}

#[tokio::test]
async fn commit_prompt_asks_for_english_even_with_russian_changes() {
    let base = temp("english-commit");
    let root = repository(&base);
    sh(&root, &["reset", "--", ".env.local"]);
    std::fs::write(
        root.join("README.md"),
        "readme\nИсправлена повторная загрузка файлов.\n",
    )
    .unwrap();
    let changes = changes(&root, "checkout_commit", "", &[], &mut Git::new())
        .await
        .unwrap();
    let prompt = commit_prompt(&changes);
    assert!(prompt.contains("Исправлена повторная загрузка файлов."));
    assert_english_only_instruction(&prompt, "Draft a Git commit message in English.");
    std::fs::remove_dir_all(base).unwrap();
}

#[tokio::test]
async fn push_summary_prompt_asks_for_english_even_with_russian_commits() {
    let base = temp("english-push");
    let root = repository(&base);
    sh(&root, &["remote", "add", "origin", "./unused.git"]);
    sh(
        &root,
        &["update-ref", "refs/remotes/origin/cw/task", "main"],
    );
    sh(&root, &["reset", "--", ".env.local"]);
    sh(
        &root,
        &[
            "commit",
            "--only",
            "-m",
            "Исправить загрузку",
            "-m",
            "Загрузка теперь повторяется при сбое.",
            "--",
            "README.md",
        ],
    );
    let prompt = outgoing(&mut Git::new(), &root, "origin", "cw/task")
        .await
        .unwrap();
    assert!(
        prompt.contains("Исправить загрузку")
            && prompt.contains("Загрузка теперь повторяется при сбое.")
    );
    assert_english_only_instruction(&prompt, "Write a detailed English summary");
    std::fs::remove_dir_all(base).unwrap();
}

const CLASSIFIED_TITLE: &str = r#"{"v":1,"intent":"debugging","scores":{"reasoning":2,"scope":2,"uncertainty":3,"coordination":1,"architectural_impact":1,"regression_risk":2,"verification":2},"confidence":0.8,"reason_codes":["unclear_root_cause"],"title":"Fix flaky upload retries."}"#;

fn combined(key: &str) -> Combined {
    Combined {
        key: key.into(),
        attachments: vec![("trace.log".into(), 120)],
        language: "en".into(),
    }
}

#[test]
fn one_call_writes_the_title_and_caches_the_classification_for_start() {
    let dir = temp("combined");
    let state = dir.join("state");
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&state)
        .unwrap();
    let key = crate::native_routes::classify::key("uploads fail", &[], "combined-test-route");
    let (c, seen) = answering(Ok(CLASSIFIED_TITLE));
    let reply = title_job_with(
        &state,
        "project",
        "task_c",
        "uploads fail",
        {
            let mut chosen = Some(c);
            let key = &key;
            move || (Ok(chosen.take().unwrap()), Some(combined(key)))
        },
        || false,
        Duration::from_secs(10),
        &[],
        |_| unreachable!(),
    );
    assert_eq!(reply["source"], "model");
    assert_eq!(reply["saved"], true);
    let prompt = seen.lock().unwrap().clone();
    assert!(prompt.contains("\"title\"") && prompt.contains("trace.log (120 bytes)"));
    assert!(!prompt.to_lowercase().contains("haiku"));
    let saved = super::super::native::product(&state, "project").unwrap();
    assert_eq!(
        saved["tasks"]["task_c"]["title"],
        "Fix flaky upload retries"
    );
    assert_eq!(saved["tasks"]["task_c"]["titleState"], "generated");
    // Start finds the classification under its own key: no second model call.
    let hit = crate::native_routes::classify::get(&key).unwrap();
    assert_eq!(hit.intent, "debugging");
    assert_eq!(hit.scores.uncertainty, 3);
    assert_eq!(hit.origin, crate::native_routes::auto_policy::Origin::Cache);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn a_combined_answer_without_a_valid_classification_is_a_failed_title_and_caches_nothing() {
    let dir = temp("combined-bad");
    let state = dir.join("state");
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&state)
        .unwrap();
    let key = crate::native_routes::classify::key("uploads fail again", &[], "combined-bad-route");
    let (c, _) = answering(Ok("Fix flaky upload retries"));
    let reply = title_job_with(
        &state,
        "project",
        "task_d",
        "uploads fail again. Please look.",
        {
            let mut chosen = Some(c);
            let key = &key;
            move || (Ok(chosen.take().unwrap()), Some(combined(key)))
        },
        || false,
        Duration::from_secs(10),
        &[],
        |_| unreachable!(),
    );
    assert_eq!(reply["source"], "fallback");
    assert_eq!(reply["reason"], "unusable_answer");
    assert!(crate::native_routes::classify::get(&key).is_none());
    std::fs::remove_dir_all(&dir).unwrap();
}

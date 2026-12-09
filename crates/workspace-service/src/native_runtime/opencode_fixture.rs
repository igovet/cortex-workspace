use super::*;
use cortex_engine::environment::{EngineKind, LaunchSpec};
use std::collections::BTreeMap;
use std::time::Duration;

struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[tokio::test]
#[ignore = "requires an installed OpenCode binary and a built service relay"]
async fn managed_opencode_investigator_allows_guarded_native_read() {
    exercise("native-read").await;
}

#[tokio::test]
#[ignore = "requires an installed OpenCode binary and a built service relay"]
async fn managed_opencode_investigator_refuses_native_write() {
    exercise("readonly-write").await;
}

#[tokio::test]
#[ignore = "requires an installed OpenCode binary and a built service relay"]
async fn managed_opencode_investigator_continues_after_native_shell_denial() {
    exercise("readonly-shell").await;
}

#[tokio::test]
#[ignore = "requires an installed OpenCode binary and a built service relay"]
async fn managed_opencode_investigator_continues_after_native_git_shell_denial() {
    exercise("readonly-git-shell").await;
}

#[tokio::test]
#[ignore = "requires an installed OpenCode binary and a built service relay"]
async fn managed_opencode_investigator_continues_after_native_pwd_denial() {
    exercise("readonly-pwd-shell").await;
}

#[tokio::test]
#[ignore = "requires an installed OpenCode binary and a built service relay"]
async fn managed_opencode_deepseek_reads_distinct_reports_file_and_glob() {
    exercise("deepseek").await;
}

fn evidence_value(prefix: &str) -> String {
    format!(
        "{prefix}-{}",
        crate::identity().unwrap().strip_prefix("wp_").unwrap()
    )
}

async fn exercise(scenario: &'static str) {
    let binary = PathBuf::from(std::env::var_os("CORTEX_FIXTURE_OPENCODE").unwrap());
    let relay = PathBuf::from(std::env::var_os("CORTEX_FIXTURE_SERVICE_RELAY").unwrap());
    let node = std::env::split_paths(&std::env::var_os("PATH").unwrap())
        .map(|dir| dir.join("node"))
        .find(|path| path.is_absolute() && path.is_file())
        .expect("node binary in PATH");
    let helper =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/support/opencode_investigator.mjs");
    let identity = crate::identity().unwrap();
    let scratch = std::env::temp_dir().join(format!("open-code-managed-{identity}"));
    let _scratch_cleanup = Scratch(scratch.clone());
    let root = scratch.join("checkout");
    let home = scratch.join("engine-home");
    let credentials = home.join(".local/share/opencode");
    let config = home.join(".config/opencode");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::create_dir_all(&config).unwrap();
    std::fs::create_dir_all(&credentials).unwrap();
    let expected = format!("cortex-observed-{}", identity.strip_prefix("wp_").unwrap());
    std::fs::write(root.join("actual.txt"), format!("{expected}\n")).unwrap();
    let template = scratch.join("report-template.md");
    let mut report = String::from("# Investigator fixture\n\n");
    let template_name = cortex_core::assignment_brief::template_for("worker-explorer", "execution");
    for section in cortex_core::assignment_brief::sections(template_name, "execution") {
        report.push_str(&format!(
            "## {}\n\nObserved disposable fixture evidence.\n\n",
            section.heading
        ));
    }
    std::fs::write(&template, report).unwrap();
    let path = root.clone();
    let runtime = tokio::task::spawn_blocking(move || {
        Runtime::open(&path, "project", Arc::new(UnqualifiedRoutes))
    })
    .await
    .unwrap()
    .unwrap();
    let task = "managed-investigator";
    let owner = runtime
        .host
        .create(
            task.into(),
            if scenario == "deepseek" {
                "Read the two producer reports, AGENTS.md and the matching file name."
            } else {
                "Read actual.txt and report the unique value."
            }
            .into(),
            "owner".into(),
        )
        .await
        .unwrap();
    runtime.host.executor.write(move |db| {
        db.execute("UPDATE runtime_tasks SET state='EXECUTING',revision=1 WHERE task_id=?", [task])?;
        db.execute("INSERT INTO runtime_nodes VALUES (?,1,'read','worker-explorer',
              'Read actual.txt','[]','[\"actual.txt\",\"readonly-write.txt\"]','execution','running','opencode-read',NULL)", [task])?;
        Ok(())
    }).unwrap().await.unwrap().unwrap();
    let mut verified_values = vec![expected.clone()];
    let mut report_ids = Vec::new();
    if scenario == "deepseek" {
        let agents_value = evidence_value("cortex-observed");
        std::fs::write(root.join("AGENTS.md"), format!("{agents_value}\n")).unwrap();
        verified_values = vec![agents_value];
        let glob_dir =
            root.join("crates/cortex-core/src/workspace_worktrees/assignments/disposition");
        std::fs::create_dir_all(&glob_dir).unwrap();
        let glob_file = format!("{}.rs", evidence_value("cortex-found"));
        std::fs::write(glob_dir.join(&glob_file), "").unwrap();
        verified_values.push(glob_file);
        for ordinal in 0..2 {
            let value = evidence_value("cortex-observed");
            verified_values.push(value.clone());
            let owner = owner.owner.clone();
            report_ids.push(runtime.host.executor.publication(move |store| {
                use cortex_core::store::documents::{Publication, Publisher};

                let documents = Publisher::new(store);
                let key = format!("seed-fixture-report-{ordinal}");
                let title = format!("Completed producer {ordinal}");
                let draft = documents.create_draft(task, &owner, "investigation", &key)?;
                let body = format!("Cortex draft ID: `{}`\n\n# {title}\n\n{value}\n", draft.draft_id);
                documents.write_draft(task, &owner, &draft.draft_id, &body)?;
                let published = documents.publish(task, &owner, &draft.draft_id, &key, Publication {
                    title: &title,
                    summary: &title,
                    author: &owner,
                    source_revision: 0,
                    artifacts: json!([]),
                })?;
                let producer = format!("producer-{ordinal}");
                let result = json!({
                    "summary": title,
                    "report_ref": published.report_id,
                    "report_digest": published.sha256
                })
                .to_string();
                store.write(|db| {
                    db.execute("INSERT INTO runtime_nodes VALUES (?,1,?,'worker-explorer',?,'[]','[]',
                        'execution','completed',?,?)", (task, &producer, &title, &producer, &result))?;
                    Ok(())
                })?;
                Ok(published.report_id)
            }).unwrap().await.unwrap().unwrap());
        }
        runtime.host.executor.write(move |db| {
            let dependencies = json!(["producer-0", "producer-1"]).to_string();
            db.execute("UPDATE runtime_nodes SET dependencies_json=? WHERE task_id=? AND node_id='read'",
                (dependencies, task))?;
            Ok(())
        }).unwrap().await.unwrap().unwrap();
    }
    let endpoint = scratch.join("provider-endpoint");
    let mut provider = tokio::process::Command::new(&node);
    provider
        .arg(&helper)
        .arg(if scenario == "deepseek" {
            "deepseek-provider"
        } else {
            "provider"
        })
        .arg(&template)
        .arg(&endpoint);
    if scenario == "deepseek" {
        provider.args(&report_ids);
    } else if scenario == "native-read" {
        provider.arg(root.join("actual.txt"));
    } else if scenario == "readonly-write" {
        provider.arg("readonly-write");
    } else if matches!(scenario, "readonly-git-shell" | "readonly-pwd-shell") {
        provider.arg(scenario).arg(&root);
    }
    let mut provider = provider.kill_on_drop(true).spawn().unwrap();
    let endpoint = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Ok(value) = std::fs::read_to_string(&endpoint) {
                break value;
            }
            assert!(
                provider.try_wait().unwrap().is_none(),
                "fixture provider exited"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    std::fs::write(
        config.join("opencode.json"),
        json!({
            "model":"fixture/chat","small_model":"fixture/chat",
            "enabled_providers":["fixture"],"autoupdate":false,"share":"disabled",
            "provider":{"fixture":{"name":"Offline","npm":"@ai-sdk/openai-compatible",
                "options":{"baseURL":endpoint,"apiKey":"local-fixture"},
                "models":{"chat":{"name":"Chat","limit":{"context":65536,"output":8192}}}}}
        })
        .to_string(),
    )
    .unwrap();

    let mut launch = LaunchSpec {
        engine: EngineKind::OpenCode,
        executable: binary.clone(),
        args: vec!["acp".into()],
        cwd: root.clone(),
        native_home: home,
        credential_directory: credentials,
        base_environment: BTreeMap::from([("PATH".into(), "/usr/local/bin:/usr/bin:/bin".into())]),
        codex_launcher: None,
        confinement: None,
    };
    if let Ok(wire_log) = std::env::var("CORTEX_FIXTURE_WIRE_LOG") {
        launch.executable = node;
        launch.args = vec![
            helper.to_str().unwrap().to_owned(),
            "wire-tap".into(),
            binary.to_str().unwrap().to_owned(),
            wire_log,
        ];
    }
    let route = SessionRoute {
        launch,
        relay,
        broker_parent: root.join(".cortex-dev"),
        connection: "fixture-opencode-loopback".into(),
        connection_limit: 1,
        model: "fixture/chat".into(),
        parameters: BTreeMap::new(),
        instructions: "Read the requested file and submit its exact value.".into(),
        deadline: Duration::from_secs(20),
    };
    let (_cancel, cancelled) = watch::channel(false);
    // One managed call. This fixture never manually starts a second prompt.
    tokio::time::timeout(
        Duration::from_secs(45),
        runtime.turn_once(
            task,
            &owner,
            SessionRole::Worker {
                assignment: "opencode-read".into(),
            },
            route,
            if scenario == "deepseek" {
                "Read the two producer reports, AGENTS.md and the matching file name, then submit their exact values."
            } else {
                "Read the actual.txt file and use result_submit to report the exact value."
            },
            cancelled,
            None,
        ),
    )
    .await
    .unwrap()
    .unwrap();
    let receipt = runtime.host.executor.publication(move |store| {
        let report = store.read(|db| {
            let (status, result): (String, Option<String>) = db.query_row(
                "SELECT status,result_json FROM runtime_nodes WHERE task_id=? AND assignment_ref='opencode-read'",
                [task], |row| Ok((row.get(0)?, row.get(1)?)),
            )?;
            assert_eq!(status, "completed");
            let result: Value = serde_json::from_str(result.as_deref().unwrap())?;
            for value in &verified_values {
                assert!(result["summary"].as_str().unwrap().contains(value));
            }
            let report = result["report_ref"].as_str().unwrap();
            let counts: (i64, i64, i64, i64, i64) = db.query_row(
                "SELECT count(*) FILTER(WHERE type IN ('NATIVE_PERMISSION_CANCELLED','NATIVE_PERMISSION_DECIDED')
                            AND json_extract(payload_json,'$.rule')='read_only'
                            AND (json_extract(payload_json,'$.outcome.outcome')='cancelled'
                                OR json_extract(payload_json,'$.outcome.optionId')='reject')),
                        count(*) FILTER(WHERE type='NATIVE_PERMISSION_DECIDED'
                            AND json_extract(payload_json,'$.rule')='native_read'
                            AND json_extract(payload_json,'$.outcome.optionId')='once'),
                        count(*) FILTER(WHERE type='NATIVE_PERMISSION_AUTO_ALLOWED'),
                        count(*) FILTER(WHERE type='NATIVE_SESSION_CONFIGURED'),
                        count(*) FILTER(WHERE type='WORKER_COMPLETED'
                          AND json_extract(payload_json,'$.assignment_ref')='opencode-read'
                          AND json_extract(payload_json,'$.result.report_ref')=?2)
                 FROM runtime_events WHERE task_id=?1", (task, report),
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )?;
            if scenario == "deepseek" {
                assert_eq!((counts.0, counts.3, counts.4), (1, 1, 1));
                for id in &report_ids {
                    let reads: i64 = db.query_row(
                        "SELECT count(*) FROM runtime_events e JOIN editions r ON r.report_id=?2
                         WHERE e.task_id=?1 AND e.type='REPORT_PAGE_READ'
                           AND json_extract(e.payload_json,'$.assignment_ref')='opencode-read'
                           AND json_extract(e.payload_json,'$.report_id')=r.report_id
                           AND json_extract(e.payload_json,'$.sha256')=r.digest",
                        (task, id),
                        |row| row.get(0),
                    )?;
                    assert_eq!(reads, 1, "read receipt for {id}");
                }
            } else {
            assert_eq!(counts, match scenario {
                "native-read" => (0, 1, 1, 1, 1),
                _ => (1, 0, 2, 1, 1),
            });
            }
            Ok(report.to_owned())
        })?;
        let body = cortex_core::store::documents::Publisher::new(store)
            .read_report(task, &report, None, 4000)?;
        for value in &verified_values {
            assert!(body.markdown.contains(value));
        }
        Ok(report)
    }).unwrap().await.unwrap().unwrap();
    assert!(!root.join("readonly-write.txt").exists());
    println!(
        "Managed OpenCode {scenario} used one session and submitted {receipt} with {expected}"
    );
    runtime.shutdown().await;
    provider.kill().await.unwrap();
}

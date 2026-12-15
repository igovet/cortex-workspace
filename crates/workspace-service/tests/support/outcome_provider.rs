//! Exercise the real service provider dispatch and supervisor with a local gh fixture.
use super::*;
use cortex_core::{
    lifecycle::{
        completion::{self, EvidenceSnapshot},
        event_tx, outcome_review,
    },
    store::documents::{Publication, Publisher},
};
use sha2::{Digest, Sha256};

const TASK: &str = "provider-dispatch-fixture";
const REPOSITORY: &str = "fixture/early-close";
const ISSUES: [i64; 3] = [38, 40, 41];

pub(super) fn run() {
    let fixture = Fixture::new();
    let root = fixture.0.join("project");
    let bin = fixture.0.join("provider-bin");
    std::fs::create_dir(&bin).unwrap();
    let gh = bin.join("gh");
    std::fs::write(&gh, r#"#!/bin/sh
set -eu
[ "$1" = issue ] && [ "$4" = --repo ] && [ "$5" = github.com/fixture/early-close ]
case "$3" in 38|40|41) ;; *) exit 88;; esac
state=.git/provider-closed-"$3"
case "$2" in
  view)
    [ "$#" = 7 ] && [ "$6" = --json ] && [ "$7" = number,state,url ]
    printf 'view %s\n' "$3" >> .git/provider-log
    status=OPEN
    [ ! -e "$state" ] || status=CLOSED
    printf '{"number":%s,"state":"%s","url":"https://github.com/fixture/early-close/issues/%s"}\n' "$3" "$status" "$3"
    ;;
  close)
    [ "$#" = 5 ]
    printf 'close %s\n' "$3" >> .git/provider-log
    if [ "$3" = 40 ] && [ ! -e .git/provider-attempt-40 ]; then
      (set -C; : > .git/provider-attempt-40)
      exit 19
    fi
    (set -C; : > "$state")
    # Model a response lost after the provider applied the permanent effect.
    [ "$3" != 38 ] || exit 23
    ;;
  *) exit 89 ;;
esac
"#).unwrap();
    std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o700)).unwrap();
    // This mode is a standalone test process. Set the fixture PATH before Tokio starts.
    for token in [
        "GH_TOKEN",
        "GITHUB_TOKEN",
        "GH_ENTERPRISE_TOKEN",
        "GITHUB_ENTERPRISE_TOKEN",
    ] {
        std::env::remove_var(token);
    }
    std::env::remove_var("NO_PROXY");
    std::env::remove_var("no_proxy");
    std::env::set_var("HTTPS_PROXY", "http://127.0.0.1:1");
    std::env::set_var("https_proxy", "http://127.0.0.1:1");
    std::env::set_var(
        "PATH",
        std::env::join_paths([bin, PathBuf::from("/usr/bin"), PathBuf::from("/bin")]).unwrap(),
    );
    assert!(std::process::Command::new("/usr/bin/git")
        .current_dir(&root)
        .args([
            "remote",
            "add",
            "origin",
            "https://github.com/fixture/wrong-origin.git",
        ])
        .status()
        .unwrap()
        .success());
    tokio::runtime::Runtime::new().unwrap().block_on(async {
        tokio::time::timeout(Duration::from_secs(75), journey(&root))
            .await
            .expect("provider dispatch deadline")
            .unwrap();
    });
}

fn file(issue: i64) -> String {
    format!("issue-{issue}.txt")
}

fn node(issue: i64) -> String {
    format!("issue-{issue}")
}

fn argv(issue: i64) -> Vec<String> {
    vec![
        "/usr/bin/grep".into(),
        "-qx".into(),
        "fixed".into(),
        file(issue),
    ]
}

fn seed(store: &Store, root: &Path) -> CoreResult<cortex_core::ownership::OwnerEpoch> {
    let owner =
        TaskMachine::new(store).create(TASK, "Close verified issues independently", "owner")?;
    let plan = json!({
        "review_policy":{"intermediate":true},
        "outcomes": ISSUES.map(|issue| json!({"id": node(issue), "statement": format!("Close verified issue {issue}"),
            "ready_action": {"repository": REPOSITORY, "issue":issue}})),
        "tasks": ISSUES.map(|issue| json!({"id":node(issue),"delivers":[node(issue)]})),
        "verification": ISSUES.map(argv),
        "verification_outcomes_by_command": ISSUES.map(|issue| json!({"argv":argv(issue),"outcomes":[node(issue)]})),
    });
    store.write(|db| {
        db.execute("UPDATE runtime_tasks SET state='EXECUTING',revision=1,plan_json=? WHERE task_id=?", (plan.to_string(),TASK))?;
        event_tx(db,TASK,"USER_STEERING",json!({"text":"Close issues #38, #40, #41","request":"owner-approval"}))?;
        for issue in ISSUES {
            db.execute("INSERT INTO runtime_nodes VALUES (?,1,?,'worker-backend-dev','Fixture repair','[]',?,'execution','pending',NULL,NULL)",
                (TASK,node(issue),json!([file(issue)]).to_string()))?;
        }
        Ok(())
    })?;
    for issue in [38, 40] {
        let path = file(issue);
        std::fs::write(root.join(&path), b"fixed\n")?;
        std::fs::set_permissions(root.join(&path), std::fs::Permissions::from_mode(0o644))?;
        let command = argv(issue);
        let check = std::process::Command::new(&command[0])
            .args(&command[1..])
            .current_dir(root)
            .status()?;
        assert!(check.success());
        let hash = format!("{:x}", Sha256::digest(b"fixed\n"));
        let state = format!("file:644:{hash}");
        let mut snapshot = EvidenceSnapshot::default();
        snapshot.task_files.insert(path.clone(), state.clone());
        let work = format!("repair-{issue}");
        let channel = format!("channel-{work}");
        let reference = format!("native-command:provider-check-{issue}");
        let digest = format!(
            "{:x}",
            Sha256::digest(format!("cortex-work-set-v1\n{path}\n\0{path}\0{state}\n"))
        );
        let binding = json!({"kind":"work_set","work_set":[path],"digest":digest});
        let report = publish(store, &channel, "Completed repair")?;
        let check_receipt = json!({"argv":command,"cwd":root,"tool_call_ref":reference,
            "complete":true,"settled":true,"exit_code":check.code()});
        let result = json!({"report_ref":report.0,"report_digest":report.1,"checks":[
            {"outcome":"passed","evidence_strength":"verified","tool_call_ref":reference,"revision_binding":binding}
        ]});
        store.write(|db| {
            event_tx(db,TASK,"NATIVE_PROJECT_WRITTEN",json!({"channel_id":channel,"path":path}))?;
            let started = event_tx(db,TASK,"NATIVE_COMMAND_STARTED",json!({"ref":reference,"channel_id":channel}))?;
            event_tx(db,TASK,"NATIVE_COMMAND_FINISHED",json!({"channel_id":channel,"receipt":{
                "tool_call_ref":reference,"observation":{"changed_paths":[],"changed_paths_complete":true}
            }}))?;
            event_tx(db,TASK,"NATIVE_CHECK_WORK_SET",json!({"ref":reference,"stable":true,"start_digest":digest,
                "end_digest":digest,"work_set":[path],"started_event":started}))?;
            db.execute("INSERT INTO runtime_requests VALUES (?,'verified-check',?,'command_run','fixture',?)",
                (TASK,&channel,check_receipt.to_string()))?;
            settle(db, &node(issue), &work, "worker-backend-dev", &result)?;
            outcome_review::queue_tx(db,TASK)?;
            Ok(())
        })?;
        let review_assignment = format!("scoped-{issue}");
        let review_report = publish(
            store,
            &format!("channel-{review_assignment}"),
            "Independent approval",
        )?;
        let review_digest = completion::task_files_digest(&[path], &snapshot)?;
        store.write(|db| {
            let review_node: String = db.query_row(
                "SELECT json_extract(payload_json,'$.node') FROM runtime_events WHERE task_id=? AND type='OUTCOME_REVIEW_QUEUED'
                 AND json_extract(payload_json,'$.id')=? ORDER BY id DESC LIMIT 1",
                (TASK,node(issue)),|r| r.get(0))?;
            event_tx(db,TASK,"REVIEW_STARTED",json!({"assignment_ref":review_assignment,"revision_digest":review_digest}))?;
            settle(db, &review_node, &review_assignment, "worker-code-reviewer", &json!({
                "report_ref":review_report.0,"report_digest":review_report.1,"review_digest":review_digest,
                "review_binding":"task_files","verdict":"APPROVE","review_independence":{"status":"independent"},
                "goal_coverage":[{"id":node(issue),"delivered":true}]
            }))
        })?;
    }
    Ok(owner)
}

fn publish(store: &Store, channel: &str, body: &str) -> CoreResult<(String, String)> {
    let publisher = Publisher::new(store);
    let draft = publisher.create_draft(TASK, channel, "general", "fixture-draft")?;
    publisher.write_draft(
        TASK,
        channel,
        &draft.draft_id,
        &format!("Cortex draft ID: `{}`\n\n{body}", draft.draft_id),
    )?;
    let report = publisher.publish(
        TASK,
        channel,
        &draft.draft_id,
        "fixture-publish",
        Publication {
            title: body,
            summary: body,
            author: "fixture",
            source_revision: 0,
            artifacts: json!([]),
        },
    )?;
    Ok((report.report_id, report.sha256))
}

fn settle(
    db: &rusqlite::Transaction<'_>,
    node: &str,
    assignment: &str,
    role: &str,
    result: &Value,
) -> CoreResult<()> {
    let attempt = format!("attempt-{assignment}");
    let channel = format!("channel-{assignment}");
    assert_eq!(db.execute("UPDATE runtime_nodes SET status='completed',assignment_ref=?,result_json=? WHERE task_id=? AND node_id=?",
        (assignment,result.to_string(),TASK,node))?,1);
    db.execute("INSERT INTO delegation_provisioning
        (idempotency_key,task_id,attempt_id,role_id,step,status,channel_id,owner_epoch,created_at,updated_at)
        VALUES (?,?,?,?,'terminated','terminated',?,1,'now','now')",(assignment,TASK,&attempt,role,&channel))?;
    db.execute("INSERT INTO trusted_channels
        (channel_id,secret_hash,task_id,principal_thread_id,role,assignment_id,attempt_id,owner_epoch,issued_at,revoked_at)
        VALUES (?,'fixture',?,'thread','worker',?,?,1,'now','now')",(&channel,TASK,assignment,&attempt))?;
    db.execute("INSERT INTO capacity_reservations VALUES (?,'test-engine',?,?,?,'worker','released','now','now','process_exited')",
        (format!("capacity-{assignment}"),TASK,assignment,&attempt))?;
    event_tx(
        db,
        TASK,
        "WORKER_COMPLETED",
        json!({"assignment_ref":assignment,"attempt_id":attempt,"result":result}),
    )?;
    Ok(())
}

async fn journey(root: &Path) -> CoreResult<()> {
    let key = cortex_core::ProjectKey::new(root, cortex_core::StoreChannel::Dev)?;
    let host_key = key.clone();
    let host = tokio::task::spawn_blocking(move || {
        workspace_service::native_sessions::NativeHost::open(host_key)
    })
    .await
    .unwrap()?;
    let store = Store::open(key, OpenMode::RuntimeValidate)?;
    let owner = seed(&store, root)?;
    host.advance(TASK.into(), owner.clone()).await?;
    tokio::time::timeout(Duration::from_secs(8), async {
        loop {
            let denied = store.read(|db| {
                Ok(db.query_row(
                    "SELECT count(DISTINCT json_extract(payload_json,'$.outcome')) FROM runtime_events
                     WHERE task_id=? AND type='OUTCOME_PROVIDER_ERROR'
                     AND json_extract(payload_json,'$.code')='outcome_github_origin_unverified'",
                    [TASK], |row| row.get::<_,i64>(0),
                )?)
            })?;
            if denied == 2 { break; }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        Ok::<_, cortex_core::CoreError>(())
    }).await.expect("unrelated GitHub origin was not refused")?;
    assert!(!root.join(".git/provider-log").exists());
    assert!(std::process::Command::new("/usr/bin/git")
        .current_dir(root)
        .args([
            "remote",
            "set-url",
            "origin",
            &format!("https://github.com/{REPOSITORY}.git")
        ])
        .status()?
        .success());
    store.write(|db| {
        event_tx(
            db,
            TASK,
            "USER_STEERING",
            json!({
                "request":"confirmed-origin","text":"Close issues #38, #40, #41"
            }),
        )?;
        Ok(())
    })?;
    host.advance(TASK.into(), owner.clone()).await?;
    let confirmed = || {
        store.read(|db| Ok(db.query_row(
        "SELECT count(DISTINCT json_extract(payload_json,'$.issue')) FROM runtime_events
         WHERE task_id=? AND type='OUTCOME_ACTION_OBSERVED' AND json_extract(payload_json,'$.provider_state')='CLOSED'",
        [TASK],|r| r.get::<_,i64>(0))?))
    };
    let should_wait = || {
        store.read(|db| {
        let open: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM runtime_events WHERE task_id=? AND type='OUTCOME_ACTION_OBSERVED'
             AND json_extract(payload_json,'$.issue')=40 AND json_extract(payload_json,'$.provider_state')='OPEN'
             AND json_extract(payload_json,'$.mutation_attempted')=1)",
            [TASK], |row| row.get(0),
        )?;
        Ok(!open || cortex_core::lifecycle::outcome_readiness::provider_in_flight(db, TASK, None)?)
    })
    };
    let finished = tokio::time::timeout(Duration::from_secs(40), async {
        while confirmed()? != 1 || should_wait()? {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        Ok::<_, cortex_core::CoreError>(())
    })
    .await;
    if finished.is_err() {
        let evidence = store.read(|db| {
            let mut query = db.prepare(
                "SELECT type,payload_json FROM runtime_events WHERE task_id=?
                AND (type LIKE 'OUTCOME_%' OR type='NATIVE_OUTSIDE_SETTLED') ORDER BY id",
            )?;
            let rows = query.query_map([TASK], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?;
            Ok(rows.collect::<Result<Vec<_>, _>>()?)
        })?;
        panic!("fake gh did not confirm both issues: {evidence:?}");
    }
    finished.unwrap()?;
    let first = std::fs::read_to_string(root.join(".git/provider-log"))?;
    host.advance(TASK.into(), owner.clone()).await?;
    assert_eq!(
        std::fs::read_to_string(root.join(".git/provider-log"))?,
        first
    );
    assert!(!store.read(
        |db| cortex_core::lifecycle::outcome_readiness::provider_in_flight(db, TASK, None)
    )?);
    store.write(|db| {
        event_tx(
            db,
            TASK,
            "USER_STEERING",
            json!({"request":"retry-40","text":"Close #40"}),
        )?;
        Ok(())
    })?;
    host.advance(TASK.into(), owner.clone()).await?;
    tokio::time::timeout(Duration::from_secs(20), async {
        while confirmed()? != 2
            || store.read(|db| {
                cortex_core::lifecycle::outcome_readiness::provider_in_flight(db, TASK, None)
            })?
        {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        Ok::<_, cortex_core::CoreError>(())
    })
    .await
    .expect("fresh approval did not reconcile issue 40")?;
    host.advance(TASK.into(), owner).await?;
    let log = std::fs::read_to_string(root.join(".git/provider-log"))?;
    for issue in [38, 40] {
        let calls = log
            .lines()
            .filter(|line| line.ends_with(&format!(" {issue}")))
            .collect::<Vec<_>>();
        let once = [
            format!("view {issue}"),
            format!("close {issue}"),
            format!("view {issue}"),
        ];
        let expected = once
            .iter()
            .cycle()
            .take(if issue == 40 { 6 } else { 3 })
            .map(String::as_str)
            .collect::<Vec<_>>();
        assert_eq!(calls, expected);
    }
    assert!(log.lines().all(|line| !line.ends_with(" 41")));
    let status: String = store.read(|db| {
        Ok(db.query_row(
            "SELECT status FROM runtime_nodes WHERE task_id=? AND node_id='issue-41'",
            [TASK],
            |r| r.get(0),
        )?)
    })?;
    assert!(matches!(status.as_str(), "pending" | "running"));
    println!(
        "Local Git origin and fake gh confirmed issues 38 and 40 while issue 41 remained {status}"
    );
    Ok(())
}

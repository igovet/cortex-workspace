//! A real verifier process and a scripted coordinator, with no paid engine.
#[path = "support/hermetic.rs"]
mod hermetic;

use cortex_core::{
    channels::{self, Principal},
    lifecycle::{domain, plan},
    OpenMode, ProjectKey, Store, StoreChannel, TaskState,
};
use serde_json::{json, Value};
use std::{fs, os::unix::fs::DirBuilderExt, path::PathBuf, process::Command};
use workspace_service::native_sessions::NativeHost;

struct Project(PathBuf);
impl Drop for Project {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[tokio::test]
async fn real_failed_check_binds_output_to_one_launch_and_leaves_scope_to_the_coordinator() {
    let path = std::env::temp_dir().join(format!("verification-handoff-{}", std::process::id()));
    fs::DirBuilder::new().mode(0o700).create(&path).unwrap();
    let project = Project(path);
    assert!(Command::new("/usr/bin/git")
        .args(["init", "-q"])
        .current_dir(&project.0)
        .status()
        .unwrap()
        .success());
    fs::write(
        project.0.join("check.sh"),
        r#"printf 'probe=%s\n' "$1"
printf 'error: src/report.rs:17: bad input\n' >&2
exit 41
"#,
    )
    .unwrap();
    let key = ProjectKey::new(&project.0, StoreChannel::Dev).unwrap();
    let host = tokio::task::spawn_blocking(move || NativeHost::open(key))
        .await
        .unwrap()
        .unwrap();
    let owner = host
        .create(
            "t".into(),
            "Diagnose the invalid input".into(),
            "owner".into(),
        )
        .await
        .unwrap();
    let store = Store::open(
        ProjectKey::new(&project.0, StoreChannel::Dev).unwrap(),
        OpenMode::RuntimeValidate,
    )
    .unwrap();
    let argv = json!(["/bin/sh", "check.sh", "two words"]);
    store.write(|db| {
        db.execute("UPDATE runtime_tasks SET state='PLAN_READY',revision=1,plan_json=? WHERE task_id='t'",
            [json!({"tasks":[{"id":"work"}],"verification":[argv]}).to_string()])?;
        db.execute("INSERT INTO runtime_nodes VALUES ('t',1,'work','worker-general','Work','[]','[\"src\"]','execution','completed','a',?)",
            [json!({"report_ref":"r","report_digest":"f".repeat(64),"checks":[]}).to_string()])?;
        Ok(())
    }).unwrap();
    assert_eq!(
        host.advance("t".into(), owner.clone()).await.unwrap()["state"],
        "EXECUTING"
    );
    if let Err(error) = host.advance("t".into(), owner.clone()).await {
        assert_eq!(error.code(), "not_found");
    }
    tokio::task::spawn_blocking(move || drop(host))
        .await
        .unwrap();
    store.write(|db| {
        assert_eq!(domain::task_tx(db,"t")?, (TaskState::Planning,1));
        let one = |sql: &str| -> cortex_core::CoreResult<Value> {
            let mut query = db.prepare(sql)?;
            let mut rows = query.query([])?;
            let raw: String = rows.next()?.expect("missing command evidence").get(0)?;
            assert!(rows.next()?.is_none(), "ambiguous command evidence");
            Ok(serde_json::from_str(&raw)?)
        };
        let start = one("SELECT payload_json FROM runtime_events WHERE task_id='t' AND type='NATIVE_COMMAND_STARTED'")?;
        let intent = one("SELECT json_set(result_json,'$.run',request_key) FROM runtime_requests WHERE task_id='t' AND actor='native-verifier' AND operation='native_verification_intent'")?;
        let receipt = one("SELECT result_json FROM runtime_requests WHERE task_id='t' AND actor='native-verifier-output' AND operation='native_command_output'")?;
        let failed = one("SELECT payload_json FROM runtime_events WHERE task_id='t' AND type='VERIFICATION_FAILED'")?;
        let check = &failed["checks"][0];
        assert_eq!(failed["checks"].as_array().unwrap().len(),1);
        assert!(start["ref"].is_string());
        assert!(intent["run"].is_string());
        assert_eq!(start["verificationIndex"],0);
        assert_eq!(start["verificationRun"],intent["run"]);
        assert_eq!(receipt["run"],intent["run"]);
        assert_eq!(receipt["tool_call_ref"],start["ref"]);
        assert_eq!(check["receipt_ref"],start["ref"]);
        assert_eq!(intent["commands"],json!([argv]));
        for item in [&start,&receipt,check] {
            assert_eq!(item["argv"],argv);
            assert_eq!(item["revision"],1);
        }
        assert_eq!(receipt["owner_epoch"],owner.epoch);
        assert!(receipt["revision_digest"].is_string());
        assert_eq!(receipt["revision_digest"],intent["binding_digest"]);
        assert_eq!(receipt["revision_digest"],failed["revision_digest"]);
        let observation = &receipt["observation"];
        assert_eq!(observation["complete"],true);
        assert_eq!(observation["exit_code"],41);
        assert_eq!(check["exit_code"],41);
        assert_eq!(observation["stdout"],"probe=two words\n");
        assert_eq!(observation["stderr"],"error: src/report.rs:17: bad input\n");
        let context = cortex_core::recovery_context::snapshot(db,"t")?;
        let detail = &context["verification_failure"]["targeted_repairs"][0]["detail"];
        assert_eq!(detail["receipt_ref"],start["ref"]);
        assert_eq!(detail["files"],json!(["src/report.rs"]));
        // The reporter need not be the source of the bad input.
        let coordinator = channels::issue_tx(db,"t",&owner,Principal::Coordinator)?;
        let next = json!({
            "tasks":[{"id":"diagnose","role":"general","competencies":["debugging","testing"],
                "objective":format!("Trace the invalid fixture input from receipt {} before correcting it.", start["ref"]),
                "dependencies":[],"scope":["fixtures"],"delivers":["valid_input"]}],
            "outcomes":[{"id":"valid_input","statement":"The input fixture matches the required format"}],
            "verification":[detail["argv"]]
        });
        let accepted = plan::accept_tx(db,"t",&coordinator.channel_id,"diagnose",&next)?;
        assert_eq!(accepted["revision"],2);
        let scope = one("SELECT scope_json FROM runtime_nodes WHERE task_id='t' AND revision=2 AND stage='execution'")?;
        assert_eq!(scope,json!(["fixtures"]));
        assert_eq!(db.query_row("SELECT count(*) FROM runtime_events WHERE task_id='t' AND type IN ('VERIFICATION_REPAIR_ASSIGNED','VERIFICATION_PASSED')",[], |r|r.get::<_,i64>(0))?,0);
        Ok(())
    }).unwrap();
}

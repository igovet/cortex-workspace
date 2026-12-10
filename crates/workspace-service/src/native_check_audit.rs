//! A worker can compare only the retained check of an authorized predecessor.
//! The current checkout is observed on demand and no outcome is changed.
use cortex_core::{
    channels::{Credential, Identity},
    lifecycle::worker_checks,
    store::{documents::Publisher, executor::StoreExecutor},
    CoreError, CoreResult, Store,
};
use rusqlite::OptionalExtension;
use serde_json::{json, Value};
use std::path::PathBuf;

const INVENTORY_LIMIT: usize = 24;
const MAX_SCOPE_BYTES: usize = 16_384;

pub(super) async fn execute(
    executor: &StoreExecutor,
    credential: Credential,
    expected: Identity,
    args: Value,
) -> CoreResult<Value> {
    let c = credential.clone();
    let i = expected.clone();
    let audit = executor
        .read_store(move |store| prepare(store, &c, &i, &args))?
        .await
        .map_err(|_| CoreError::Refused("session_host_closed"))??;
    let binding = audit.identity();
    let value = audit.observe().await;
    executor
        .read_store(move |store| {
            crate::native_documents::authenticate(store, &credential, &expected)?;
            let current = store.read(|db| {
                current_revision(db, &expected)?;
                crate::native_project::identity_root(db, &expected)
            })?;
            if let Some((root, checkout)) = binding {
                if current != root
                    || crate::native_project::checkout_binding(store, &expected)? != checkout
                {
                    return Err(CoreError::Refused("channel_identity_changed"));
                }
            }
            Ok(())
        })?
        .await
        .map_err(|_| CoreError::Refused("session_host_closed"))??;
    Ok(crate::native_sources::reply(value))
}

pub(super) enum Audit {
    Reply(Value),
    Compare {
        root: PathBuf,
        checkout: Option<Value>,
        digest: String,
        work_set: Option<Vec<String>>,
        report: String,
        reference: String,
    },
}

fn insufficient(reason: &str) -> Audit {
    Audit::Reply(json!({"status":"insufficient","reason":reason}))
}

fn current_revision(db: &rusqlite::Connection, identity: &Identity) -> CoreResult<i64> {
    db.query_row(
        "SELECT n.revision FROM runtime_nodes n JOIN runtime_tasks t USING(task_id)
         WHERE n.task_id=? AND n.revision=t.revision AND n.assignment_ref=?
           AND n.status='running' AND n.result_json IS NULL",
        (&identity.task, identity.assignment.as_deref()),
        |r| r.get(0),
    )
    .optional()?
    .ok_or(CoreError::Refused("stale_assignment_result"))
}

pub(super) fn prepare(
    store: &Store,
    credential: &Credential,
    identity: &Identity,
    args: &Value,
) -> CoreResult<Audit> {
    crate::native_documents::authenticate(store, credential, identity)?;
    crate::native_documents::validate(identity, "audit_predecessor_check", args)?;
    let active = identity
        .assignment
        .as_deref()
        .filter(|_| identity.role == "worker")
        .ok_or(CoreError::Refused("worker_required"))?;
    let report = args["report_id"]
        .as_str()
        .ok_or(CoreError::Refused("invalid_arguments"))?;
    let (result, origin, root) = store.read(|db| {
        let current = current_revision(db, identity)?;
        let rows = db.prepare(
            "WITH results AS (
               SELECT task_id,revision,assignment_ref,result_json FROM runtime_nodes
               WHERE task_id=?1 AND stage='execution' AND status IN ('completed','failed')
               UNION ALL
               SELECT task_id,json_extract(payload_json,'$.revision'),
                 json_extract(payload_json,'$.previous_assignment'),json_extract(payload_json,'$.previous_result')
               FROM runtime_events WHERE task_id=?1 AND type='REVIEW_EVIDENCE_RETURNED' AND actor='runtime'
                    AND json_extract(payload_json,'$.previous_report')=?2
             )
             SELECT DISTINCT n.assignment_ref,n.result_json,e.payload_json,e.id
             FROM results n JOIN reports r ON r.task_id=n.task_id
               AND r.id=json_extract(n.result_json,'$.report_ref') AND r.kind='report'
             JOIN runtime_events e ON e.task_id=n.task_id AND e.type IN ('WORKER_COMPLETED','WORKER_FAILED')
               AND e.actor='runtime' AND json_extract(e.payload_json,'$.assignment_ref')=n.assignment_ref
               AND json_extract(e.payload_json,'$.result.report_ref')=r.id
             WHERE n.task_id=?1 AND r.id=?2 AND n.assignment_ref != ?3 AND n.revision <= ?4 LIMIT 2",
        )?.query_map((&identity.task, report, active, current), |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?))
        })?.collect::<Result<Vec<_>, _>>()?;
        let [(origin, raw, event)] = rows.as_slice() else {
            return Err(CoreError::Refused("audit_predecessor_unavailable"));
        };
        let result: Value = serde_json::from_str(raw)?;
        let event: Value = serde_json::from_str(event)?;
        if event["result"] != result {
            return Err(CoreError::Refused("audit_predecessor_unavailable"));
        }
        Ok((result, origin.clone(), crate::native_project::identity_root(db, identity)?))
    })?;
    let edition = Publisher::new(store).read_report_edition(&identity.task, report, None, 1)?;
    if result["report_digest"] != edition.0.sha256 {
        return Ok(insufficient("report_changed"));
    }
    let checks = result["checks"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    let Some(reference) = args["tool_call_ref"].as_str() else {
        let refs: Vec<_> = checks
            .iter()
            .filter(|check| {
                check["outcome"] == "passed"
                    && check["evidence_strength"] == "verified"
                    && check["tool_call_ref"].is_string()
            })
            .take(INVENTORY_LIMIT + 1)
            .map(|check| check["tool_call_ref"].clone())
            .collect();
        return Ok(Audit::Reply(json!({"report_id":report,
            "check_references":&refs[..refs.len().min(INVENTORY_LIMIT)],
            "partial":refs.len() > INVENTORY_LIMIT})));
    };
    let selected: Vec<_> = checks
        .iter()
        .filter(|check| check["tool_call_ref"] == reference)
        .take(2)
        .collect();
    let [check] = selected.as_slice() else {
        return Ok(insufficient("check_unavailable"));
    };
    if check["outcome"] != "passed" || check["evidence_strength"] != "verified" {
        return Ok(insufficient("check_unverified"));
    }
    let run = store.read(|db| {
        let channel: Option<String> = db.query_row(
            "SELECT channel_id FROM delegation_provisioning WHERE task_id=? AND idempotency_key=?",
            (&identity.task, &origin), |r| r.get(0),
        ).optional()?.flatten();
        let Some(channel) = channel else {
            return Ok(None);
        };
        let mut runs = worker_checks::load_runs(db, &identity.task, &channel)?
            .into_iter()
            .filter(|run| run.receipt["tool_call_ref"] == reference)
            .take(2)
            .collect::<Vec<_>>();
        if runs.len() != 1 {
            return Ok(None);
        };
        worker_checks::accept_recorded_bindings(
            db,
            &identity.task,
            std::slice::from_ref(*check),
            &mut runs,
        )?;
        let run = runs.pop().unwrap();
        let output = retained_output(db, &identity.task, &channel, &run.receipt)?;
        Ok(Some((run, output)))
    })?;
    let Some((mut run, output)) = run else {
        return Ok(insufficient("receipt_unavailable"));
    };
    run.output_verified = output.is_some_and(|(filename, digest, bytes)| {
        verified_output(store, &identity.task, &filename, &digest, bytes)
    });
    let binding = crate::native_project::checkout_binding(store, identity)?;
    let cwd_matches = run.receipt["cwd"]
        .as_str()
        .map(std::path::Path::new)
        .is_some_and(|cwd| {
            cwd.starts_with(&root)
                && !cwd
                    .components()
                    .any(|part| part == std::path::Component::ParentDir)
        });
    if !cwd_matches || run.receipt.get("checkout").filter(|c| !c.is_null()) != binding.as_ref() {
        return Ok(insufficient("checkout_binding_changed"));
    }
    let retained = result["project_digest"].as_str();
    let observed = worker_checks::evaluate(std::slice::from_ref(*check), &[run], retained)?;
    if observed[0]["outcome"] != "passed"
        || observed[0]["evidence_strength"] != "verified"
        || observed[0]["revision_binding"] != check["revision_binding"]
        || observed[0]["revision_digest"] != check["revision_digest"]
    {
        return Ok(insufficient("receipt_unverified"));
    }
    let bound = &check["revision_binding"];
    let (digest, work_set) = match bound["kind"].as_str() {
        Some("checkout") => (check["revision_digest"].as_str(), None),
        Some("work_set") => {
            let work_set: Vec<String> = serde_json::from_value(bound["work_set"].clone())?;
            if work_set.is_empty()
                || work_set.len() > worker_checks::WORK_SET_LIMIT
                || serde_json::to_vec(&work_set)?.len() > MAX_SCOPE_BYTES
            {
                return Ok(Audit::Reply(
                    json!({"status":"insufficient","reason":"work_set_unobservable",
                    "scope":{"kind":"work_set","entry_count":work_set.len()}}),
                ));
            }
            (bound["digest"].as_str(), Some(work_set))
        }
        _ => return Ok(insufficient("check_binding_unavailable")),
    };
    let Some(digest) = digest.filter(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()))
    else {
        return Ok(insufficient("check_binding_unavailable"));
    };
    Ok(Audit::Compare {
        root,
        checkout: binding,
        digest: digest.to_owned(),
        work_set,
        report: report.to_owned(),
        reference: reference.to_owned(),
    })
}

fn retained_output(
    db: &rusqlite::Connection,
    task: &str,
    channel: &str,
    receipt: &Value,
) -> CoreResult<Option<(String, String, i64)>> {
    let Some(id) = receipt["large_output_id"].as_str() else {
        return Ok(None);
    };
    let output: Option<(String, String, i64)> = db
        .query_row(
            "SELECT filename,source_ref,byte_count FROM large_outputs
         WHERE task_id=? AND owner_scope=? AND id=? AND source_kind='terminal'
           AND source_ref IS NOT NULL
           AND truncated=0 AND exit_code=0 AND failure IS NULL AND signal IS NULL",
            (task, channel, id),
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    Ok(output.filter(|(filename, _, bytes)| {
        !filename.contains('/')
            && !filename.contains("..")
            && (0..=64 * 1024 * 1024).contains(bytes)
            && receipt["byte_count"].as_i64() == Some(*bytes)
            && receipt["signal"].is_null()
    }))
}

fn verified_output(store: &Store, task: &str, filename: &str, digest: &str, bytes: i64) -> bool {
    use sha2::{Digest, Sha256};
    use std::io::Read;
    let path = store
        .key()
        .directory()
        .join(task)
        .join(".native-output")
        .join(filename);
    let Ok(file) = cortex_core::store::locks::open_private(&path, false, false) else {
        return false;
    };
    if !file
        .metadata()
        .is_ok_and(|m| m.is_file() && m.len() == bytes as u64)
    {
        return false;
    }
    let mut hasher = Sha256::new();
    let mut reader = file.take(bytes as u64 + 1);
    std::io::copy(&mut reader, &mut hasher)
        .is_ok_and(|size| size == bytes as u64 && format!("{:x}", hasher.finalize()) == digest)
}

impl Audit {
    fn identity(&self) -> Option<(PathBuf, Option<Value>)> {
        match self {
            Self::Compare { root, checkout, .. } => Some((root.clone(), checkout.clone())),
            Self::Reply(_) => None,
        }
    }

    pub(super) async fn observe(self) -> Value {
        let (root, digest, work_set, report, reference) = match self {
            Self::Reply(value) => return value,
            Self::Compare {
                root,
                digest,
                work_set,
                report,
                reference,
                ..
            } => (root, digest, work_set, report, reference),
        };
        let (scope, current) = if let Some(paths) = work_set {
            let current = crate::native_work_set::observe(root, paths.clone()).await;
            (json!({"kind":"work_set","entries":paths}), current)
        } else {
            let mut scope = json!({"kind":"checkout","coverage":"Tracked and unignored untracked checkout contents, or observable deliverables in a folder without Git. Ignored files and runtime state are excluded."});
            let current = crate::native_effects::observe_audit_checkout(root)
                .await
                .ok()
                .map(|(digest, count, paths)| {
                    scope["entry_count"] = json!(count);
                    scope["sample_partial"] = json!(count > paths.len());
                    scope["path_sample"] = json!(paths);
                    digest
                });
            (scope, current)
        };
        let status = match current.as_deref() {
            Some(value) if value == digest => "same",
            Some(_) => "changed",
            None => "insufficient",
        };
        let mut reply = json!({"status":status,"report_id":report,"tool_call_ref":reference,
            "scope":scope});
        if status == "insufficient" {
            reply["reason"] = json!("current_scope_unobservable");
        }
        reply
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cortex_core::{
        channels::{self, Principal},
        lifecycle::{self, TaskMachine},
        OpenMode, ProjectKey, StoreChannel,
    };
    use std::{io::Write, os::unix::fs::PermissionsExt};

    #[tokio::test]
    async fn native_audit_compares_a_prior_failed_assignment_without_rerunning_its_checks() {
        let root = std::env::temp_dir().join(format!(
            "native-past-check-{}",
            crate::native_effects::identity().unwrap()
        ));
        std::fs::create_dir(&root).unwrap();
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(&root)
            .status()
            .unwrap()
            .success());
        std::fs::create_dir(root.join("src")).unwrap();
        let path = root.join("src/module.txt");
        let original: String = (0..4096).map(|i| format!("original line {i}\n")).collect();
        std::fs::write(&path, &original).unwrap();
        std::fs::write(root.join("outside.txt"), "outside").unwrap();
        assert!(std::process::Command::new("git")
            .args(["add", "--all"])
            .current_dir(&root)
            .status()
            .unwrap()
            .success());

        let key = ProjectKey::new(&root, StoreChannel::Dev).unwrap();
        let store = Store::open(key.clone(), OpenMode::Initialize).unwrap();
        let owner = TaskMachine::new(&store)
            .create("t", "audit", "owner")
            .unwrap();
        let producer = store.write(|db| {
            db.execute("UPDATE runtime_tasks SET state='EXECUTING',revision=7 WHERE task_id='t'", [])?;
            db.execute("INSERT INTO runtime_nodes
                VALUES ('t',7,'retest_full','worker-backend-dev','Run checks','[]','[]','execution','running','producer',NULL)", [])?;
            channels::issue_tx(db, "t", &owner, Principal::Worker { assignment: "producer" })
        }).unwrap();
        store
            .write(|db| channels::bind_session_tx(db, &producer, "producer-session"))
            .unwrap();
        let producer_id = store
            .read(|db| channels::authenticate(db, &producer.channel_id, producer.secret(), true))
            .unwrap();
        let output = store.key().directory().join("t/.native-output");
        cortex_core::store::locks::private_directory(output.parent().unwrap(), true).unwrap();
        cortex_core::store::locks::private_directory(&output, true).unwrap();
        let observed = crate::native_effects::observe(root.clone()).await.unwrap();
        let work_set = ["src/module.txt".to_owned()];
        let work_digest = crate::native_work_set::digest(&root, &work_set).unwrap();
        let mut checks = Vec::new();
        for (reference, code, checkout_digest) in [
            ("checkout-pass", 0, observed.project_digest.clone()),
            ("scoped-pass", 0, None),
            ("device-failed", 1, None),
        ] {
            let filename = format!("{reference}.bin");
            let mut file =
                cortex_core::store::locks::open_private(&output.join(&filename), true, false)
                    .unwrap();
            file.write_all(reference.as_bytes()).unwrap();
            let hash = crate::native_project::digest(reference.as_bytes());
            let receipt = json!({"tool_call_ref":reference,"argv":["cargo","test","--test",reference],
                "cwd":root,"profile":"development","complete":true,"settled":true,
                "exit_code":code,"failure":null,"large_output_id":reference,"byte_count":reference.len(),
                "revision_digest":checkout_digest});
            store.write(|db| {
                db.execute("INSERT INTO large_outputs VALUES (?,'t',?,'terminal',?,?,?,0,?,NULL,NULL,'fixture')",
                    (reference, &producer.channel_id, &hash, &filename, reference.len() as i64, code))?;
                db.execute("INSERT INTO runtime_requests VALUES ('t',?,?,'command_run','bound',?)",
                    (reference, &producer.channel_id, receipt.to_string()))?;
                if reference == "scoped-pass" {
                    let start = lifecycle::event_tx(db, "t", "NATIVE_COMMAND_STARTED",
                        json!({"ref":reference,"channel_id":producer.channel_id}))?;
                    lifecycle::event_tx(db, "t", "NATIVE_CHECK_WORK_SET", json!({
                        "ref":reference,"assignment_ref":"producer","work_set":work_set,
                        "stable":true,"started_event":start,"start_digest":work_digest,"end_digest":work_digest
                    }))?;
                }
                Ok(())
            }).unwrap();
            checks.push(json!({"name":reference,"tool_call_ref":reference,
                "outcome":if code == 0 {"passed"} else {"failed"}}));
        }
        let skeleton = cortex_core::assignment_brief::skeleton("worker-backend-dev", "execution");
        let mut report = String::from("# Check results\n");
        for section in skeleton["sections"].as_array().unwrap() {
            report.push_str(&format!(
                "\n{}\n\nRetained fixture observations.\n",
                section["heading"].as_str().unwrap()
            ));
        }
        let published = crate::native_results::submit(&store, &producer, &producer_id,
            &json!({"request_key":"publish","report":report,"summary":"One required check failed",
                "checks":checks,"assignment_outcome":"failed",
                "blocker":{"kind":"tool_unavailable","capability":"device","detail":"The device was unavailable."}}),
            observed, &[]).unwrap();
        let auditor = store.write(|db| {
            assert_eq!(db.query_row("SELECT status FROM runtime_nodes WHERE assignment_ref='producer'",
                [], |r| r.get::<_, String>(0))?, "failed");
            db.execute("UPDATE runtime_tasks SET state='EXECUTING',revision=8,blocker=NULL WHERE task_id='t'", [])?;
            db.execute("INSERT INTO runtime_nodes
                VALUES ('t',8,'final_evidence_audit','worker-backend-dev','Check prior evidence','[]','[]','execution','running','auditor',NULL)", [])?;
            channels::issue_tx(db, "t", &owner, Principal::Worker { assignment: "auditor" })
        }).unwrap();
        store
            .write(|db| channels::bind_session_tx(db, &auditor, "auditor-session"))
            .unwrap();
        let auditor_id = store
            .read(|db| channels::authenticate(db, &auditor.channel_id, auditor.secret(), true))
            .unwrap();
        TaskMachine::new(&store)
            .create("other", "unrelated", "owner")
            .unwrap();
        store.write(|db| {
            db.execute("INSERT INTO reports VALUES ('foreign','other','report','foreign.md','fixture')", [])?;
            Ok(())
        }).unwrap();
        drop(store);
        let executor = StoreExecutor::open(key).unwrap();
        let call = |reference: Option<&str>| {
            let mut args = json!({"report_id":published["report_ref"]});
            if let Some(reference) = reference {
                args["tool_call_ref"] = json!(reference);
            }
            execute(&executor, auditor.clone(), auditor_id.clone(), args)
        };
        let listed = call(None).await.unwrap();
        assert_eq!(
            listed["structuredContent"]["check_references"],
            json!(["checkout-pass", "scoped-pass"])
        );
        let same_checkout = call(Some("checkout-pass")).await.unwrap();
        assert_eq!(
            same_checkout["structuredContent"]["status"], "same",
            "{same_checkout}"
        );
        assert_eq!(
            same_checkout["structuredContent"]["scope"]["kind"],
            "checkout"
        );
        assert!(same_checkout["structuredContent"]["scope"]["path_sample"]
            .as_array()
            .unwrap()
            .contains(&json!("src/module.txt")));
        assert_eq!(
            call(Some("device-failed")).await.unwrap()["structuredContent"]["status"],
            "insufficient"
        );
        let unrelated: String = (0..4096)
            .map(|line| format!("unrelated dirty line {line}\n"))
            .collect();
        std::fs::write(root.join("outside.txt"), unrelated).unwrap();
        assert_eq!(
            call(Some("checkout-pass")).await.unwrap()["structuredContent"]["status"],
            "changed"
        );
        let same_work_set = call(Some("scoped-pass")).await.unwrap();
        assert_eq!(
            same_work_set["structuredContent"]["status"], "same",
            "{same_work_set}"
        );
        assert_eq!(
            same_work_set["structuredContent"]["scope"]["entries"],
            json!(work_set)
        );
        std::fs::write(&path, format!("{original}changed last line\n")).unwrap();
        let diff = std::process::Command::new("git")
            .args(["diff", "--"])
            .current_dir(&root)
            .output()
            .unwrap();
        assert!(diff.status.success());
        let diff = String::from_utf8(diff.stdout).unwrap();
        assert!(diff.find("diff --git a/src/module.txt").unwrap() > 64 * 1024);
        assert_eq!(
            call(Some("scoped-pass")).await.unwrap()["structuredContent"]["status"],
            "changed"
        );
        std::fs::rename(root.join(".git"), root.join("saved-git")).unwrap();
        // A plain folder remains observable even after its Git metadata is
        // removed; its current literal contents still provide a complete
        // checkout digest.  Exercise the real unavailable case with the
        // bounded plain-folder walker, which reports an incomplete scope.
        assert_eq!(
            call(Some("scoped-pass")).await.unwrap()["structuredContent"]["status"],
            "changed"
        );
        let _walk_limit = crate::native_effects::PlainWalkLimit::set(&root, 1);
        let insufficient = call(Some("checkout-pass")).await.unwrap();
        assert_eq!(insufficient["structuredContent"]["status"], "insufficient");
        assert_eq!(
            insufficient["structuredContent"]["scope"]["kind"],
            "checkout"
        );
        assert_eq!(
            execute(
                &executor,
                auditor.clone(),
                auditor_id.clone(),
                json!({"report_id":"foreign","tool_call_ref":"checkout-pass"})
            )
            .await
            .unwrap_err()
            .code(),
            "audit_predecessor_unavailable"
        );
        let runs = executor.read(|db| {
            Ok(db.query_row("SELECT count(*) FROM runtime_requests WHERE task_id='t' AND operation='command_run'",
                [], |r| r.get::<_, i64>(0))?)
        }).unwrap().await.unwrap().unwrap();
        assert_eq!(runs, 3);
        drop(executor);
        std::fs::remove_dir_all(root).unwrap();
    }
}

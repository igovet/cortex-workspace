//! Refill fixtures run in parallel. Each multi-threaded Tokio runtime uses two
//! workers rather than creating a CPU-sized pool per test.
use super::external_probe::probe_external_with_tcp;
use super::*;
use crate::native_route_hold::{Attempt as RouteAttempt, RouteKey};
use serde_json::json;
use std::sync::Arc;

#[test]
fn planning_continuation_requests_a_plan_instead_of_repeating_replan() {
    let prompt = coordinator_continuation_prompt("PLANNING");
    assert!(prompt.contains("plan_submit"));
    assert!(prompt.contains("Do not send replan_request"));
    // A recovery/reconciliation boundary retains the escalation action.
    let recovery = coordinator_continuation_prompt("RECONCILING");
    assert!(recovery.contains("continue with replan_request"));
}

async fn fixture() -> (
    Arc<Runtime>,
    cortex_core::ownership::OwnerEpoch,
    String,
    std::path::PathBuf,
) {
    fixture_with_routes(Arc::new(UnqualifiedRoutes)).await
}

async fn open_refill_runtime(root: PathBuf, routes: Arc<dyn NativeRoutes>) -> Arc<Runtime> {
    let runtime =
        tokio::task::spawn_blocking(move || Runtime::open(&root, "project", routes).unwrap())
            .await
            .unwrap();
    Arc::new(runtime)
}

async fn fixture_with_routes(
    routes: Arc<dyn NativeRoutes>,
) -> (Arc<Runtime>, OwnerEpoch, String, PathBuf) {
    let root = std::env::temp_dir().join(format!("refill-{}", crate::identity().unwrap()));
    std::fs::create_dir(&root).unwrap();
    let runtime = open_refill_runtime(root.clone(), routes).await;
    let owner = runtime.host.executor.publication(|store| {
        let owner = cortex_core::lifecycle::TaskMachine::new(store).create("t", "g", "owner")?;
        store.write(|db| {
            db.execute("UPDATE runtime_tasks SET state='EXECUTING',revision=1 WHERE task_id='t'", [])?;
            db.execute("INSERT INTO runtime_nodes VALUES ('t',1,'next','worker-devops-engineer','Work','[]','[\"src\"]','execution','pending',NULL,NULL)", [])?;
            Ok(())
        })?;
        Ok(owner)
    }).unwrap().await.unwrap().unwrap();
    (runtime, owner, "t".into(), root)
}

fn owner_cards(runtime: &Arc<Runtime>) -> crate::native_owner_actions::Place {
    crate::native_owner_actions::Place {
        project: "project".into(),
        name: "Fixture".into(),
        executor: runtime.host.executor.clone(),
        runtime: Some(runtime.clone()),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn native_obstacle_card_resolution_dispatches_only_the_blocked_node() {
    use crate::native_owner_actions::{act, list, Act};
    let (runtime, owner, task, root) = fixture().await;
    runtime.host.executor.write(|db| {
        let result = json!({"blocker":{"kind":"missing_access","detail":"HTTP 403 from https://registry.npmjs.org/"}});
        db.execute("UPDATE runtime_nodes SET status='failed',assignment_ref='old-work',result_json=? WHERE node_id='next'", [result.to_string()])?;
        db.execute("INSERT INTO runtime_nodes VALUES ('t',1,'sibling','worker-backend-dev','Done','[]','[]','execution','completed','kept','{}')", [])?;
        db.execute("INSERT INTO runtime_nodes VALUES ('t',1,'dependent','worker-backend-dev','Wait','[\"next\"]','[]','execution','pending',NULL,NULL)", [])?;
        Ok(())
    }).unwrap().await.unwrap().unwrap();
    let wait = runtime
        .host
        .advance(task.clone(), owner.clone())
        .await
        .unwrap();
    assert_eq!(wait["obstacleWait"], true);
    assert_eq!(wait["state"], "EXECUTING");
    let place = owner_cards(&runtime);
    let cards = list(std::slice::from_ref(&place)).await;
    let card = &cards["actions"][0];
    assert_eq!(card["service"], "registry.npmjs.org");
    let id = card["actionId"].as_str().unwrap();
    assert_eq!(
        act(&place, id, Act::Dismiss).await.unwrap()["outcome"],
        "resolved"
    );
    assert!(act(&place, id, Act::Dismiss).await.is_err());
    let retry = runtime.host.advance(task.clone(), owner).await.unwrap();
    let assignments = retry["assignments"].as_array().unwrap();
    assert_eq!(assignments.len(), 1);
    assert_eq!(assignments[0]["node"], "next");
    assert_ne!(assignments[0]["assignment_ref"], "old-work");
    assert_eq!(list(&[place]).await["actions"], json!([]));
    runtime.shutdown().await;
    drop(runtime);
    std::fs::remove_dir_all(root).unwrap();
}

/// The owner-decision turn deadline of [`DecisionPeer`]: the runtime's own bound for that
/// turn (`OWNER_DECISION_TURN_BOUND`), which the route deadline can only shorten.
const DECISION_PEER_DEADLINE: std::time::Duration = std::time::Duration::from_secs(60);

/// [`CapacityPeer`] whose route deadline is the full owner-decision bound. The decision
/// deadline starts before the shell peer is spawned and handshaken, so with the 5 s capacity
/// deadline a peer that a loaded host started slowly ended its turn as a `timeout` rather
/// than the failure under test. Only the `timeout` case reaches the deadline, and it does so
/// by advancing paused time, never by waiting for it.
struct DecisionPeer;
impl NativeRoutes for DecisionPeer {
    fn worker_route(
        &self,
        root: &Path,
        role: &str,
        node: &Value,
        evidence: &cortex_core::routing::Evidence,
        escalated: bool,
        previous: Option<&str>,
    ) -> CoreResult<SessionRoute> {
        let mut route =
            CapacityPeer.worker_route(root, role, node, evidence, escalated, previous)?;
        route.deadline = DECISION_PEER_DEADLINE;
        Ok(route)
    }

    fn route(&self, root: &Path, label: &str) -> CoreResult<SessionRoute> {
        let mut route = CapacityPeer.route(root, label)?;
        route.deadline = DECISION_PEER_DEADLINE;
        Ok(route)
    }
}

#[tokio::test(flavor = "current_thread")]
async fn unfinished_owner_consultation_never_opens_owner_question() {
    use cortex_core::lifecycle::{event_tx, obstacles};
    use std::time::Duration;
    for (language, failure, live) in [
        ("en", "turn_failed", false),
        ("ru", "timeout", true),
        ("en", "no_decision", false),
    ] {
        let (mut runtime, owner, task, root) = fixture_with_routes(Arc::new(DecisionPeer)).await;
        runtime.host.executor.write(move |db| {
            let result = json!({"blocker":{"kind":"owner_decision","detail":"Retain the old API?"}});
            db.execute("UPDATE runtime_tasks SET plan_json=? WHERE task_id='t'",
                [json!({"verification":[["verify-api","--strict"]]}).to_string()])?;
            db.execute("UPDATE runtime_nodes SET dependencies_json='[\"audit\"]' WHERE node_id='next'", [])?;
            db.execute("INSERT INTO runtime_nodes VALUES ('t',1,'audit','worker-qa-engineer','Audit','[]','[]','execution','completed','audit-worker',?)",
                [json!({"report_ref":"r_0a1b2c3d4e5f"}).to_string()])?;
            db.execute("UPDATE runtime_nodes SET status='failed',assignment_ref='old-work',result_json=? WHERE node_id='next'",
                [result.to_string()])?;
            if live {
                db.execute("INSERT INTO runtime_nodes VALUES ('t',1,'other','worker-devops-engineer','Keep working','[]','[\"lib\"]','execution','pending',NULL,NULL)", [])?;
            }
            if failure == "no_decision" {
                db.execute("INSERT INTO runtime_nodes VALUES ('t',1,'technical','worker-backend-dev','Unrelated failure','[]','[]','execution','failed','old-technical','{}')", [])?;
            }
            event_tx(db, "t", "NATIVE_TASK_SETTINGS", json!({"settings":{"language":language}}))?;
            obstacles::classify_failed_tx(db, "t")?;
            assert!(obstacles::decision_trigger(db, "t", None)?.is_some());
            Ok(())
        }).unwrap().await.unwrap().unwrap();
        if failure == "turn_failed" {
            // Restart with a durable trigger and no channel issued yet.
            runtime.shutdown().await;
            drop(runtime);
            runtime = open_refill_runtime(root.clone(), Arc::new(DecisionPeer)).await;
            std::fs::write(root.join("interrupt-orchestrator"), "").unwrap();
        } else if failure == "no_decision" {
            std::fs::write(root.join("release-orchestrator"), "").unwrap();
        }
        std::fs::write(root.join("owner-decision-fixture"), language).unwrap();
        let (cancel, cancelled) = watch::channel(false);
        let pump = {
            let (runtime, owner, task) = (runtime.clone(), owner.clone(), task.clone());
            tokio::spawn(async move { runtime.progress(&task, &owner, cancelled).await })
        };
        if failure == "timeout" {
            // Advance the deadline only after the peer has validated the prompt.
            // That tests a genuinely unanswered prompt, not a slow handshake.
            // The live sibling must be past its own handshake too, or the advance would
            // expire that worker's protocol request as well.
            entered(&root, "orchestrator").await;
            entered(&root, "other").await;
            tokio::time::pause();
            // The owner decision turn ends on its own whole-turn budget, not the route deadline.
            tokio::time::advance(OWNER_DECISION_TURN_BOUND).await;
            tokio::time::resume();
        }
        // A hang guard, not a deadline under test: it outlasts the decision deadline so a
        // turn that never settles ends as the runtime's own `timeout` disposition (and a
        // reason mismatch below) rather than an anonymous elapsed guard.
        let (disposition, starts, siblings, questions) = tokio::time::timeout(OWNER_DECISION_TURN_BOUND + Duration::from_secs(30), async {
            loop {
                let result = runtime.host.executor.read(move |db| {
                    use rusqlite::OptionalExtension;
                    let disposition: Option<String> = db.query_row(
                        "SELECT payload_json FROM runtime_events
                         WHERE type='OWNER_DECISION_CONSULTATION_UNRESOLVED'
                           AND json_extract(payload_json,'$.assignment_ref')='old-work'",
                        [], |r| r.get(0),
                    ).optional()?;
                    let starts: i64 = db.query_row("SELECT count(*) FROM runtime_events WHERE type='OWNER_DECISION_COORDINATOR_STARTED'",
                        [], |r| r.get(0))?;
                    let siblings: i64 = db.query_row("SELECT count(*) FROM capacity_reservations WHERE kind='worker' AND state='reserved'",
                        [], |r| r.get(0))?;
                    let questions: i64 = db.query_row(
                        "SELECT count(*) FROM pending_questions WHERE assignment_ref='old-work'",
                        [], |r| r.get(0),
                    )?;
                    Ok((disposition, starts, siblings, questions))
                }).unwrap().await.unwrap().unwrap();
                if let (Some(disposition), starts, siblings, questions) = result {
                    break (serde_json::from_str::<Value>(&disposition).unwrap(), starts, siblings, questions);
                }
                tokio::time::sleep(Duration::from_millis(15)).await;
            }
        }).await.unwrap();
        let received = std::fs::read_to_string(root.join("decision-prompts"));
        assert_eq!(received.as_deref().ok(), Some("received\n"),
            "the peer did not receive exactly one matching decision prompt for {failure}: {received:?}; {disposition}");
        assert_eq!(disposition["reason"], failure);
        assert_eq!(starts, 1);
        assert_eq!(siblings, i64::from(live));
        assert_eq!(questions, 0);
        cancel.send_replace(true);
        let _ = tokio::time::timeout(Duration::from_secs(10), pump)
            .await
            .unwrap()
            .unwrap();
        runtime.shutdown().await;
        drop(runtime);
        std::fs::remove_dir_all(root).unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn native_sprint_plan_review_dispatches_with_an_active_writer() {
    use cortex_core::{lifecycle, scheduler};
    let (runtime, owner, task, root) = fixture().await;
    runtime.host.executor.publication(|store| {
        let peer = lifecycle::TaskMachine::new(store).create("peer", "Other work", "peer-owner")?;
        store.write(|db| {
            let policy = scheduler::policy::NativePolicy::default();
            db.execute("UPDATE runtime_tasks SET state='EXECUTING',revision=1 WHERE task_id='peer'", [])?;
            db.execute("INSERT INTO runtime_nodes VALUES ('peer',1,'write','worker-backend-dev','Work','[]','[\"backend/\",\"dashboard/\",\"docs/\"]','execution','pending',NULL,NULL)", [])?;
            assert_eq!(scheduler::claim_ready_tx(db, "peer", &peer, "fixture", &policy)?.len(), 1);
            db.execute("DELETE FROM runtime_nodes WHERE task_id='t'", [])?;
            db.execute("UPDATE runtime_tasks SET state='PLANNING' WHERE task_id='t'", [])?;
            lifecycle::event_tx(db, "t", "SPRINT_PLANNING_BOUND", json!({"policy":lifecycle::sprint_planning::POLICY}))?;
            let tasks = json!([{"key":"first","title":"First","description":"Do the work","dependsOn":[]}]);
            let args = json!({"request_key":"submit","tasks":tasks});
            assert_eq!(lifecycle::sprint_planning::submit_tx(db, "t", "coordinator", "submit", &args, &tasks)?["review"], "scheduled");
            assert!(scheduler::policy::write_conflict_tx(db, "t")?.is_none());
            let obstacles = scheduler::policy::claim_obstacles_tx(db, "t", policy.now_seconds)?;
            assert_eq!(obstacles[0]["reason"], "claimable");
            // The plan review does not reserve the checkout in the other direction.
            db.execute("INSERT INTO runtime_nodes VALUES ('peer',1,'also-write','worker-backend-dev','Work','[]','[\"frontend/\"]','execution','pending',NULL,NULL)", [])?;
            assert_eq!(scheduler::claim_ready_tx(db, "peer", &peer, "fixture", &policy)?.len(), 1);
            Ok(())
        })
    }).unwrap().await.unwrap().unwrap();

    let step = runtime.host.advance(task, owner).await.unwrap();
    assert_eq!(step["state"], "REVIEWING");
    assert_eq!(step["writeConflict"], false);
    assert_eq!(step["assignments"].as_array().unwrap().len(), 1);
    assert_eq!(step["assignments"][0]["node"], "_plan_review_1");
    assert_eq!(step["assignments"][0]["stage"], "review");
    runtime
        .host
        .executor
        .read(|db| {
            assert_eq!(
                db.query_row(
                    "SELECT status FROM runtime_nodes WHERE task_id='peer' AND node_id='write'",
                    [],
                    |r| r.get::<_, String>(0)
                )?,
                "running"
            );
            Ok(())
        })
        .unwrap()
        .await
        .unwrap()
        .unwrap();
    runtime.shutdown().await;
    drop(runtime);
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn native_sprint_revision_review_does_not_bind_checkout_bytes() {
    use cortex_core::lifecycle::{self, completion::EvidenceSnapshot};
    let (runtime, owner, task, root) = fixture().await;
    runtime.host.executor.publication(|store| {
        lifecycle::TaskMachine::new(store).create("peer", "Other work", "peer-owner")?;
        store.write(|db| {
            db.execute("UPDATE runtime_tasks SET state='EXECUTING',revision=1 WHERE task_id='peer'", [])?;
            db.execute("INSERT INTO runtime_nodes VALUES ('peer',1,'write','worker-backend-dev','Write','[]','[\"docs/\"]','execution','running','peer-work',NULL)", [])?;
            db.execute("UPDATE runtime_tasks SET state='REVIEWING' WHERE task_id='t'", [])?;
            db.execute("UPDATE runtime_nodes SET status='completed' WHERE task_id='t'", [])?;
            lifecycle::event_tx(db, "t", "NATIVE_PROJECT_WRITTEN", json!({"path":"src/file.rs"}))?;
            db.execute("INSERT INTO runtime_nodes VALUES ('t',1,'_sprint_revision_review_1','worker-code-reviewer','Review proposal','[]','[\"**\"]','review','pending',NULL,NULL)", [])?;
            Ok(())
        })
    }).unwrap().await.unwrap().unwrap();
    let step = runtime.host.advance(task, owner).await.unwrap();
    assert_eq!(step["writeConflict"], false);
    let item = &step["assignments"][0];
    assert_eq!(item["node"], "_sprint_revision_review_1");
    let assignment = item["assignment_ref"].as_str().unwrap().to_owned();
    runtime
        .host
        .executor
        .write(move |db| {
            assert_eq!(
                lifecycle::completion::review_bound_files(db, "t", &assignment)?,
                Some(vec![])
            );
            assert!(
                lifecycle::completion::review_change_set_limits_tx(db, "t", &assignment)?
                    .is_empty()
            );
            let unrelated_checkout = EvidenceSnapshot {
                project_digest: Some("f".repeat(64)),
                ..Default::default()
            };
            assert!(lifecycle::review::preflight_result_tx(
                db,
                "t",
                &assignment,
                "review-result",
                &unrelated_checkout,
            )?
            .is_none());
            Ok(())
        })
        .unwrap()
        .await
        .unwrap()
        .unwrap();
    runtime.shutdown().await;
    drop(runtime);
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn review_packet_preparation_allows_peer_writes_and_rebuilds_stale_bytes() {
    use std::time::Duration;

    let (runtime, owner, task, root) = fixture().await;
    let path = root.join("large.txt");
    let base: Vec<_> = (0..4096)
        .map(|i| format!("This is baseline line {i}\n"))
        .collect();
    std::fs::write(&path, base.concat()).unwrap();
    let git = |args: &[&str]| {
        assert!(std::process::Command::new("/usr/bin/git")
            .args([
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.invalid"
            ])
            .args(args)
            .current_dir(&root)
            .status()
            .unwrap()
            .success());
    };
    git(&["init", "-q"]);
    git(&["add", "large.txt"]);
    git(&["commit", "-qm", "Baseline"]);

    let (baseline, manifest) = crate::native_effects::observe_manifest(root.clone())
        .await
        .unwrap();
    let manifest = manifest.unwrap();
    runtime.host.executor.publication(move |store| {
        cortex_core::lifecycle::TaskMachine::new(store).create("peer", "Independent work", "peer-owner")?;
        store.write(|db| {
            use cortex_core::lifecycle::{completion, reconciliation};
            db.execute("UPDATE runtime_tasks SET state='PLAN_READY' WHERE task_id='t'", [])?;
            completion::execution_baseline_tx(db, "t", &baseline)?;
            reconciliation::record_baseline_manifest_tx(db, "t", baseline.project_digest.as_deref().unwrap(), &manifest)?;
            db.execute("UPDATE runtime_tasks SET state='REVIEWING',review_cycle=1 WHERE task_id='t'", [])?;
            db.execute("UPDATE runtime_nodes SET status='completed',assignment_ref='old-work',result_json='{}' WHERE node_id='next'", [])?;
            cortex_core::lifecycle::event_tx(db, "t", "NATIVE_PROJECT_WRITTEN", json!({"path":"large.txt"}))?;
            db.execute("INSERT INTO runtime_nodes VALUES ('t',1,'_review_1','worker-code-reviewer','Review','[\"next\"]','[\"**\"]','review','pending',NULL,NULL)", [])?;
            Ok(())
        })
    }).unwrap().await.unwrap().unwrap();

    let mut previous = base.clone();
    previous[50] = "Previous edit\n".into();
    std::fs::write(&path, previous.concat()).unwrap();
    let mut current = base;
    current[100] = "Current revision\n".into();
    let current = current.concat();
    let expected_hash = crate::native_project::digest(current.as_bytes());
    let (prepared, at_barrier) = tokio::sync::oneshot::channel();
    let (proceed, release_barrier) = tokio::sync::oneshot::channel();
    *runtime.host.review_packet_barrier.lock().unwrap() = Some((prepared, release_barrier));
    let advancing = {
        let runtime = runtime.clone();
        tokio::spawn(async move { runtime.host.advance(task, owner).await })
    };
    tokio::time::timeout(Duration::from_secs(10), at_barrier)
        .await
        .unwrap()
        .unwrap();

    // Wait for the durable peer receipt while the review still owns the
    // checkout reservation and has unfinished physical preparation.
    tokio::time::timeout(Duration::from_secs(3), runtime.host.executor.write(|db| {
        cortex_core::lifecycle::event_tx(db, "peer", "PEER_PREPARATION_TEST", json!({}))?;
        let published: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM runtime_events WHERE task_id='t' AND type='REVIEW_PACKET')",
            [], |row| row.get(0),
        )?;
        assert!(!published);
        Ok(())
    }).unwrap()).await.unwrap().unwrap().unwrap();
    let peer_store = super::key(&root).unwrap();
    tokio::time::timeout(
        Duration::from_secs(3),
        tokio::task::spawn_blocking(move || {
            let store = cortex_core::Store::open(
                peer_store,
                cortex_core::store::OpenMode::RuntimeValidate,
            )?;
            store.write(|db| {
                cortex_core::lifecycle::event_tx(
                    db,
                    "peer",
                    "PEER_PREPARATION_TEST",
                    json!({"independent_connection":true}),
                )?;
                Ok(())
            })
        }),
    )
    .await
    .unwrap()
    .unwrap()
    .unwrap();
    std::fs::write(&path, current.as_bytes()).unwrap();
    proceed.send(()).unwrap();

    let dispatch = tokio::time::timeout(Duration::from_secs(10), advancing)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let file = &dispatch["assignments"][0]["review_packet"]["changed_files"]["files"][0];
    assert_eq!(file["path"], "large.txt");
    assert_eq!(file["current_sha256"], expected_hash);
    assert_eq!(file["review_lines"], json!([[98, 104]]));
    runtime.host.executor.read(move |db| {
        let packets = db.prepare("SELECT payload_json FROM runtime_events WHERE task_id='t' AND type='REVIEW_PACKET'")?
            .query_map([], |row| row.get::<_, String>(0))?.collect::<Result<Vec<_>, _>>()?;
        assert_eq!(packets.len(), 1);
        let packet: Value = serde_json::from_str(&packets[0])?;
        assert_eq!(packet["packet"]["changed_files"]["files"][0]["current_sha256"], expected_hash);
        Ok(())
    }).unwrap().await.unwrap().unwrap();
    runtime.shutdown().await;
    drop(runtime);
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn native_obstacle_review_retry_gets_a_fresh_binding_on_the_same_node() {
    use crate::native_owner_actions::{act, list, Act};
    let (runtime, owner, task, root) = fixture().await;
    assert!(std::process::Command::new("/usr/bin/git")
        .args(["init", "-q"])
        .current_dir(&root)
        .status()
        .unwrap()
        .success());
    runtime.host.executor.write(|db| {
        db.execute("UPDATE runtime_tasks SET state='REVIEWING',review_cycle=1 WHERE task_id='t'", [])?;
        db.execute("UPDATE runtime_nodes SET status='completed',assignment_ref='old-work',result_json='{}' WHERE node_id='next'", [])?;
        cortex_core::lifecycle::event_tx(db, "t", "NATIVE_PROJECT_WRITTEN", json!({"path":"src/main.rs"}))?;
        let result = json!({"verdict":"INCOMPLETE","findings":[],"report_ref":"r_aaaaaaaaaaaa",
            "not_covered":[{"item":"registry evidence","blocker":"missing_access",
                "reason":"HTTP 403 from https://registry.npmjs.org/"}]});
        db.execute("INSERT INTO runtime_nodes VALUES ('t',1,'_review_1','worker-code-reviewer','Review','[\"next\"]','[\"**\"]','review','completed','old-review',?)",
            [result.to_string()])?;
        Ok(())
    }).unwrap().await.unwrap().unwrap();
    let waiting = runtime
        .host
        .advance(task.clone(), owner.clone())
        .await
        .unwrap();
    assert_eq!(waiting["obstacleWait"], true);
    assert_eq!(waiting["state"], "REVIEWING");
    runtime.host.executor.publication(|store| {
        let peer = cortex_core::lifecycle::TaskMachine::new(store).create("peer", "Other work", "peer-owner")?;
        store.write(|db| {
            db.execute("UPDATE runtime_tasks SET state='EXECUTING',revision=1 WHERE task_id='peer'", [])?;
            db.execute("INSERT INTO runtime_nodes VALUES ('peer',1,'write','worker-backend-dev','Write','[]','[\"src\"]','execution','pending',NULL,NULL)", [])?;
            let claimed = cortex_core::scheduler::claim_ready_tx(
                db, "peer", &peer, "fixture", &cortex_core::scheduler::policy::NativePolicy::default(),
            )?;
            assert_eq!(claimed.len(), 1, "a parked review must not retain the checkout");
            Ok(())
        })
    }).unwrap().await.unwrap().unwrap();
    let place = owner_cards(&runtime);
    let cards = list(std::slice::from_ref(&place)).await;
    let card = cards["actions"][0]["actionId"].as_str().unwrap();
    act(&place, card, Act::Dismiss).await.unwrap();
    let blocked = runtime
        .host
        .advance(task.clone(), owner.clone())
        .await
        .unwrap();
    assert_eq!(
        blocked["writeConflict"], true,
        "owner resolution does not bypass the writer"
    );
    assert_eq!(blocked["assignments"], json!([]));
    runtime
        .host
        .executor
        .write(|db| {
            db.execute(
                "UPDATE runtime_nodes SET status='completed' WHERE task_id='peer'",
                [],
            )?;
            Ok(())
        })
        .unwrap()
        .await
        .unwrap()
        .unwrap();
    let retry = runtime.host.advance(task, owner).await.unwrap();
    assert_eq!(retry["state"], "REVIEWING");
    assert_eq!(retry["revision"], 1);
    let item = &retry["assignments"][0];
    assert_eq!(item["node"], "_review_1");
    assert_eq!(item["stage"], "review");
    assert_eq!(item["role"], "worker-code-reviewer");
    assert_ne!(item["assignment_ref"], "old-review");
    assert!(item["review_packet"].is_object());
    let fresh = item["assignment_ref"].as_str().unwrap().to_owned();
    runtime
        .host
        .executor
        .read(move |db| {
            let events: Vec<(String, String)> = db
                .prepare(
                    "SELECT type,json_extract(payload_json,'$.assignment_ref') FROM runtime_events
             WHERE task_id='t' AND type IN ('REVIEW_STARTED','REVIEW_PACKET') ORDER BY id",
                )?
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<Result<_, _>>()?;
            assert_eq!(
                events,
                [
                    ("REVIEW_PACKET".into(), fresh.clone()),
                    ("REVIEW_STARTED".into(), fresh)
                ]
            );
            Ok(())
        })
        .unwrap()
        .await
        .unwrap()
        .unwrap();
    drop(place);
    runtime.shutdown().await;
    drop(runtime);
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn native_obstacle_recheck_observes_a_real_loopback_listener_down_then_up() {
    use cortex_core::lifecycle::obstacles;
    let (runtime, _, task, root) = fixture().await;
    let reserved = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = reserved.local_addr().unwrap();
    drop(reserved);
    let due = runtime
        .host
        .executor
        .write(|db| {
            let found = obstacles::classify(&obstacles::Signals {
                blocker_kind: Some("tool_unavailable".into()),
                blocker_detail: Some(
                    "Failed to connect to api.github.com port 443: Connection refused".into(),
                ),
                ..Default::default()
            });
            assert_eq!(found.class, obstacles::EXTERNAL_OUTAGE);
            obstacles::open_obstacle_tx(db, "t", &found, Some("next"), 1)?;
            Ok(obstacles::open_waits(db, "t")?[0]["next_check_at"]
                .as_i64()
                .unwrap())
        })
        .unwrap()
        .await
        .unwrap()
        .unwrap();
    let probe = |wait: Value| async move {
        probe_external_with_tcp(
            &wait,
            |host| {
                assert_eq!(host, "api.github.com");
                std::future::ready(Ok(["1.1.1.1:443".parse::<std::net::SocketAddr>().unwrap()]))
            },
            |pinned| async move {
                assert_eq!(
                    pinned,
                    "1.1.1.1:443".parse::<std::net::SocketAddr>().unwrap()
                );
                // Replace only the fixture's socket dial. Runtime address validation
                // still runs; production never permits a loopback destination.
                tokio::net::TcpStream::connect(address).await.map(drop)
            },
        )
        .await
    };
    runtime
        .recheck_obstacles_at(&task, due, probe)
        .await
        .unwrap();
    runtime
        .host
        .executor
        .read(move |db| {
            let waits = obstacles::open_waits(db, "t")?;
            assert_eq!(waits.len(), 1);
            assert_eq!(waits[0]["attempt"], 1);
            assert_eq!(waits[0]["next_check_at"], due + 120);
            Ok(())
        })
        .unwrap()
        .await
        .unwrap()
        .unwrap();
    let listener = tokio::net::TcpListener::bind(address).await.unwrap();
    runtime
        .recheck_obstacles_at(&task, due + 119, |_| async {
            panic!("the probe is not due yet");
        })
        .await
        .unwrap();
    runtime
        .recheck_obstacles_at(&task, due + 120, probe)
        .await
        .unwrap();
    let (_, peer) = tokio::time::timeout(std::time::Duration::from_secs(2), listener.accept())
        .await
        .unwrap()
        .unwrap();
    assert!(peer.ip().is_loopback());
    runtime
        .host
        .executor
        .read(|db| {
            assert!(obstacles::open_waits(db, "t")?.is_empty());
            let events = db
                .prepare(
                    "SELECT json_extract(payload_json,'$.ok') FROM runtime_events
            WHERE task_id='t' AND type='EXTERNAL_WAIT_RECHECKED' ORDER BY id",
                )?
                .query_map([], |r| r.get::<_, bool>(0))?
                .collect::<Result<Vec<_>, _>>()?;
            assert_eq!(events, [false, true]);
            Ok(())
        })
        .unwrap()
        .await
        .unwrap()
        .unwrap();
    drop(listener);
    runtime.shutdown().await;
    drop(runtime);
    std::fs::remove_dir_all(root).unwrap();
}

const CAPACITY_PEER_DEADLINE: std::time::Duration = std::time::Duration::from_secs(5);

struct CapacityPeer;
impl NativeRoutes for CapacityPeer {
    fn worker_route(
        &self,
        root: &Path,
        _: &str,
        node: &Value,
        _: &cortex_core::routing::Evidence,
        _: bool,
        _: Option<&str>,
    ) -> CoreResult<SessionRoute> {
        self.route(root, node["id"].as_str().unwrap())
    }

    fn route(&self, root: &Path, label: &str) -> CoreResult<SessionRoute> {
        use cortex_engine::environment::{EngineKind, LaunchSpec};
        let script = r#"
printf '%s\n' "$1" >> "$0/starts"
model=${2:-fixture-model}
mode=${3:-workspace-write}
if [ -f "$0/observe-owner-language" ] || { [ "$1" = orchestrator ] && [ -f "$0/owner-decision-fixture" ]; }; then mode=read-only; fi
if [ -f "$0/isolated-refill" ]; then
    case "$1" in next|other) mode=read-only ;; esac
fi
config=$(printf '[{"id":"model","type":"select","currentValue":"%s","options":[{"value":"%s","name":"Fixture"}]},{"id":"mode","type":"select","currentValue":"%s","options":[{"value":"%s","name":"Fixture Mode"}]}]' "$model" "$model" "$mode" "$mode")
while :; do
if [ -f "$0/block-prompt-read" ]; then
    IFS= read -r -n 64 line || break
    case "$line" in
        *'"method":"session/prompt"'*) exec /usr/bin/sleep 120 ;;
    esac
    if [ "${#line}" -eq 64 ]; then
        IFS= read -r tail || break
        line=$line$tail
    fi
else
    IFS= read -r line || break
fi
id=${line#*\"id\":}
id=${id%%,*}
id=${id%%\}*}
case "$line" in
    *'"method":"initialize"'*)
        printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":1,"agentCapabilities":{}}}\n' "$id" ;;
    *'"method":"session/new"'*)
        if [ -f "$0/hang-new-$1" ]; then
            continue
        fi
        if [ -f "$0/handshake-$1" ]; then
            IFS= read -r error < "$0/handshake-$1"
            printf '{"jsonrpc":"2.0","id":%s,"error":%s}\n' "$id" "$error"
            continue
        fi
        printf '{"jsonrpc":"2.0","id":%s,"result":{"sessionId":"worker","configOptions":%s}}\n' "$id" "$config" ;;
    *'"method":"session/set_config_option"'*)
        printf '{"jsonrpc":"2.0","id":%s,"result":{"configOptions":%s}}\n' "$id" "$config" ;;
    *'"method":"session/cancel"'*)
        if [ -n "${held_prompt:-}" ]; then
            printf '{"jsonrpc":"2.0","id":%s,"result":{"stopReason":"cancelled"}}\n' "$held_prompt"
            held_prompt=
        fi ;;
    *'"method":"session/prompt"'*)
        if [ "$1" = orchestrator ] && [ -f "$0/owner-decision-fixture" ]; then
            language=$(/usr/bin/cat "$0/owner-decision-fixture")
            case "$line" in
                *"Owner-selected response language: $language."*'owner_decisions_so_far'*'Blocked execution node (runtime data)'*'assignment_brief'*'verify-api'*'--strict'*'r_0a1b2c3d4e5f'*'Retain the old API?'*) : ;;
                *) exit 22 ;;
            esac
            printf 'received\n' >> "$0/decision-prompts"
        fi
        if [ -f "$0/observe-guidance-load" ]; then
            case "$line" in
                *'Coordinator guidance, oldest first'*)
                    : > "$0/guided-$1" ;;
                *'\n\nShort"'*)
                    : > "$0/answered-$1" ;;
                *'Your turn ended, but this assignment has no recorded result yet.'*)
                    : ;;
                *)
                    : > "$0/entered-$1"
                    if [ "$1" = next ] && [ ! -f "$0/observe-open-question" ]; then
                        held_prompt=$id
                        continue
                    fi
                    while [ ! -f "$0/release-$1" ]; do /usr/bin/sleep .02; done ;;
            esac
            printf '{"jsonrpc":"2.0","id":%s,"result":{"stopReason":"end_turn"}}\n' "$id"
            continue
        fi
        if [ -f "$0/observe-owner-language" ]; then
            instructions=$(printf '%s\n' "$CODEX_CONFIG" | /usr/bin/sed -n 's/.*"model_instructions_file":"\([^"]*\)".*/\1/p')
            directive=missing
            reminder=no
            case "$line" in
                *'Owner-selected response language: ru. Use Russian'*) directive=ru ;;
                *'Owner-selected response language: en. Use English'*) directive=en ;;
            esac
            if /usr/bin/grep -Fq 'Owner-selected response language:' "$instructions"; then directive=stale; fi
            if /usr/bin/grep -Fq 'After submitting a plan or reading English tool output, do not recap the plan to' "$instructions"; then reminder=yes; fi
            case "$line" in
                *'Live steering snapshot'*'steering fixture'*) kind=steering ;;
                *'Recorded owner answer: Не меняйте --exact'*) kind=answer ;;
                *'Continue from the retained-state capsule'*) kind=reconciliation ;;
                *'Initial language fixture'*) kind=initial ;;
                *) kind=unexpected ;;
            esac
            printf '%s %s %s %s\n' "$kind" "$$" "$directive" "$reminder" >> "$0/owner-language"
        fi
        if [ -f "$0/isolated-refill" ]; then
            case "$1" in
                next) printf 'from A\n' > source.txt || exit 23 ;;
                second) /usr/bin/cat source.txt > "$0/seen-by-C" || exit 24 ;;
            esac
        fi
        : > "$0/entered-$1"
        if [ -f "$0/defer-refusal-$1" ]; then
            while [ ! -f "$0/release-$1" ]; do /usr/bin/sleep .02; done
        fi
        if [ -f "$0/interrupt-$1" ]; then
            exit 0
        fi
        if [ -f "$0/prompt-updates" ]; then
            printf '%s\n' "$id" >> "$0/prompt-count"
            if [ -f "$0/defer-updates" ] && [ -z "${skipped_updates:-}" ]; then
                skipped_updates=yes
            elif [ ! -f "$0/updates-sent" ]; then
                : > "$0/updates-sent"
                /usr/bin/cat "$0/prompt-updates"
            fi
        fi
        if [ -f "$0/prompt-stop-reason" ]; then
            reason=$(/usr/bin/cat "$0/prompt-stop-reason")
            if [ "$reason" = private-invalid-stop-reason ]; then
                printf 'fixture partial work\n' > "$0/src/partial.txt"
            fi
            printf '{"jsonrpc":"2.0","id":%s,"result":{"stopReason":"%s"}}\n' "$id" "$reason"
            continue
        fi
        if [ -f "$0/refuse-$1" ]; then
            printf 'received\n' >> "$0/refused-prompts-$1"
            IFS= read -r error < "$0/refuse-$1"
            if [ -f "$0/notice-$1" ]; then
                printf '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"worker","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"untrusted provider prose\\n\\n"}}}}\n'
            fi
            if [ -f "$0/partial-$1" ]; then
                printf '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"worker","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"Partial work"}}}}\n'
            fi
            printf '{"jsonrpc":"2.0","id":%s,"error":%s}\n' "$id" "$error"
            continue
        fi
        while [ ! -f "$0/release-$1" ]; do /usr/bin/sleep .02; done
        printf '{"jsonrpc":"2.0","id":%s,"result":{"stopReason":"end_turn"}}\n' "$id" ;;
esac
done
"#;
        Ok(SessionRoute {
            launch: LaunchSpec {
                engine: EngineKind::Codex,
                executable: "/bin/sh".into(),
                args: vec![
                    "-c".into(),
                    script.into(),
                    root.display().to_string(),
                    label.into(),
                ],
                cwd: root.into(),
                native_home: root.into(),
                credential_directory: root.into(),
                base_environment: Default::default(),
                codex_launcher: None,
                confinement: None,
            },
            relay: "/bin/false".into(),
            broker_parent: root.join(if workspace_protocol::channel::current().is_dev() {
                ".cortex-dev"
            } else {
                ".cortex"
            }),
            connection: match label {
                "other" | "after-busy" => label,
                _ => "limited",
            }
            .into(),
            connection_limit: 1,
            model: "fixture-model".into(),
            parameters: Default::default(),
            instructions: "Local capacity fixture".into(),
            deadline: CAPACITY_PEER_DEADLINE,
        })
    }
}

async fn seed_capacity_nodes(runtime: &Runtime) {
    runtime.host.executor.write(|db| {
        for id in ["second", "third", "other"] {
            db.execute(
                "INSERT INTO runtime_nodes VALUES ('t',1,?,'worker-devops-engineer','Work','[]',?,'execution','pending',NULL,NULL)",
                (id, json!([id]).to_string()),
            )?;
        }
        Ok(())
    }).unwrap().await.unwrap().unwrap();
}

async fn capacity_claims(runtime: &Runtime, owner: &OwnerEpoch, task: &str) -> Vec<Value> {
    seed_capacity_nodes(runtime).await;
    let claims = runtime
        .host
        .refill_execution(task.into(), owner.clone(), 1)
        .await
        .unwrap();
    assert_eq!(
        claims
            .iter()
            .map(|c| c["node"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["next", "second", "third", "other"]
    );
    claims
}

async fn capacity_wait_count(runtime: &Runtime) -> (i64, bool) {
    runtime.host.executor.read(|db| {
        Ok((db.query_row("SELECT count(*) FROM runtime_events WHERE task_id='t' AND type='NATIVE_WORKER_CAPACITY_WAITING'", [], |row| row.get(0))?,
            cortex_core::projections::worker_capacity_wait(db, "t")?))
    }).unwrap().await.unwrap().unwrap()
}

struct CapacityBatch {
    order: Arc<WorkerLaunchOrder>,
    batch: watch::Sender<bool>,
    worker: watch::Sender<bool>,
}
impl CapacityBatch {
    fn new() -> Self {
        Self {
            order: Arc::default(),
            batch: watch::channel(false).0,
            worker: watch::channel(false).0,
        }
    }
    fn launch(
        &self,
        runtime: &Runtime,
        owner: &OwnerEpoch,
        claim: &Value,
    ) -> tokio::task::JoinHandle<CoreResult<crate::native_sessions::SessionDriver>> {
        self.launch_with_limit(runtime, owner, claim, 1)
    }

    fn launch_with_limit(
        &self,
        runtime: &Runtime,
        owner: &OwnerEpoch,
        claim: &Value,
        limit: u16,
    ) -> tokio::task::JoinHandle<CoreResult<crate::native_sessions::SessionDriver>> {
        let assignment: String = claim["assignment_ref"].as_str().unwrap().into();
        let ticket = self
            .order
            .push(assignment.clone(), runtime.host.capacity_changed.clone());
        let launch = WorkerLaunch::new(
            ticket,
            runtime.stop.subscribe(),
            self.batch.subscribe(),
            self.worker.subscribe(),
        );
        let mut route = CapacityPeer
            .route(&runtime.host.root, claim["node"].as_str().unwrap())
            .unwrap();
        route.connection_limit = limit;
        let host = runtime.host.clone();
        let owner = owner.clone();
        tokio::spawn(async move {
            host.dispatch_with_wait(
                "t".into(),
                owner,
                SessionRole::Worker { assignment },
                route,
                Some(launch),
            )
            .await
        })
    }
}

async fn launched(
    job: tokio::task::JoinHandle<CoreResult<crate::native_sessions::SessionDriver>>,
) -> crate::native_sessions::SessionDriver {
    tokio::time::timeout(std::time::Duration::from_secs(8), job)
        .await
        .unwrap()
        .unwrap()
        .unwrap()
}

#[tokio::test]
async fn worker_memory_wait_preserves_capacity_and_recovers_above_four() {
    use std::{sync::atomic::Ordering, time::Duration};

    let (runtime, owner, task, root) = fixture_with_routes(Arc::new(CapacityPeer)).await;
    seed_capacity_nodes(&runtime).await;
    runtime.host.executor.write(|db| {
        for node in ["fifth", "sixth"] {
            db.execute(
                "INSERT INTO runtime_nodes VALUES ('t',1,?,'worker-devops-engineer','Work','[]',?,'execution','pending',NULL,NULL)",
                (node, json!([node]).to_string()),
            )?;
        }
        Ok(())
    }).unwrap().await.unwrap().unwrap();
    let claims = runtime
        .host
        .refill_execution(task, owner.clone(), 1)
        .await
        .unwrap();
    assert_eq!(claims.len(), 6);

    let batch = CapacityBatch::new();
    let mut workers = Vec::new();
    for claim in &claims[..5] {
        workers.push(launched(batch.launch_with_limit(&runtime, &owner, claim, 6)).await);
    }
    let headroom = &runtime.host.fixture_worker_available_kib;
    headroom.store(0, Ordering::SeqCst);
    let queued = batch.launch_with_limit(&runtime, &owner, &claims[5], 6);
    let count = |event: &'static str| {
        runtime
            .host
            .executor
            .read(move |db| {
                Ok((
                    db.query_row(
                        "SELECT count(*) FROM capacity_reservations
                 WHERE task_id='t' AND kind='worker' AND state='reserved'",
                        [],
                        |row| row.get::<_, i64>(0),
                    )?,
                    db.query_row(
                        "SELECT count(*) FROM runtime_events WHERE task_id='t' AND type=?",
                        [event],
                        |row| row.get::<_, i64>(0),
                    )?,
                ))
            })
            .unwrap()
    };
    tokio::time::timeout(Duration::from_secs(8), async {
        while count("NATIVE_RESOURCE_WAITING").await.unwrap().unwrap() != (5, 1) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    assert!(!queued.is_finished());
    assert_eq!(
        std::fs::read_to_string(root.join("starts"))
            .unwrap()
            .lines()
            .count(),
        5
    );

    headroom.store(u64::MAX, Ordering::SeqCst);
    workers.push(launched(queued).await);
    assert_eq!(
        count("NATIVE_RESOURCE_WAIT_ENDED").await.unwrap().unwrap(),
        (6, 1)
    );

    for worker in workers {
        worker.shutdown().await.unwrap();
    }
    runtime.shutdown().await;
    drop(runtime);
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn shutdown_fences_a_command_wait_claim_already_queued_at_the_writer() {
    use cortex_core::{channels::Identity, lifecycle::waits};
    use std::{task::Poll, time::Duration};

    let (runtime, owner, task, root) = fixture_with_routes(Arc::new(CapacityPeer)).await;
    let claims = capacity_claims(&runtime, &owner, &task).await;
    let batch = CapacityBatch::new();
    let driver = launched(batch.launch(&runtime, &owner, &claims[0])).await;
    let channel = driver.channel_id().to_owned();
    let assignment = claims[0]["assignment_ref"].as_str().unwrap().to_owned();
    let ex = &runtime.host.executor;
    let (identity, channel, session) = ex
        .read(move |db| {
            let (attempt, session): (String, String) = db.query_row(
            "SELECT attempt_id,engine_session_ref FROM delegation_provisioning WHERE channel_id=?",
            [&channel], |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
            let identity = Identity {
                task,
                attempt,
                principal: "fixture".into(),
                epoch: owner.epoch,
                role: "worker".into(),
                profile: Some("worker-devops-engineer".into()),
                stage: Some("execution".into()),
                read_only: false,
                assignment: Some(assignment),
                session: Some(session.clone()),
            };
            Ok((identity, channel, session))
        })
        .unwrap()
        .await
        .unwrap()
        .unwrap();
    let ready = |reference: &'static str| {
        let (identity, channel, session) = (identity.clone(), channel.clone(), session.clone());
        ex.write(move |db| {
            db.execute(
                "INSERT INTO runtime_requests VALUES (?,?,?,'command_run','fixture',?)",
                (
                    &identity.task,
                    reference,
                    &channel,
                    json!({"tool_call_ref":reference,"complete":false,"settled":false}).to_string(),
                ),
            )?;
            assert_eq!(
                waits::request_command_tx(
                    db,
                    &identity,
                    &channel,
                    &session,
                    reference,
                    &format!("wait-{reference}"),
                )?["state"],
                "waiting"
            );
            db.execute(
                "UPDATE runtime_requests SET result_json=? WHERE task_id=? AND request_key=?",
                (
                    json!({"tool_call_ref":reference,"complete":true,"settled":true,"exit_code":0})
                        .to_string(),
                    &identity.task,
                    reference,
                ),
            )?;
            let mut wait =
                waits::current_tx(db, &identity.task, identity.assignment.as_deref().unwrap())?
                    .unwrap();
            waits::refresh_command_tx(db, &mut wait, false)?;
            assert_eq!(wait["status"], "ready");
            Ok(())
        })
        .unwrap()
    };

    ready("before-stop").await.unwrap().unwrap();
    std::fs::write(root.join("release-next"), "").unwrap();
    assert!(driver
        .deliver_wait_with_shutdown(Some(runtime.stop.subscribe()))
        .await
        .unwrap()
        .is_some());

    ready("after-stop").await.unwrap().unwrap();
    let (entered, queued) = tokio::sync::oneshot::channel();
    let (release, blocked) = std::sync::mpsc::channel();
    // Use a non-grouped writer job so this claim cannot execute until released.
    let blocker = ex
        .publication(move |_| {
            entered.send(()).unwrap();
            blocked.recv_timeout(Duration::from_secs(5)).unwrap();
            Ok(())
        })
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), queued)
        .await
        .unwrap()
        .unwrap();
    {
        let delivery = driver.deliver_wait_with_shutdown(Some(runtime.stop.subscribe()));
        tokio::pin!(delivery);
        // Precisely one poll submits the writer job, then waits for its result.
        assert!(matches!(futures::poll!(delivery.as_mut()), Poll::Pending));
        runtime.shutdown().await;
        release.send(()).unwrap();
        blocker.await.unwrap().unwrap();
        assert!(delivery.await.unwrap().is_none());
    }
    ex.read(|db| {
        let saved = waits::projection_tx(db, "t")?;
        let first = saved
            .iter()
            .find(|w| w["tool_call_ref"] == "before-stop")
            .unwrap();
        let second = saved
            .iter()
            .find(|w| w["tool_call_ref"] == "after-stop")
            .unwrap();
        assert_eq!(first["status"], "resumed");
        assert_eq!(second["status"], "ready");
        assert!(second["delivery_id"].is_null());
        Ok(())
    })
    .unwrap()
    .await
    .unwrap()
    .unwrap();
    driver.shutdown().await.unwrap();
    drop(runtime);
    std::fs::remove_dir_all(root).unwrap();
}

/// How long a fixture waits for a shell peer to start, reach its prompt, settle a turn or
/// record a wait. These are hang guards, not deadlines under test: provider holds expire
/// by `expire_for_test` and peers by explicit release files. Hundreds of refill tests run in
/// parallel and each spawns real processes, so on a loaded host one peer's spawn, handshake
/// and turn took longer than the former 5–8 s guards without any scheduling fault.
const FIXTURE_PROGRESS_BOUND: std::time::Duration = std::time::Duration::from_secs(30);

async fn observe_waits(runtime: &Runtime, count: i64) {
    tokio::time::timeout(FIXTURE_PROGRESS_BOUND, async {
        loop {
            if capacity_wait_count(runtime).await == (count, true) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("did not observe {count} local capacity waits"));
}

fn starts(root: &Path) -> Vec<String> {
    std::fs::read_to_string(root.join("starts"))
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect()
}

fn provider_error(root: &Path, file: &str, code: i64, data: Value) {
    std::fs::write(
        root.join(file),
        format!(
            "{}\n",
            json!({
                "code":code,"message":"untrusted provider prose","data":data,
            })
        ),
    )
    .unwrap();
}

fn provider_turn(
    runtime: &Arc<Runtime>,
    owner: &OwnerEpoch,
    claim: &Value,
    batch: &CapacityBatch,
    alternate_model: bool,
) -> tokio::task::JoinHandle<CoreResult<()>> {
    let assignment: String = claim["assignment_ref"].as_str().unwrap().into();
    let label = claim["node"].as_str().unwrap();
    let ticket = batch
        .order
        .push(assignment.clone(), runtime.host.capacity_changed.clone());
    let mut route = CapacityPeer.route(&runtime.host.root, label).unwrap();
    if alternate_model {
        route.connection = "limited".into();
        route.model = "fixture-alt".into();
        route.launch.args.push("fixture-alt".into());
    }
    let runtime = runtime.clone();
    let owner = owner.clone();
    let cancelled = batch.batch.subscribe();
    let prompt = claim.to_string();
    tokio::spawn(async move {
        runtime
            .turn_once(
                "t",
                &owner,
                SessionRole::Worker { assignment },
                route,
                &prompt,
                cancelled,
                Some(ticket),
            )
            .await
    })
}

async fn provider_wait_facts(runtime: &Runtime) -> (i64, Option<&'static str>) {
    runtime.host.executor.read(|db| {
        Ok((db.query_row(
            "SELECT count(*) FROM runtime_events WHERE task_id='t' AND type='NATIVE_PROVIDER_ROUTE_WAITING'",
            [], |row| row.get(0),
        )?, cortex_core::projections::provider_route_wait(db, "t")?))
    }).unwrap().await.unwrap().unwrap()
}

async fn observe_provider_wait(runtime: &Runtime, count: i64, reason: &'static str) {
    tokio::time::timeout(FIXTURE_PROGRESS_BOUND, async {
        loop {
            if provider_wait_facts(runtime).await == (count, Some(reason)) {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
}

async fn entered(root: &Path, label: &str) {
    // The refill suite runs hundreds of tests in parallel; under the full
    // source gate a worker can be queued behind compilation/test-system load
    // without indicating a scheduling or checkout failure.
    tokio::time::timeout(FIXTURE_PROGRESS_BOUND, async {
        while !root.join(format!("entered-{label}")).exists() {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        let starts = std::fs::read_to_string(root.join("starts")).unwrap_or_default();
        let entries = std::fs::read_dir(root)
            .into_iter()
            .flatten()
            .filter_map(Result::ok)
            .filter_map(|entry| entry.file_name().into_string().ok())
            .collect::<Vec<_>>();
        panic!("worker {label} did not reach its prompt; starts={starts:?}; entries={entries:?}")
    });
}

async fn end_provider_turn(job: tokio::task::JoinHandle<CoreResult<()>>) -> CoreResult<()> {
    tokio::time::timeout(FIXTURE_PROGRESS_BOUND, job)
        .await
        .unwrap()
        .unwrap()
}

// A stored task route that is no longer allowed never stops the task: it runs
// on the default coordinator and a single quiet fallback event is recorded.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stored_route_with_removed_model_falls_back_to_default_coordinator() {
    let (runtime, _owner, task, root) = fixture_with_routes(Arc::new(CapacityPeer)).await;
    runtime
        .host
        .executor
        .write(|db| {
            cortex_core::lifecycle::event_tx(db, "t", "NATIVE_TASK_SETTINGS",
                json!({"settings":{"model":"xr_removed","effort":"high","mode":"auto","language":"en"}}))?;
            Ok(())
        })
        .unwrap().await.unwrap().unwrap();
    for _ in 0..2 {
        let route = runtime.coordinator_route(&task, None).await.unwrap();
        assert_eq!(route.model, "fixture-model");
    }
    let fallbacks: i64 = runtime.host.executor
        .read(|db| Ok(db.query_row(
            "SELECT count(*) FROM runtime_events WHERE task_id='t' AND type='NATIVE_ROUTE_FALLBACK'", [], |r| r.get(0))?))
        .unwrap().await.unwrap().unwrap();
    assert_eq!(fallbacks, 1);
    let (route, _) = start_coordinator(
        &CapacityPeer,
        &root,
        Some(&json!({"model":"xr_removed","effort":"high"})),
    )
    .unwrap();
    assert_eq!(route.model, "fixture-model");
}

// The fixture drives the real coordinator session path and inspects what the
// fake Codex peer receives on each prompt. Seed checkpoints in the disposable
// store so no project command or worker namespace is required.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn coordinator_owner_language_survives_answer_reconciliation_and_steering() {
    use cortex_core::lifecycle::{event_tx, skill_proposals, waits};

    let (runtime, owner, task, root) = fixture_with_routes(Arc::new(CapacityPeer)).await;
    let executor = &runtime.host.executor;
    executor
        .write(|db| {
            db.execute(
                "UPDATE runtime_tasks SET state='PLANNING' WHERE task_id='t'",
                [],
            )?;
            event_tx(
                db,
                "t",
                "NATIVE_TASK_SETTINGS",
                json!({"settings":{"language":"ru"}}),
            )?;
            Ok(())
        })
        .unwrap()
        .await
        .unwrap()
        .unwrap();
    std::fs::write(root.join("observe-owner-language"), "").unwrap();

    let (_cancel, cancelled) = watch::channel(false);
    let initial = {
        let (runtime, task, owner, cancelled) = (
            runtime.clone(),
            task.clone(),
            owner.clone(),
            cancelled.clone(),
        );
        let route = runtime.coordinator_route(&task, None).await.unwrap();
        tokio::spawn(async move {
            runtime
                .turn_once(
                    &task,
                    &owner,
                    SessionRole::Coordinator,
                    route,
                    "Initial language fixture",
                    cancelled,
                    None,
                )
                .await
        })
    };
    entered(&root, "orchestrator").await;

    let fixture_root = root.clone();
    executor
        .write(move |db| {
            let channel: String = db.query_row(
                "SELECT channel_id FROM delegation_provisioning WHERE task_id='t' AND status='ready'",
                [],
                |r| r.get(0),
            )?;
            let receipt = skill_proposals::request(db, &fixture_root, "t", &channel, "format",
                &json!({"question":"Какой формат?","options":["Long","Short"],"recommended":1}))?;
            // A live setting change takes effect on the next prompt even though
            // the same child process and the original-language answer are retained.
            event_tx(db, "t", "NATIVE_TASK_SETTINGS", json!({"settings":{"language":"en"}}))?;
            waits::answer_tx(db, "t", receipt["question_id"].as_str().unwrap(), "Не меняйте --exact", "text", None)?;
            Ok(())
        })
        .unwrap()
        .await
        .unwrap()
        .unwrap();
    std::fs::write(root.join("release-orchestrator"), "").unwrap();
    end_provider_turn(initial).await.unwrap();
    assert_eq!(starts(&root), ["orchestrator"]);

    executor
        .write(|db| {
            db.execute(
                "UPDATE runtime_tasks SET state='RECONCILING' WHERE task_id='t'",
                [],
            )?;
            Ok(())
        })
        .unwrap()
        .await
        .unwrap()
        .unwrap();
    let route = runtime.coordinator_route(&task, None).await.unwrap();
    runtime
        .turn_once(
            &task,
            &owner,
            SessionRole::Coordinator,
            route,
            "Continue from the retained-state capsule.",
            cancelled.clone(),
            None,
        )
        .await
        .unwrap();

    executor
        .write(|db| {
            let plan = json!({"tasks":[{"id":"next","role":"worker-devops-engineer",
                "dependencies":[]}],"verification":[]});
            db.execute(
                "UPDATE runtime_tasks SET state='EXECUTING',plan_json=? WHERE task_id='t'",
                [plan.to_string()],
            )?;
            event_tx(
                db,
                "t",
                "NATIVE_TASK_SETTINGS",
                json!({"settings":{"language":"ru"}}),
            )?;
            event_tx(
                db,
                "t",
                "USER_STEERING",
                json!({"request":"steer","text":"steering fixture","delivery":"boundary"}),
            )?;
            Ok(())
        })
        .unwrap()
        .await
        .unwrap()
        .unwrap();
    let through = runtime
        .active_steering_watermark(&task, 1, 0)
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(
        runtime
            .steer_running(&task, &owner, cancelled, 0, through)
            .await
            .unwrap(),
        TurnOutcome::SteeringUnconfirmed
    ));

    assert_eq!(
        starts(&root),
        ["orchestrator", "orchestrator", "orchestrator"]
    );
    let observations = std::fs::read_to_string(root.join("owner-language")).unwrap();
    let rows: Vec<Vec<_>> = observations
        .lines()
        .map(|line| line.split_whitespace().collect())
        .collect();
    assert_eq!(rows.len(), 4, "{observations}");
    for (row, (kind, language)) in rows.iter().zip([
        ("initial", "ru"),
        ("answer", "en"),
        ("reconciliation", "en"),
        ("steering", "ru"),
    ]) {
        let [observed_kind, _, observed_language, "yes"] = row.as_slice() else {
            panic!("missing language directive or reminder: {observations}");
        };
        assert_eq!(
            (*observed_kind, *observed_language),
            (kind, language),
            "{observations}"
        );
    }
    assert_eq!(
        rows[0][1], rows[1][1],
        "answer must reuse the healthy coordinator process"
    );
    tokio::task::spawn_blocking(move || drop(runtime))
        .await
        .unwrap();
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn steering_guidance_reader_backpressure_preserves_running_prompt() {
    guidance_reader_backpressure(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn steering_guidance_reader_backpressure_preserves_question_wait() {
    guidance_reader_backpressure(true).await;
}

async fn guidance_reader_backpressure(question: bool) {
    use cortex_core::lifecycle::{event_tx, waits};
    use std::time::Duration;

    let (runtime, owner, task, root) = fixture_with_routes(Arc::new(CapacityPeer)).await;
    let executor = &runtime.host.executor;
    let claims = capacity_claims(&runtime, &owner, &task).await;
    std::fs::write(root.join("observe-guidance-load"), "").unwrap();
    if question {
        std::fs::write(root.join("observe-open-question"), "").unwrap();
    }
    let assignment = claims[0]["assignment_ref"].as_str().unwrap().to_owned();
    let sibling = CapacityBatch::new();
    let peer = launched(sibling.launch(&runtime, &owner, &claims[3])).await;
    let sibling_job = tokio::spawn(async move {
        let turn = peer.prompt("Hold sibling prompt").await;
        let settled = peer.shutdown().await;
        settled.unwrap();
        turn.unwrap().stop_reason
    });
    entered(&root, "other").await;

    let (_cancel, cancelled) = watch::channel(false);
    let mut job = {
        let (runtime, task, owner, assignment) = (
            runtime.clone(),
            task.clone(),
            owner.clone(),
            assignment.clone(),
        );
        let route = CapacityPeer.route(&root, "next").unwrap();
        tokio::spawn(async move {
            runtime
                .turn_once(
                    &task,
                    &owner,
                    SessionRole::Worker { assignment },
                    route,
                    "Hold target prompt",
                    cancelled,
                    None,
                )
                .await
        })
    };
    entered(&root, "next").await;
    tokio::time::timeout(
        Duration::from_secs(5),
        runtime.host.guidance_read_idle.notified(),
    )
    .await
    .expect("target's live prompt did not park its guidance observer");
    let target = executor.write(move |db| {
        let (channel, attempt): (String, String) = db.query_row(
            "SELECT channel_id,attempt_id FROM delegation_provisioning WHERE task_id='t' AND idempotency_key=?",
            [&assignment], |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        let question_id = if question {
            let form = waits::QuestionForm {
                question: "Which output?".into(), description: None, options: vec![json!("Short"), json!("Long")],
            };
            waits::request_tx_bound(db, "t", &channel, "guidance-load-question", &[form])?
                ["question_id"].as_str().map(str::to_owned)
        } else {
            None
        };
        Ok((attempt, question_id))
    }).unwrap().await.unwrap().unwrap();
    if question {
        assert!(target.1.is_some());
        std::fs::write(root.join("release-next"), "").unwrap();
        tokio::time::timeout(
            Duration::from_secs(5),
            runtime.host.guidance_question_wait.notified(),
        )
        .await
        .expect("target did not reach its assignment-local question wait");
        tokio::time::timeout(
            Duration::from_secs(5),
            runtime.host.guidance_read_idle.notified(),
        )
        .await
        .expect("target's open question did not park its guidance observer");
    }

    // Pin all four actual reader lanes, then fill each queue. Blocking
    // readers release on timeout even if an assertion aborts the test.
    let (entered, mut observed) = tokio::sync::mpsc::unbounded_channel();
    let gate = Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
    // The worker can enqueue a read between our submissions, so a
    // single rotation of submissions need not occupy four different lanes.
    for _ in 0..8 {
        let (gate, entered) = (gate.clone(), entered.clone());
        executor
            .read(move |_| {
                let _ = entered.send(());
                let (lock, wake) = &*gate;
                let _guard = wake
                    .wait_timeout_while(lock.lock().unwrap(), Duration::from_secs(8), |open| !*open)
                    .unwrap();
                Ok(())
            })
            .unwrap();
    }
    for _ in 0..4 {
        tokio::time::timeout(Duration::from_secs(5), observed.recv())
            .await
            .unwrap()
            .unwrap();
    }
    for _ in 0..528 {
        if let Err(error) = executor.read(|_| Ok(())) {
            assert_eq!(error.code(), "busy");
        }
    }
    for _ in 0..4 {
        assert_eq!(executor.read(|_| Ok(())).unwrap_err().code(), "busy");
    }
    let (attempt, question_id) = target;
    let guidance_id = executor.write(move |db| {
        event_tx(db, "t", "NATIVE_COORDINATOR_GUIDANCE_QUEUED",
            json!({"attempt":attempt,"text":"Use the short output","source_request":"steer-load"}))
    }).unwrap().await.unwrap().unwrap();
    runtime.host.guidance_changed.notify_waiters();
    tokio::time::timeout(
        Duration::from_secs(5),
        runtime.host.guidance_read_busy.notified(),
    )
    .await
    .expect("guidance observer did not hit the saturated reader queue");
    assert!(!job.is_finished());
    assert!(!sibling_job.is_finished());
    assert!(!root.join("guided-next").exists());
    *gate.0.lock().unwrap() = true;
    gate.1.notify_all();

    tokio::select! {
        biased;
        _ = async {
            while !root.join("guided-next").exists() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        } => {},
        result = &mut job => panic!("worker ended before guidance reached it: {result:?}"),
        _ = tokio::time::sleep(Duration::from_secs(5)) => {
            panic!("guidance did not resume on the original worker");
        },
    }
    if let Some(id) = question_id {
        executor
            .write(move |db| {
                let status: String = db.query_row(
                    "SELECT status FROM pending_questions WHERE id=?",
                    [&id],
                    |row| row.get(0),
                )?;
                assert_eq!(status, "open");
                waits::answer_tx(db, "t", &id, "Short", "text", None)?;
                Ok(())
            })
            .unwrap()
            .await
            .unwrap()
            .unwrap();
        runtime.wake.notify_waiters();
    }
    end_provider_turn(job).await.unwrap();
    assert_eq!(root.join("answered-next").exists(), question);
    assert!(!sibling_job.is_finished());
    std::fs::write(root.join("release-other"), "").unwrap();
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(5), sibling_job)
            .await
            .unwrap()
            .unwrap(),
        "end_turn"
    );
    assert_eq!(starts(&root), ["other", "next"]);
    executor.read(move |db| {
        let counts: (i64, i64, i64) = db.query_row(
            "SELECT (SELECT count(*) FROM runtime_events WHERE type='NATIVE_COORDINATOR_GUIDANCE_SETTLED'
                    AND json_extract(payload_json,'$.guidance_id')=? AND json_extract(payload_json,'$.outcome')='delivered'),
                    (SELECT count(*) FROM runtime_events WHERE type='ASSIGNMENT_RETRIED'),
                    (SELECT count(*) FROM capacity_reservations WHERE state='released')",
            [guidance_id], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?;
        assert_eq!(counts, (1, 0, 2));
        let resumed: i64 = db.query_row(
            "SELECT count(*) FROM runtime_events WHERE type='WORKER_WAIT_CHANGED'
                AND json_extract(payload_json,'$.status')='resumed'", [], |row| row.get(0),
        )?;
        assert_eq!(resumed, i64::from(question));
        Ok(())
    }).unwrap().await.unwrap().unwrap();
    tokio::task::spawn_blocking(move || drop(runtime))
        .await
        .unwrap();
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_native_auth_refusal_excludes_only_the_failed_connection_before_redispatch() {
    struct AuthRoutes;
    impl NativeRoutes for AuthRoutes {
        fn route(&self, root: &Path, label: &str) -> CoreResult<SessionRoute> {
            CapacityPeer.route(root, label)
        }

        fn worker_route(
            &self,
            root: &Path,
            _: &str,
            _: &Value,
            evidence: &cortex_core::routing::Evidence,
            _: bool,
            _: Option<&str>,
        ) -> CoreResult<SessionRoute> {
            if evidence.unavailable.iter().any(|r| {
                r["connection_id"] == "claude-account"
                    && r["reason"] == "engine_authentication_required"
                    && r["model"].is_null()
            }) {
                return CapacityPeer.route(root, "other");
            }
            let mut route = CapacityPeer.route(root, "next")?;
            route.connection = "claude-account".into();
            route.launch.engine = cortex_engine::environment::EngineKind::Claude;
            route
                .launch
                .args
                .extend([route.model.clone(), "default".into()]);
            Ok(route)
        }
    }
    for failure in ["handshake-next", "refuse-next"] {
        let (runtime, owner, task, root) = fixture_with_routes(Arc::new(AuthRoutes)).await;
        provider_error(&root, failure, -32000, Value::Null);
        std::fs::write(root.join("release-other"), "").unwrap();
        let batch = CapacityBatch::new();
        for label in ["next", "other"] {
            let step = runtime
                .host
                .advance(task.clone(), owner.clone())
                .await
                .unwrap();
            let result = step["assignments"].as_array().unwrap();
            assert_eq!(result.len(), 1, "{label}: {step}");
            let claim = &result[0];
            let ticket = batch.order.push(
                claim["assignment_ref"].as_str().unwrap().into(),
                runtime.host.capacity_changed.clone(),
            );
            runtime
                .run_assignment(&task, &owner, claim, batch.batch.subscribe(), ticket)
                .await
                .unwrap();
        }
        assert_eq!(starts(&root), ["next", "other"]);
        runtime.shutdown().await;
        drop(runtime);
        std::fs::remove_dir_all(root).unwrap();
    }
}

const RATE_WAIT: &str = "Waiting for the provider's rate limit to reset";
const QUOTA_WAIT: &str = "Waiting for the provider's usage quota to reset";

fn expire_provider_route(runtime: &Runtime) {
    runtime.host.route_holds.expire_for_test(&RouteKey(
        "codex-acp",
        "limited".into(),
        "fixture-model".into(),
    ));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn provider_hold_retries_handshake_and_first_prompt_on_same_route_without_blocking_sibling() {
    let (runtime, owner, task, root) = fixture().await;
    let claims = capacity_claims(&runtime, &owner, &task).await;
    let batch = CapacityBatch::new();
    provider_error(
        &root,
        "handshake-next",
        -32603,
        json!({"codexErrorInfo":"rateLimitExceeded","retryAfterSeconds":1800}),
    );
    let next = provider_turn(&runtime, &owner, &claims[0], &batch, false);
    observe_provider_wait(&runtime, 1, RATE_WAIT).await;
    assert_eq!(starts(&root), ["next"]);
    // A different model on the very same one-slot connection can use it.
    let other = provider_turn(&runtime, &owner, &claims[3], &batch, true);
    entered(&root, "other").await;
    assert_eq!(starts(&root), ["next", "other"]);
    std::fs::write(root.join("release-other"), "").unwrap();
    end_provider_turn(other).await.unwrap();

    // The first probe reaches prompt and is temporarily refused again.
    std::fs::remove_file(root.join("handshake-next")).unwrap();
    provider_error(
        &root,
        "refuse-next",
        -32603,
        json!({"codexErrorInfo":"usageLimitExceeded","retryAfterSeconds":1800,
            "message":"untrusted provider prose"}),
    );
    std::fs::write(root.join("notice-next"), "").unwrap();
    expire_provider_route(&runtime);
    observe_provider_wait(&runtime, 2, QUOTA_WAIT).await;
    assert_eq!(starts(&root), ["next", "other", "next"]);

    // An additional same-route assignment waits rather than launching.
    let second = provider_turn(&runtime, &owner, &claims[1], &batch, false);
    observe_provider_wait(&runtime, 3, QUOTA_WAIT).await;
    assert_eq!(starts(&root), ["next", "other", "next"]);
    std::fs::remove_file(root.join("refuse-next")).unwrap();
    for label in ["next", "second"] {
        std::fs::write(root.join(format!("release-{label}")), "").unwrap();
    }
    expire_provider_route(&runtime);
    end_provider_turn(next).await.unwrap();
    end_provider_turn(second).await.unwrap();
    assert_eq!(provider_wait_facts(&runtime).await, (3, None));
    assert_eq!(starts(&root), ["next", "other", "next", "next", "second"]);
    let retries = runtime.host.executor.read(|db| Ok(db.query_row(
        "SELECT count(*) FROM runtime_events WHERE task_id='t' AND type='NATIVE_PROVIDER_RETRY_CLAIMED'",
        [], |row| row.get::<_, i64>(0),
    )?)).unwrap().await.unwrap().unwrap();
    assert_eq!(retries, 2);
    tokio::task::spawn_blocking(move || drop(runtime))
        .await
        .unwrap();
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn provider_hold_extension_blocks_probe_waiting_for_local_slot() {
    let (runtime, owner, task, root) = fixture().await;
    let claims = capacity_claims(&runtime, &owner, &task).await;
    let batch = CapacityBatch::new();
    std::fs::write(root.join("defer-refusal-next"), "").unwrap();
    provider_error(
        &root,
        "refuse-next",
        -32603,
        json!({"codexErrorInfo":"usageLimitExceeded","retryAfterSeconds":1800}),
    );
    let running = provider_turn(&runtime, &owner, &claims[0], &batch, false);
    entered(&root, "next").await;

    // Seed an earlier refusal, then expire it without sleeping. The probe
    // takes ownership but cannot reserve the only slot on this connection.
    let mut earlier = RouteAttempt::new(
        runtime.host.route_holds.clone(),
        RouteKey("codex-acp", "limited".into(), "fixture-model".into()),
    );
    earlier.limited(
        cortex_engine::ProviderLimit {
            kind: cortex_engine::LimitKind::Rate,
            retry_after_seconds: Some(1800),
            resets_at_unix_seconds: None,
        },
        "earlier-refusal".into(),
    );
    expire_provider_route(&runtime);
    let probe = provider_turn(&runtime, &owner, &claims[1], &batch, false);
    observe_waits(&runtime, 1).await;
    assert_eq!(starts(&root), ["next"]);

    // The still-running request extends the hold before releasing its slot.
    // Both the probe and the refused worker's new claim must now wait.
    std::fs::write(root.join("release-next"), "").unwrap();
    observe_provider_wait(&runtime, 2, QUOTA_WAIT).await;
    assert_eq!(starts(&root), ["next"]);
    let other = provider_turn(&runtime, &owner, &claims[3], &batch, true);
    entered(&root, "other").await;
    assert_eq!(starts(&root), ["next", "other"]);
    std::fs::write(root.join("release-other"), "").unwrap();
    end_provider_turn(other).await.unwrap();

    std::fs::remove_file(root.join("refuse-next")).unwrap();
    std::fs::write(root.join("release-second"), "").unwrap();
    expire_provider_route(&runtime);
    end_provider_turn(probe).await.unwrap();
    end_provider_turn(running).await.unwrap();
    assert_eq!(starts(&root), ["next", "other", "second", "next"]);
    assert_eq!(provider_wait_facts(&runtime).await, (2, None));
    let assignment = claims[1]["assignment_ref"].as_str().unwrap().to_owned();
    let admitted = runtime
        .host
        .executor
        .read(move |db| {
            Ok(db.query_row(
                "SELECT count(*) FROM runtime_events WHERE task_id='t'
             AND type='NATIVE_WORKER_CAPACITY_WAIT_ENDED'
             AND json_extract(payload_json,'$.assignment_ref')=?
             AND json_extract(payload_json,'$.outcome')='admitted'",
                [assignment],
                |row| row.get::<_, i64>(0),
            )?)
        })
        .unwrap()
        .await
        .unwrap()
        .unwrap();
    assert_eq!(admitted, 1);
    assert!(!capacity_wait_count(&runtime).await.1);
    tokio::task::spawn_blocking(move || drop(runtime))
        .await
        .unwrap();
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn provider_hold_cancellation_and_durable_pause_prevent_retry_after_expiry() {
    for pause in [false, true] {
        let (runtime, owner, task, root) = fixture().await;
        let claims = capacity_claims(&runtime, &owner, &task).await;
        let batch = CapacityBatch::new();
        provider_error(
            &root,
            "refuse-next",
            -32603,
            json!({"codexErrorInfo":"rateLimitExceeded","retryAfterSeconds":1800}),
        );
        let next = provider_turn(&runtime, &owner, &claims[0], &batch, false);
        observe_provider_wait(&runtime, 1, RATE_WAIT).await;
        if pause {
            runtime
                .host
                .executor
                .write(|db| {
                    db.execute(
                        "UPDATE runtime_tasks SET state='PAUSED' WHERE task_id='t'",
                        [],
                    )?;
                    Ok(())
                })
                .unwrap()
                .await
                .unwrap()
                .unwrap();
        } else {
            batch.batch.send_replace(true);
        }
        expire_provider_route(&runtime);
        end_provider_turn(next).await.unwrap();
        assert_eq!(provider_wait_facts(&runtime).await, (1, None));
        assert_eq!(starts(&root), ["next"]);
        tokio::task::spawn_blocking(move || drop(runtime))
            .await
            .unwrap();
        std::fs::remove_dir_all(root).unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn coordinator_auth_refusal_dispatches_one_healthy_account_before_work() {
    struct CoordinatorAccounts;
    impl NativeRoutes for CoordinatorAccounts {
        fn route(&self, root: &Path, label: &str) -> CoreResult<SessionRoute> {
            let mut route = CapacityPeer.route(root, label)?;
            let mode = if label == "other" {
                "read-only"
            } else {
                route.launch.engine = cortex_engine::environment::EngineKind::Claude;
                "default"
            };
            route.launch.args.extend([route.model.clone(), mode.into()]);
            Ok(route)
        }
        fn alternate_coordinator_pin(
            &self,
            _: &Path,
            _: &SessionRoute,
        ) -> CoreResult<Option<Value>> {
            Ok(Some(json!({"route_id":"other"})))
        }
        fn pinned_route(
            &self,
            root: &Path,
            pin: &Value,
            _: Option<&str>,
        ) -> CoreResult<SessionRoute> {
            self.route(root, pin["route_id"].as_str().unwrap())
        }
    }
    for phase in ["handshake-coordinator", "refuse-coordinator"] {
        let (runtime, owner, task, root) = fixture_with_routes(Arc::new(CoordinatorAccounts)).await;
        runtime
            .host
            .executor
            .write(|db| {
                db.execute(
                    "UPDATE runtime_tasks SET state='PLANNING' WHERE task_id='t'",
                    [],
                )?;
                Ok(())
            })
            .unwrap()
            .await
            .unwrap()
            .unwrap();
        provider_error(&root, phase, -32000, Value::Null);
        std::fs::write(root.join("release-other"), "").unwrap();
        let (_cancel, cancelled) = watch::channel(false);
        let route = CoordinatorAccounts.route(&root, "coordinator").unwrap();
        let result = runtime
            .turn_once(
                &task,
                &owner,
                SessionRole::Coordinator,
                route,
                "Plan the work",
                cancelled,
                None,
            )
            .await;
        assert!(result.is_ok(), "{phase}: {result:?}");
        assert_eq!(starts(&root), ["coordinator", "other"], "{phase}");
        assert!(root.join("entered-other").exists(), "{phase}");
        let incidents = runtime.host.executor.read(|db| Ok(db.query_row(
            "SELECT count(*) FROM runtime_events WHERE task_id='t' AND type='NATIVE_AUTOMATIC_AUTH_BLOCKED'
             AND json_extract(payload_json,'$.connection')='limited' AND json_extract(payload_json,'$.engine')='claude-agent-acp'",
            [], |r| r.get::<_, i64>(0),
        )?)).unwrap().await.unwrap().unwrap();
        assert_eq!(incidents, 1);
        runtime.shutdown().await;
        drop(runtime);
        std::fs::remove_dir_all(root).unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn provider_hold_resumes_a_coordinator_on_its_original_route() {
    let (runtime, owner, task, root) = fixture().await;
    runtime
        .host
        .executor
        .write(|db| {
            db.execute(
                "UPDATE runtime_tasks SET state='PLANNING' WHERE task_id='t'",
                [],
            )?;
            Ok(())
        })
        .unwrap()
        .await
        .unwrap()
        .unwrap();
    let mut route = CapacityPeer.route(&root, "coordinator").unwrap();
    route
        .launch
        .args
        .extend(["fixture-model".into(), "read-only".into()]);
    provider_error(
        &root,
        "refuse-coordinator",
        -32603,
        json!({"codexErrorInfo":"usageLimitExceeded","retryAfterSeconds":1800}),
    );
    let (_cancel, cancelled) = watch::channel(false);
    let worker = runtime.clone();
    let job = tokio::spawn(async move {
        worker
            .turn_once(
                &task,
                &owner,
                SessionRole::Coordinator,
                route,
                "plan the work",
                cancelled,
                None,
            )
            .await
    });
    observe_provider_wait(&runtime, 1, QUOTA_WAIT).await;
    assert_eq!(starts(&root), ["coordinator"]);
    std::fs::remove_file(root.join("refuse-coordinator")).unwrap();
    std::fs::write(root.join("release-coordinator"), "").unwrap();
    expire_provider_route(&runtime);
    end_provider_turn(job).await.unwrap();
    assert_eq!(provider_wait_facts(&runtime).await, (1, None));
    assert_eq!(starts(&root), ["coordinator", "coordinator"]);
    tokio::task::spawn_blocking(move || drop(runtime))
        .await
        .unwrap();
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn coordinator_transport_loss_stops_only_when_the_turn_did_not_commit_a_checkpoint() {
    enum Checkpoint {
        None,
        Plan,
        Synthesis,
    }

    for (checkpoint, initial, expected, expected_revision, expected_stop, expected_synthesis) in [
        (Checkpoint::None, "PLANNING", "RECOVERING", 1, 1, 0),
        (Checkpoint::Plan, "PLANNING", "PLAN_READY", 2, 0, 0),
        (Checkpoint::Synthesis, "RECONCILING", "RECONCILING", 1, 0, 1),
    ] {
        let (runtime, owner, task, root) = fixture().await;
        runtime
            .host
            .executor
            .write(move |db| {
                db.execute(
                    "UPDATE runtime_tasks SET state=? WHERE task_id='t'",
                    [initial],
                )?;
                Ok(())
            })
            .unwrap()
            .await
            .unwrap()
            .unwrap();
        let mut route = CapacityPeer.route(&root, "coordinator").unwrap();
        route
            .launch
            .args
            .extend(["fixture-model".into(), "read-only".into()]);
        std::fs::write(root.join("interrupt-coordinator"), "").unwrap();
        std::fs::write(root.join("defer-refusal-coordinator"), "").unwrap();
        let (_cancel, cancelled) = watch::channel(false);
        let job = {
            let (runtime, owner, task, cancelled) = (
                runtime.clone(),
                owner.clone(),
                task.clone(),
                cancelled.clone(),
            );
            tokio::spawn(async move {
                runtime
                    .turn(
                        &task,
                        &owner,
                        SessionRole::Coordinator,
                        route,
                        "plan the work",
                        cancelled,
                    )
                    .await
            })
        };
        entered(&root, "coordinator").await;
        // Commit the checkpoint (if any) before the peer drops the ACP reply.
        runtime
            .host
            .executor
            .write(move |db| {
                match checkpoint {
                    Checkpoint::None => {}
                    Checkpoint::Plan => {
                        db.execute(
                            "UPDATE runtime_tasks SET state='PLAN_READY',revision=2 WHERE task_id='t'",
                            [],
                        )?;
                    }
                    Checkpoint::Synthesis => {
                        cortex_core::lifecycle::reconciliation::submit_synthesis_tx(
                            db,
                            "t",
                            &json!({"text":"Final synthesis","not_verified":[],"outcomes":[{"id":"goal","status":"done","evidence":"fixture"}]}),
                        )?;
                    }
                }
                Ok(())
            })
            .unwrap()
            .await
            .unwrap()
            .unwrap();
        std::fs::write(root.join("release-coordinator"), "").unwrap();
        if let Err(error) = end_provider_turn(job).await {
            assert_eq!(error.code(), "native_turn_outcome_unknown");
            runtime
                .stop_after_error(&task, &owner, error, cancelled)
                .await;
        }
        let (state, revision, stops, syntheses): (String, i64, i64, i64) = runtime
            .host
            .executor
            .read(|db| {
                Ok(db.query_row(
                    "SELECT state, revision,
                        (SELECT count(*) FROM runtime_events WHERE task_id='t' AND type='LOOP_OBSERVED'
                         AND json_extract(payload_json,'$.stop')='native_turn_outcome_unknown'),
                        (SELECT count(*) FROM runtime_events WHERE task_id='t' AND type='SYNTHESIS_SUBMITTED')
                     FROM runtime_tasks WHERE task_id='t'",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                )?)
            })
            .unwrap()
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            (state.as_str(), revision, stops, syntheses),
            (
                expected,
                expected_revision,
                expected_stop,
                expected_synthesis
            ),
            "initial state: {initial}"
        );
        assert_eq!(starts(&root), ["coordinator"]);
        tokio::task::spawn_blocking(move || drop(runtime))
            .await
            .unwrap();
        std::fs::remove_dir_all(root).unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn provider_hold_does_not_replay_partial_or_hard_and_untyped_refusals() {
    for (file, code, data, partial) in [
        (
            "handshake-next",
            -32000,
            json!({"codexErrorInfo":"rateLimitExceeded"}),
            false,
        ),
        (
            "refuse-next",
            -32603,
            json!({"codexErrorInfo":"modelNotFound"}),
            false,
        ),
        (
            "refuse-next",
            -32603,
            json!({"errorKind":"billing_error"}),
            false,
        ),
        (
            "refuse-next",
            -32603,
            json!({"status":429,"retryAfterSeconds":1800}),
            false,
        ),
        (
            "refuse-next",
            -32603,
            json!({"codexErrorInfo":"rateLimitExceeded"}),
            true,
        ),
    ] {
        let (runtime, owner, task, root) = fixture().await;
        let claims = capacity_claims(&runtime, &owner, &task).await;
        let batch = CapacityBatch::new();
        provider_error(&root, file, code, data);
        if partial {
            std::fs::write(root.join("partial-next"), "").unwrap();
        }
        let next = provider_turn(&runtime, &owner, &claims[0], &batch, false);
        let result = end_provider_turn(next).await;
        let handshake = file == "handshake-next";
        assert_eq!(result.is_err(), handshake);
        assert_eq!(provider_wait_facts(&runtime).await, (0, None));
        assert_eq!(starts(&root), ["next"]);
        if handshake {
            assert!(!root.join("entered-next").exists());
        } else {
            assert_eq!(
                std::fs::read_to_string(root.join("refused-prompts-next")).unwrap(),
                "received\n"
            );
        }
        tokio::task::spawn_blocking(move || drop(runtime))
            .await
            .unwrap();
        std::fs::remove_dir_all(root).unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn worker_refusal_offline() {
    fn chunk(text: &str) -> Value {
        json!({"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":text}})
    }
    let banner = "Warning: This request has been flagged for possible cybersecurity risk.\n\n";
    let quoted = format!("> {banner}");
    let code = format!("```text\n{banner}```");
    let mut ordinary_item = chunk(banner);
    ordinary_item["messageId"] = json!("item-1");
    for (stop, updates, expected) in [
        ("end_turn", vec![chunk(banner)], Some("codex_warning")),
        ("refusal", vec![], Some("acp_refusal")),
        ("end_turn", vec![chunk(&quoted)], None),
        ("end_turn", vec![chunk(&code)], None),
        ("end_turn", vec![ordinary_item], None),
        (
            "end_turn",
            vec![chunk("Warning: "), chunk(&banner[9..])],
            None,
        ),
        (
            "end_turn",
            vec![chunk("Warning: an unrelated diagnostic\n\n")],
            None,
        ),
        (
            "end_turn",
            vec![json!({"sessionUpdate":"tool_call_update",
            "toolCallId":"some-tool","rawOutput":banner})],
            None,
        ),
        (
            "end_turn",
            vec![chunk(banner)],
            Some("codex_warning_unbound"),
        ),
        ("cancelled", vec![chunk(banner)], None),
        ("foreign-session", vec![chunk(banner)], None),
    ] {
        let (mut runtime, owner, task, root) = fixture().await;
        assert!(std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(&root)
            .status()
            .unwrap()
            .success());
        let claims = runtime
            .host
            .refill_execution(task.clone(), owner.clone(), 1)
            .await
            .unwrap();
        let assignment = claims[0]["assignment_ref"].as_str().unwrap().to_owned();
        if expected == Some("codex_warning") {
            runtime.host.executor.write(|db| {
                assert_eq!(db.execute("INSERT INTO workspace_tasks(task_id,project_id,description,version,execution_id,created_at)
                    SELECT 'fixture',p.project_id,'Fixture',1,'fixture-ex','now'
                    FROM workspace_projects p JOIN tasks t ON t.project_root=p.project_root WHERE t.id='t'", [])?, 1);
                db.execute("INSERT INTO acp_host_sessions
                    SELECT 'fixture-session',project_root,id,?,'{}','[]','now',NULL FROM tasks WHERE id='t'",
                    [r#"{"name":"cortex-native"}"#])?;
                db.execute("INSERT INTO workspace_executions(execution_id,task_id,runtime_task_id,acp_session_id,owner_epoch,bound_at)
                    VALUES ('fixture-ex','fixture','t','fixture-session',1,'now')", [])?;
                Ok(())
            }).unwrap().await.unwrap().unwrap();
        }
        let mut wire = String::new();
        for update in updates {
            wire.push_str(&json!({"jsonrpc":"2.0","method":"session/update","params":{
                "sessionId":if stop == "foreign-session" { "another-session" } else { "worker" },
                "update":update
            }}).to_string());
            wire.push('\n');
        }
        std::fs::write(root.join("prompt-updates"), wire).unwrap();
        if expected == Some("codex_warning_unbound") {
            std::fs::write(root.join("defer-updates"), "").unwrap();
        }
        std::fs::write(root.join("prompt-stop-reason"), stop).unwrap();
        let (_cancel, cancelled) = watch::channel(false);
        runtime
            .turn_once(
                &task,
                &owner,
                SessionRole::Worker { assignment },
                CapacityPeer.route(&root, "next").unwrap(),
                "Synthetic ACP fixture.",
                cancelled,
                None,
            )
            .await
            .unwrap();
        let prompts = std::fs::read_to_string(root.join("prompt-count"))
            .unwrap()
            .lines()
            .count();
        if expected == Some("codex_warning") {
            runtime.host.executor.write(|db| {
                db.execute("INSERT INTO runtime_nodes VALUES ('t',1,'independent','worker-devops-engineer','Continue','[]','[\"lib\"]','execution','pending',NULL,NULL)", [])?;
                db.execute("INSERT INTO runtime_nodes VALUES ('t',1,'dependent','worker-devops-engineer','Wait','[\"next\"]','[]','execution','pending',NULL,NULL)", [])?;
                db.execute("INSERT INTO reports(id,task_id,kind,filename,created_at)
                    VALUES ('r_0a1b2c3d4e5f','t','report','fixture.md','now')", [])?;
                db.execute("INSERT INTO runtime_requests(task_id,request_key,actor,operation,digest,result_json)
                    SELECT task_id,'published-report',channel_id,'write_report','fixture',?
                    FROM trusted_channels WHERE task_id='t' AND role='worker'",
                    [json!({"complete":true,"result":{"report_id":"r_0a1b2c3d4e5f"}}).to_string()])?;
                db.execute("INSERT INTO runtime_requests(task_id,request_key,actor,operation,digest,result_json)
                    SELECT task_id,'recorded-command',channel_id,'command_run','fixture',?
                    FROM trusted_channels WHERE task_id='t' AND role='worker'",
                    [json!({"complete":true,"tool_call_ref":"native-command:synthetic","exit_code":1}).to_string()])?;
                Ok(())
            }).unwrap().await.unwrap().unwrap();
            runtime.shutdown().await;
            drop(runtime);
            runtime = open_refill_runtime(root.clone(), Arc::new(UnqualifiedRoutes)).await;
        }
        let refill = runtime
            .host
            .refill_execution(task.clone(), owner.clone(), 1)
            .await
            .unwrap();
        if expected == Some("codex_warning") {
            assert_eq!(
                refill
                    .iter()
                    .map(|n| n["node"].as_str().unwrap())
                    .collect::<Vec<_>>(),
                ["independent"]
            );
            assert!(runtime
                .host
                .refill_execution(task.clone(), owner.clone(), 1)
                .await
                .unwrap()
                .is_empty());
            let notices = runtime
                .host
                .executor
                .publication(|store| {
                    use cortex_core::{projections::ProjectionReader, OpenMode, Store};
                    use workspace_protocol::{
                        core::{CoreQuery, Page},
                        read::QueryReply,
                    };
                    let (project, actor) = store.read(|db| {
                        Ok(db.query_row(
                            "SELECT p.project_id,p.activated_by FROM workspace_projects p
                        JOIN workspace_tasks USING(project_id) WHERE task_id='fixture'",
                            [],
                            |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
                        )?)
                    })?;
                    let reader = ProjectionReader::new(
                        Store::open(store.key().clone(), OpenMode::LiveReadOnly)?,
                        project,
                        actor,
                    )?;
                    let reply = reader.query(CoreQuery::History(Page {
                        target: "fixture".into(),
                        cursor: None,
                        limit: 50,
                    }))?;
                    let QueryReply::History(page) = reply.data else {
                        panic!("expected Workspace history");
                    };
                    Ok(page
                        .items
                        .into_iter()
                        .filter(|row| row.reason.as_deref() == Some("worker_refusal"))
                        .collect::<Vec<_>>())
                })
                .unwrap()
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                notices.len(),
                1,
                "reopen and refill must not repeat the notice"
            );
            assert_eq!(notices[0].kind, "system");
            assert!(notices[0].result_snapshot.is_none());
            assert!(notices[0]
                .text
                .as_deref()
                .unwrap()
                .contains("the provider's reason was not confirmed"));
            assert!(!notices[0].text.as_deref().unwrap().contains(banner.trim()));
            let guide = runtime.recovery_failure_guidance(&task).await.unwrap();
            assert!(guide.contains("Do not retry those steps"));
            assert!(guide.contains("r_0a1b2c3d4e5f"));
            assert!(guide.contains("native-command:synthetic"));
        }
        let (observations, failed, retried): (Vec<String>, i64, i64) = runtime.host.executor.read(move |db| {
            let observations = db.prepare("SELECT json_extract(payload_json,'$.observation')
                FROM runtime_events WHERE task_id='t' AND type='WORKER_REFUSAL_OBSERVED' ORDER BY id")?
                .query_map([], |r| r.get::<_, String>(0))?.collect::<Result<Vec<_>, _>>()?;
            Ok((
                observations,
                db.query_row("SELECT count(*) FROM runtime_nodes WHERE task_id='t'
                    AND node_id='next' AND status='failed' AND result_json IS NULL", [], |r| r.get(0))?,
                db.query_row("SELECT count(*) FROM runtime_events WHERE task_id='t' AND type='ASSIGNMENT_RETRIED'", [], |r| r.get(0))?,
            ))
        }).unwrap().await.unwrap().unwrap();
        runtime.shutdown().await;
        drop(runtime);
        std::fs::remove_dir_all(root).unwrap();
        assert_eq!(
            observations.iter().map(String::as_str).collect::<Vec<_>>(),
            expected.into_iter().collect::<Vec<_>>(),
            "{stop}"
        );
        if matches!(expected, Some("acp_refusal" | "codex_warning")) {
            assert_eq!((prompts, failed, retried), (1, 1, 0), "{expected:?}");
        } else if stop == "foreign-session" {
            assert_eq!((prompts, failed, retried), (1, 0, 1), "{stop}");
        } else {
            assert_eq!((prompts, failed, retried), (3, 0, 1), "{stop}");
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn prompt_failure_survives_managed_shutdown_and_worker_retry() {
    use rusqlite::OptionalExtension;

    let mut categories = Vec::new();
    for (reply, category, transport) in [
        ("write-timeout", "deadline", "write_timeout"),
        ("private-invalid-stop-reason", "protocol", "host_shutdown"),
        ("end_turn", "", "host_shutdown"),
        ("cancelled", "", "host_shutdown"),
        ("auth", "", "host_shutdown"),
    ] {
        let (runtime, owner, task, root) = fixture().await;
        assert!(std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(&root)
            .status()
            .unwrap()
            .success());
        let claims = runtime
            .host
            .refill_execution(task.clone(), owner.clone(), 1)
            .await
            .unwrap();
        let assignment = claims[0]["assignment_ref"].as_str().unwrap().to_owned();
        let mut route = CapacityPeer.route(&root, "next").unwrap();
        let prompt = if reply == "write-timeout" {
            // A partial frame fills the pipe, exercising the real engine write
            // deadline rather than a synthetic provider "timeout" message.
            route.launch.executable = "/bin/bash".into();
            std::fs::write(root.join("block-prompt-read"), "").unwrap();
            "x".repeat(2 * 1024 * 1024)
        } else if reply == "auth" {
            // The executable stays the fake shell peer; only ACP semantics differ.
            route.launch.engine = cortex_engine::environment::EngineKind::Claude;
            route
                .launch
                .args
                .extend(["fixture-model".into(), "default".into()]);
            provider_error(&root, "refuse-next", -32000, json!({}));
            "Observe the fake ACP authorization refusal".to_owned()
        } else {
            if category == "protocol" {
                std::fs::create_dir(root.join("src")).unwrap();
            }
            std::fs::write(root.join("prompt-stop-reason"), reply).unwrap();
            "Observe the fake ACP turn".to_owned()
        };
        let (_cancel, cancelled) = watch::channel(false);
        runtime
            .turn_once(
                &task,
                &owner,
                SessionRole::Worker {
                    assignment: assignment.clone(),
                },
                route,
                &prompt,
                cancelled,
                None,
            )
            .await
            .unwrap();

        // The real refill path uses the settled attempt to decide the retry.
        runtime
            .host
            .refill_execution(task.clone(), owner.clone(), 1)
            .await
            .unwrap();
        let (failed, ended, retry, changes, settled) = runtime
            .host
            .executor
            .read(move |db| {
                let failure: String = db.query_row(
                    "SELECT payload_json FROM task_events WHERE task_id='t'
                 AND event_type='assignment_failed' AND assignment_ref=?",
                    [&assignment],
                    |r| r.get(0),
                )?;
                let payload = |event| -> CoreResult<Value> {
                    let raw: String = db.query_row(
                        "SELECT payload_json FROM runtime_events WHERE task_id='t' AND type=?",
                        [event],
                        |r| r.get(0),
                    )?;
                    Ok(serde_json::from_str(&raw)?)
                };
                let settled: Option<String> = db
                    .query_row(
                        "SELECT json_extract(payload_json,'$.stop_reason') FROM runtime_events
                 WHERE task_id='t' AND type='NATIVE_TURN_SETTLED'",
                        [],
                        |r| r.get(0),
                    )
                    .optional()?;
                Ok((
                    serde_json::from_str::<Value>(&failure)?,
                    payload("ATTEMPT_ENDED")?,
                    payload("ASSIGNMENT_RETRIED")?,
                    payload("NATIVE_WRITER_TURN_CHANGES")?,
                    settled,
                ))
            })
            .unwrap()
            .await
            .unwrap()
            .unwrap();
        runtime.shutdown().await;
        drop(runtime);
        std::fs::remove_dir_all(root).unwrap();

        assert_eq!(failed["ending"], ended["ending"], "{reply}");
        assert_eq!(failed["ending"], retry["ending"], "{reply}");
        assert_eq!(retry["observed_session"], "saved", "{reply}");
        let ending = &failed["ending"];
        assert_eq!(ending["transport_close"], transport, "{reply}: {ending}");
        assert_eq!(ending["exit"], "signal:15", "{reply}: {ending}");
        assert_eq!(ending["exited_unprompted"], false, "{reply}: {ending}");
        assert_eq!(ending["stderr_bytes"], 0, "{reply}: {ending}");
        if reply == "auth" {
            assert!(ending.get("prompt_failure").is_none(), "{reply}: {ending}");
            assert_eq!(
                failed["error"],
                "engine_authentication_required_before_work"
            );
            assert_eq!(failed["failure_class"], "authorization_loss");
            assert_eq!(ending["auth_replay_safe"], true);
            assert_eq!(retry["auth_retry"], true);
            assert!(settled.is_none());
            assert!(!failed.to_string().contains("untrusted provider prose"));
        } else if category.is_empty() {
            assert!(ending.get("prompt_failure").is_none(), "{reply}: {ending}");
            assert_eq!(failed["error"], "turn_ended", "{reply}");
            assert_eq!(settled.as_deref(), Some(reply));
            assert_eq!(
                changes["changed_paths_complete"], true,
                "{reply}: {changes}"
            );
        } else {
            assert_eq!(failed["error"], "native_turn_outcome_unknown", "{reply}");
            assert_eq!(retry["failure_class"], "transport_failure", "{reply}");
            categories.push((
                category,
                ending["prompt_failure"].as_str().map(str::to_owned),
            ));
            assert!(settled.is_none(), "{reply}");
            if category == "deadline" {
                // The write deadline ends the engine (signal:15) before the turn's
                // listing, so the listing after engine exit is the complete change
                // set (d899480c); the outcome itself stays unknown.
                assert_eq!(
                    changes["changed_paths_complete"], true,
                    "{reply}: {changes}"
                );
                assert_eq!(
                    changes["changed_paths_source"], "listing_after_engine_exit",
                    "{reply}: {changes}"
                );
            } else {
                assert_eq!(
                    changes["changed_paths_complete"], false,
                    "{reply}: {changes}"
                );
                assert_eq!(changes["changed_paths_reason"], "turn_outcome_unknown");
            }
            if category == "protocol" {
                assert_eq!(
                    changes["changed_paths"],
                    json!(["entered-next", "src/partial.txt"])
                );
            }
            assert!(!failed.to_string().contains("private-invalid-stop-reason"));
        }
    }
    assert_eq!(
        categories,
        [
            ("deadline", Some("deadline".into())),
            ("protocol", Some("protocol".into())),
        ]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn local_capacity_queue_starts_once_in_claim_order_and_leaves_other_connection_running() {
    let (runtime, owner, task, root) = fixture().await;
    let claims = capacity_claims(&runtime, &owner, &task).await;
    let batch = CapacityBatch::new();
    // The first contender is held at the service boundary until explicitly shut down.
    let first = launched(batch.launch(&runtime, &owner, &claims[0])).await;
    let assignment = claims[0]["assignment_ref"].as_str().unwrap().to_owned();
    let route = CapacityPeer.route(&root, "next").unwrap();
    match runtime
        .host
        .dispatch(
            task.clone(),
            owner.clone(),
            SessionRole::Worker { assignment },
            route,
        )
        .await
    {
        Err(error) => assert_eq!(error.code(), "session_already_provisioned"),
        Ok(duplicate) => {
            duplicate.shutdown().await.unwrap();
            panic!("a duplicate dispatch launched the same assignment");
        }
    }
    // Establish an inconclusive observation before any contender is polled.
    // Both wait notices must therefore be produced while it owns the slot.
    runtime
        .host
        .executor
        .write(|db| {
            let id: String = db.query_row(
                "SELECT reservation_id FROM capacity_reservations WHERE connection_id='limited'",
                [],
                |row| row.get(0),
            )?;
            assert!(cortex_core::scheduler::settle_tx(
                db,
                &id,
                cortex_core::ports::ProcessObservation::Unknown
            )?);
            Ok(())
        })
        .unwrap()
        .await
        .unwrap()
        .unwrap();
    let second = batch.launch(&runtime, &owner, &claims[1]);
    let third = batch.launch(&runtime, &owner, &claims[2]);
    let other = launched(batch.launch(&runtime, &owner, &claims[3])).await;
    observe_waits(&runtime, 2).await;
    assert!(!second.is_finished() && !third.is_finished());
    assert_eq!(starts(&root), ["next", "other"]);

    first.shutdown().await.unwrap();
    let second = launched(second).await;
    assert_eq!(starts(&root), ["next", "other", "second"]);
    assert_eq!(capacity_wait_count(&runtime).await, (2, true));
    assert!(!third.is_finished());
    second.shutdown().await.unwrap();
    let third = launched(third).await;
    assert_eq!(starts(&root), ["next", "other", "second", "third"]);
    assert_eq!(capacity_wait_count(&runtime).await, (2, false));
    // 'other' was never shut down/restarted to admit either contender.
    let active: i64 = runtime.host.executor.read(|db| {
        Ok(db.query_row("SELECT count(*) FROM capacity_reservations WHERE connection_id='other' AND state='reserved'", [], |row| row.get(0))?)
    }).unwrap().await.unwrap().unwrap();
    assert_eq!(active, 1);
    third.shutdown().await.unwrap();
    other.shutdown().await.unwrap();
    runtime.shutdown().await;
    drop(runtime);
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn native_launch_admission_keeps_core_chain_order_without_history() {
    let (runtime, owner, task, root) = fixture_with_routes(Arc::new(CapacityPeer)).await;
    // A is inserted first in rowid order, while C depends on B. With no
    // duration observations Core must claim the longer remaining chain first.
    runtime.host.executor.write(|db| {
        db.execute("UPDATE runtime_nodes SET status='completed' WHERE node_id='next'", [])?;
        db.execute("INSERT INTO runtime_nodes VALUES ('t',1,'A','worker-devops-engineer','A','[]','[\"A\"]','execution','pending',NULL,NULL)", [])?;
        db.execute("INSERT INTO runtime_nodes VALUES ('t',1,'B','worker-devops-engineer','B','[]','[\"B\"]','execution','pending',NULL,NULL)", [])?;
        db.execute("INSERT INTO runtime_nodes VALUES ('t',1,'C','worker-devops-engineer','C','[\"B\"]','[\"C\"]','execution','pending',NULL,NULL)", [])?;
        Ok(())
    }).unwrap().await.unwrap().unwrap();
    let step = runtime
        .host
        .advance_step(task.clone(), owner.clone(), false)
        .await
        .unwrap();
    let claims = step["assignments"].as_array().unwrap().clone();
    assert_eq!(
        claims
            .iter()
            .map(|claim| claim["node"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["B", "A"]
    );

    let batch = CapacityBatch::new();
    let b_job = batch.launch(&runtime, &owner, &claims[0]);
    let a_job = batch.launch(&runtime, &owner, &claims[1]);
    let b = launched(b_job).await;
    observe_waits(&runtime, 1).await;
    assert_eq!(starts(&root), ["B"]);
    b.shutdown().await.unwrap();
    let a = launched(a_job).await;
    assert_eq!(starts(&root), ["B", "A"]);
    runtime
        .host
        .executor
        .write(|db| {
            db.execute(
                "UPDATE runtime_nodes SET status='completed' WHERE node_id='B'",
                [],
            )?;
            Ok(())
        })
        .unwrap()
        .await
        .unwrap()
        .unwrap();

    a.shutdown().await.unwrap();
    runtime
        .host
        .executor
        .write(|db| {
            db.execute(
                "UPDATE runtime_nodes SET status='completed' WHERE node_id='A'",
                [],
            )?;
            Ok(())
        })
        .unwrap()
        .await
        .unwrap()
        .unwrap();

    let step = runtime
        .host
        .advance_step(task.clone(), owner.clone(), false)
        .await
        .unwrap();
    let next = step["assignments"].as_array().unwrap().clone();
    assert_eq!(
        next.iter()
            .map(|claim| claim["node"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["C"]
    );
    let c = launched(batch.launch(&runtime, &owner, &next[0])).await;
    c.shutdown().await.unwrap();
    assert_eq!(starts(&root), ["B", "A", "C"]);
    runtime.shutdown().await;
    drop(runtime);
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn local_capacity_queue_cancellation_or_pause_prevents_launch_after_release() {
    for pause in [false, true] {
        let (runtime, owner, task, root) = fixture().await;
        let claims = capacity_claims(&runtime, &owner, &task).await;
        let batch = CapacityBatch::new();
        let first = launched(batch.launch(&runtime, &owner, &claims[0])).await;
        let waiter = batch.launch(&runtime, &owner, &claims[1]);
        observe_waits(&runtime, 1).await;
        if pause {
            // Put the durable pause fence in place without signalling the local
            // watch: this also covers release racing the parent's cancellation.
            runtime
                .host
                .executor
                .write(|db| {
                    db.execute(
                        "UPDATE runtime_tasks SET state='PAUSED' WHERE task_id='t'",
                        [],
                    )?;
                    Ok(())
                })
                .unwrap()
                .await
                .unwrap()
                .unwrap();
        } else {
            batch.batch.send_replace(true);
        }
        first.shutdown().await.unwrap();
        match tokio::time::timeout(std::time::Duration::from_secs(8), waiter)
            .await
            .unwrap()
            .unwrap()
        {
            Err(error) => assert_eq!(error.code(), "native_task_interrupted"),
            Ok(driver) => {
                driver.shutdown().await.unwrap();
                panic!("a fenced contender started");
            }
        }
        assert_eq!(starts(&root), ["next"]);
        assert_eq!(capacity_wait_count(&runtime).await, (1, false));
        if pause {
            // After the owner resumes, the same claim waits again, visibly, and
            // is admitted exactly once when the new holder releases the slot.
            runtime
                .host
                .executor
                .write(|db| {
                    db.execute(
                        "UPDATE runtime_tasks SET state='EXECUTING' WHERE task_id='t'",
                        [],
                    )?;
                    Ok(())
                })
                .unwrap()
                .await
                .unwrap()
                .unwrap();
            let resumed = CapacityBatch::new();
            let holder = launched(resumed.launch(&runtime, &owner, &claims[2])).await;
            let again = resumed.launch(&runtime, &owner, &claims[1]);
            observe_waits(&runtime, 2).await;
            assert_eq!(starts(&root), ["next", "third"]);
            holder.shutdown().await.unwrap();
            let again = launched(again).await;
            assert_eq!(starts(&root), ["next", "third", "second"]);
            assert_eq!(capacity_wait_count(&runtime).await, (2, false));
            again.shutdown().await.unwrap();
        }
        runtime.shutdown().await;
        drop(runtime);
        std::fs::remove_dir_all(root).unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn local_capacity_queue_keeps_the_live_scheduler_batch_running() {
    let (runtime, owner, task, root) = fixture_with_routes(Arc::new(CapacityPeer)).await;
    seed_capacity_nodes(&runtime).await;
    let (stop, cancelled) = watch::channel(false);
    let run = {
        let runtime = runtime.clone();
        tokio::spawn(async move { runtime.progress(&task, &owner, cancelled).await })
    };
    observe_waits(&runtime, 2).await;
    let configured = |expected| {
        let runtime = &runtime;
        let run = &run;
        async move {
            use std::time::Duration;
            // Each startup has separate initialize, session/new, and two
            // configuration requests. The queue event does not imply any
            // peer has finished them. Keep that phase outside the prompt check.
            tokio::time::timeout(CAPACITY_PEER_DEADLINE * 4, async {
                loop {
                    assert!(
                        !run.is_finished(),
                        "the scheduler stopped during peer startup"
                    );
                    let count: i64 = runtime
                        .host
                        .executor
                        .read(|db| {
                            Ok(db.query_row(
                                "SELECT count(*) FROM runtime_events
                             WHERE task_id='t' AND type='NATIVE_SESSION_CONFIGURED'",
                                [],
                                |row| row.get(0),
                            )?)
                        })
                        .unwrap()
                        .await
                        .unwrap()
                        .unwrap();
                    assert!(count <= expected, "a queued peer started early");
                    if count == expected {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap_or_else(|_| panic!("did not configure {expected} peers"));
        }
    };
    configured(2).await;
    let prompt_entered = |node: &str| root.join(format!("entered-{node}")).is_file();
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while !(prompt_entered("next") && prompt_entered("other")) {
            assert!(
                !run.is_finished(),
                "the scheduler stopped before both initial prompts"
            );
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "initial prompts received: next={}, other={}",
            prompt_entered("next"),
            prompt_entered("other")
        )
    });

    // Finish the first fake prompt without releasing the unrelated sibling.
    std::fs::write(root.join("release-next"), "").unwrap();
    configured(3).await;
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while !prompt_entered("second") {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let live: i64 = runtime.host.executor.read(|db| {
        Ok(db.query_row("SELECT count(*) FROM capacity_reservations WHERE connection_id='other' AND state='reserved'",
            [], |r| r.get(0))?)
    }).unwrap().await.unwrap().unwrap();
    assert_eq!(live, 1);
    assert!(!run.is_finished() && !prompt_entered("third"));

    // The fake peer ended its turn without submitting a result. Refill replaces
    // it under a fresh claim, behind the siblings already queued on this route.
    observe_waits(&runtime, 3).await;
    stop.send_replace(true);
    let end = tokio::time::timeout(std::time::Duration::from_secs(8), run)
        .await
        .unwrap()
        .unwrap()
        .unwrap_err();
    assert!(matches!(
        end.code(),
        "native_task_interrupted" | "native_service_stopped"
    ));
    let mut seen = starts(&root);
    seen.sort();
    assert_eq!(seen, ["next", "other", "second"]);
    assert_eq!(capacity_wait_count(&runtime).await, (3, false));

    let (retries, waits, reserved) = runtime.host.executor.read(|db| {
        let retries = db.prepare(
            "SELECT json_extract(e.payload_json,'$.node'),
                    json_extract(e.payload_json,'$.previous_assignment'), n.assignment_ref
             FROM runtime_events e JOIN runtime_nodes n ON n.task_id=e.task_id
               AND n.revision=json_extract(e.payload_json,'$.revision')
               AND n.node_id=json_extract(e.payload_json,'$.node')
             WHERE e.task_id='t' AND e.type='ASSIGNMENT_RETRIED'",
        )?.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?)))?
            .collect::<Result<Vec<_>, _>>()?;
        let waits = db.prepare(
            "SELECT coalesce(n.node_id,''), e.type, coalesce(json_extract(e.payload_json,'$.outcome'),'')
             FROM runtime_events e LEFT JOIN runtime_nodes n ON n.task_id=e.task_id AND n.revision=1
               AND n.assignment_ref=json_extract(e.payload_json,'$.assignment_ref')
             WHERE e.task_id='t' AND e.type IN ('NATIVE_WORKER_CAPACITY_WAITING','NATIVE_WORKER_CAPACITY_WAIT_ENDED')
             ORDER BY n.node_id,e.id",
        )?.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?)))?
            .collect::<Result<Vec<_>, _>>()?;
        let reserved: i64 = db.query_row(
            "SELECT count(*) FROM capacity_reservations WHERE task_id='t' AND state!='released'",
            [], |r| r.get(0),
        )?;
        Ok((retries, waits, reserved))
    }).unwrap().await.unwrap().unwrap();
    let [(node, previous, replacement)] = retries.as_slice() else {
        panic!("expected one retried assignment, got {retries:?}");
    };
    assert_eq!(node, "next");
    assert_ne!(previous, replacement);
    const WAIT: &str = "NATIVE_WORKER_CAPACITY_WAITING";
    const END: &str = "NATIVE_WORKER_CAPACITY_WAIT_ENDED";
    assert_eq!(
        waits
            .iter()
            .map(|(node, event, outcome)| (node.as_str(), event.as_str(), outcome.as_str()))
            .collect::<Vec<_>>(),
        [
            ("next", WAIT, ""),
            ("next", END, "native_task_interrupted"),
            ("second", WAIT, ""),
            ("second", END, "admitted"),
            ("third", WAIT, ""),
            ("third", END, "native_task_interrupted"),
        ]
    );
    assert_eq!(reserved, 0);
    runtime.shutdown().await;
    drop(runtime);
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn refill_busy_keeps_live_workers_and_claims_one_replacement() {
    for cancel_during_retry in [false, true] {
        let (runtime, owner, task, root) = fixture_with_routes(Arc::new(CapacityPeer)).await;
        runtime.host.executor.write(|db| {
            db.execute("INSERT INTO runtime_nodes VALUES ('t',1,'other','worker-devops-engineer','Work','[]','[\"other\"]','execution','pending',NULL,NULL)", [])?;
            Ok(())
        }).unwrap().await.unwrap().unwrap();
        let (stop, cancelled) = watch::channel(false);
        let run = {
            let runtime = runtime.clone();
            tokio::spawn(async move { runtime.progress(&task, &owner, cancelled).await })
        };
        entered(&root, "next").await;
        entered(&root, "other").await;
        runtime.host.set_refill_busy_faults(usize::MAX);
        runtime.host.executor.write(|db| {
            db.execute("INSERT INTO runtime_nodes VALUES ('t',1,'after-busy','worker-devops-engineer','Work','[]','[\"after-busy\"]','execution','pending',NULL,NULL)", [])?;
            Ok(())
        }).unwrap().await.unwrap().unwrap();
        runtime.wake.notify_waiters();
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while runtime
                .host
                .refill_busy_faults
                .load(std::sync::atomic::Ordering::SeqCst)
                == usize::MAX
            {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the live scheduler did not attempt a refill");
        let live: i64 = runtime.host.executor.read(|db| Ok(db.query_row(
            "SELECT count(*) FROM capacity_reservations WHERE state='reserved' AND connection_id IN ('limited','other')",
            [], |r| r.get(0),
        )?)).unwrap().await.unwrap().unwrap();
        assert_eq!(live, 2, "a busy refill interrupted a running worker");
        assert!(!root.join("entered-after-busy").exists());
        if !cancel_during_retry {
            runtime.host.set_refill_busy_faults(0);
            entered(&root, "after-busy").await;
        }
        stop.send_replace(true);
        let end = tokio::time::timeout(std::time::Duration::from_secs(8), run)
            .await
            .unwrap()
            .unwrap()
            .unwrap_err();
        assert!(matches!(
            end.code(),
            "native_task_interrupted" | "native_service_stopped"
        ));
        let mut observed = starts(&root);
        observed.sort();
        let expected = if cancel_during_retry {
            vec!["next", "other"]
        } else {
            vec!["after-busy", "next", "other"]
        };
        assert_eq!(observed, expected);
        runtime.shutdown().await;
        drop(runtime);
        std::fs::remove_dir_all(root).unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn refill_integrates_isolated_predecessor_while_sibling_runs() {
    struct Scratch(PathBuf);
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let temp = Scratch(
        std::env::temp_dir().join(format!("isolated-refill-{}", crate::identity().unwrap())),
    );
    crate::local::private_tree(&temp.0).unwrap();
    let root = temp.0.join("project");
    let state = temp.0.join("state");
    let trees = temp.0.join("trees");
    std::fs::create_dir(&root).unwrap();
    crate::local::private_tree(&state).unwrap();
    crate::local::private_tree(&trees).unwrap();
    crate::machine::settings::write_json(
        &state.join("machine.json"),
        &json!({"worktreeRoot": trees}),
    )
    .unwrap();
/// Owner store 2026-12-11 (issue 92): one OpenCode worker's `session/new` missed its
/// deadline (`deadline_outcome_unknown`) and the whole driver stopped, interrupting every
/// sibling attempt as a runtime restart and giving a running command an `owner_stopped`
/// receipt. A start failure whose process confirmably exited ends only its own attempt:
/// the sibling worker and its command keep running, the task stays EXECUTING, and the
/// lost-worker path dispatches the node again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_worker_session_start_timeout_ends_only_its_own_attempt() {
    use crate::native_owner_controls::RunningCommand;
    let (runtime, owner, task, root) = fixture_with_routes(Arc::new(CapacityPeer)).await;
    runtime.host.executor.write(|db| {
        db.execute("INSERT INTO runtime_nodes VALUES ('t',1,'other','worker-devops-engineer','Work','[]','[\"other\"]','execution','pending',NULL,NULL)", [])?;
        Ok(())
    }).unwrap().await.unwrap().unwrap();
    // The engine for `next` never answers `session/new`: the route deadline expires.
    std::fs::write(root.join("hang-new-next"), "").unwrap();
    let (stop, cancelled) = watch::channel(false);
    let run = {
        let (runtime, task, owner) = (runtime.clone(), task.clone(), owner.clone());
        tokio::spawn(async move { runtime.progress(&task, &owner, cancelled).await })
    };
    entered(&root, "other").await;
    // A command the live sibling has running.
    let (command_stop, command_stopped) = watch::channel(false);
    let (command_done, command_finished) = watch::channel(false);
    runtime.host.commands.lock().await.insert(
        "native-command:sibling".into(),
        RunningCommand {
            task: task.clone(),
            channel: "sibling".into(),
            cancel: command_stop,
            done: command_finished,
            origin: Default::default(),
        },
    );
    let events = |kind: &'static str| {
        let ex = runtime.host.executor.clone();
        async move {
            ex.read(move |db| {
                Ok(db
                    .prepare("SELECT payload_json FROM runtime_events WHERE task_id='t' AND type=? ORDER BY id")?
                    .query_map([kind], |r| r.get::<_, String>(0))?
                    .map(|raw| Ok(serde_json::from_str::<Value>(&raw?).unwrap()))
                    .collect::<CoreResult<Vec<_>>>()?)
            })
            .unwrap()
            .await
            .unwrap()
            .unwrap()
        }
    };
    let ended = tokio::time::timeout(FIXTURE_PROGRESS_BOUND, async {
        loop {
            let ended = events("ATTEMPT_ENDED").await;
            if let Some(end) = ended
                .into_iter()
                .find(|e| e["cause"] == crate::native_sessions::WORKER_START_FAILED)
            {
                break end;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the failed start did not end its own attempt");
    assert_eq!(ended["failure_class"], "engine_failure", "{ended}");
    assert_eq!(ended["ending"]["phase"], "session_new", "{ended}");
    assert_eq!(ended["ending"]["error"], "deadline_outcome_unknown", "{ended}");
    assert_eq!(ended["ending"]["origin"], "runtime", "{ended}");
    let failed = events("NATIVE_SESSION_START_FAILED").await;
    assert_eq!(failed.len(), 1, "{failed:?}");
    assert_eq!(failed[0]["phase"], "session_new");
    assert_eq!(failed[0]["error"], "deadline_outcome_unknown");
    assert_eq!(failed[0]["scope"], "assignment");
    // Nothing beyond that attempt stopped: no driver stop, no cancelled assignment,
    // the sibling still runs its turn and its command was never signalled.
    assert!(events("NATIVE_DRIVER_STOPPED").await.is_empty());
    let (state, other, cancelled_nodes): (String, String, i64) = runtime.host.executor.read(|db| {
        Ok((
            db.query_row("SELECT state FROM runtime_tasks WHERE task_id='t'", [], |r| r.get(0))?,
            db.query_row("SELECT status FROM runtime_nodes WHERE task_id='t' AND node_id='other'", [], |r| r.get(0))?,
            db.query_row("SELECT count(*) FROM runtime_nodes WHERE task_id='t' AND status='cancelled'", [], |r| r.get(0))?,
        ))
    }).unwrap().await.unwrap().unwrap();
    assert_eq!((state.as_str(), other.as_str(), cancelled_nodes), ("EXECUTING", "running", 0));
    assert!(!*command_stopped.borrow(), "a sibling's command was stopped");
    assert!(!run.is_finished(), "the driver stopped");
    assert!(events("ATTEMPT_ENDED")
        .await
        .iter()
        .all(|e| e["cause"] == crate::native_sessions::WORKER_START_FAILED));
    // The lost-worker path dispatches the node again while the sibling still runs.
    std::fs::remove_file(root.join("hang-new-next")).unwrap();
    tokio::time::timeout(FIXTURE_PROGRESS_BOUND, async {
        while !root.join("entered-next").exists() {
            runtime.wake.notify_waiters();
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("the failed worker was not dispatched again");
    let retried = events("ASSIGNMENT_RETRIED").await;
    assert!(
        retried.iter().any(|r| r["node"] == "next" && r["failure_class"] == "engine_failure"),
        "{retried:?}"
    );
    assert!(!*command_stopped.borrow());
    assert!(!run.is_finished());
    // A stop the runtime genuinely makes records its own origin, never the owner.
    stop.send_replace(true);
    let end = tokio::time::timeout(std::time::Duration::from_secs(30), run)
        .await
        .unwrap()
        .unwrap()
        .unwrap_err();
    assert!(matches!(
        end.code(),
        "native_task_interrupted" | "native_service_stopped"
    ));
    for ending in events("ATTEMPT_ENDED").await {
        assert_ne!(ending["failure_class"], "owner_paused", "{ending}");
        assert_ne!(ending["ending"]["origin"], "owner", "{ending}");
    }
    command_done.send_replace(true);
    runtime.host.commands.lock().await.clear();
    runtime.shutdown().await;
    drop(runtime);
    std::fs::remove_dir_all(root).unwrap();
}

    let git = |args: &[&str]| {
        let output = std::process::Command::new("/usr/bin/git")
            .current_dir(&root)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args([
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.invalid",
                "-c",
                "core.hooksPath=/dev/null",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    };
    git(&["init", "-q"]);
    std::fs::write(
        root.join(".gitignore"),
        "/starts\n/entered-*\n/release-*\n/isolated-refill\n/seen-by-C\n/.cortex/\n/.cortex-dev/\n",
    )
    .unwrap();
    std::fs::write(root.join("source.txt"), "base\n").unwrap();
    git(&["add", ".gitignore", "source.txt"]);
    git(&["commit", "-qm", "Fixture base"]);
    std::fs::write(root.join("isolated-refill"), "").unwrap();
    let runtime = {
        let root = root.clone();
        Arc::new(
            tokio::task::spawn_blocking(move || {
                Runtime::open_with(
                    &root,
                    key(&root).unwrap(),
                    "project",
                    Arc::new(CapacityPeer),
                    false,
                    Some(state),
                )
                .unwrap()
                .0
            })
            .await
            .unwrap(),
        )
    };
    let owner = runtime.host.executor.publication(|store| {
        let owner = cortex_core::lifecycle::TaskMachine::new(store).create("t", "Integrate A", "owner")?;
        store.write(|db| {
            db.execute("UPDATE runtime_tasks SET state='EXECUTING',revision=1 WHERE task_id='t'", [])?;
            db.execute("INSERT INTO runtime_nodes VALUES ('t',1,'next','worker-devops-engineer','A','[]','[\"source.txt\"]','execution','running','a',NULL)", [])?;
            db.execute("INSERT INTO runtime_nodes VALUES ('t',1,'other','worker-architect','B','[]','[]','execution','pending',NULL,NULL)", [])?;
            db.execute("INSERT INTO runtime_nodes VALUES ('t',1,'second','worker-devops-engineer','C','[\"next\"]','[\"source.txt\"]','execution','pending',NULL,NULL)", [])?;
            // Seed A's existing runtime claim and selection. The progress loop
            // provisions its checkout and supervises all three actual processes.
            cortex_core::lifecycle::event_tx(db, "t", "ASSIGNMENT_WORKTREE_SELECTED",
                json!({"revision":1,"node":"next","assignment_ref":"a"}))?;
            Ok(())
        })?;
        Ok(owner)
    }).unwrap().await.unwrap().unwrap();
    let (stop, cancelled) = watch::channel(false);
    let run = {
        let runtime = runtime.clone();
        tokio::spawn(async move { runtime.progress("t", &owner, cancelled).await })
    };
    entered(&root, "next").await;
    entered(&root, "other").await;
    assert_eq!(
        std::fs::read_to_string(root.join("source.txt")).unwrap(),
        "base\n"
    );
    assert!(!root.join("entered-second").exists());
    // The fixture supplies the accepted worker result. Process exit and capacity
    // release must still be observed by production code before A can integrate.
    runtime.host.executor.write(|db| {
        db.execute("UPDATE runtime_nodes SET status='completed',result_json='{}' WHERE assignment_ref='a'", [])?;
        cortex_core::lifecycle::event_tx(db, "t", "FIXTURE_PREDECESSOR_RESULT_READY",
            json!({"revision":1,"node":"next","assignment_ref":"a"}))?;
        Ok(())
    }).unwrap().await.unwrap().unwrap();
    std::fs::write(root.join("release-next"), "").unwrap();
    // B stays held until the ordering assertions finish. Allow checkout
    // integration and real process startup to run under a loaded test host.
    let c_received = tokio::time::timeout(std::time::Duration::from_secs(30), async {
        while !root.join("entered-second").exists() {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .is_ok();
    let c_observed_a = c_received
        && std::fs::read_to_string(root.join("seen-by-C")).is_ok_and(|value| value == "from A\n");
    let observation = runtime.host.executor.read(move |db| {
        let mut query = db.prepare(
            "SELECT id,type,created_at,json_extract(payload_json,'$.assignment_ref')
             FROM runtime_events WHERE task_id='t' AND (
               type='FIXTURE_PREDECESSOR_RESULT_READY' OR
               (type='ASSIGNMENT_WORKTREE_INTEGRATED' AND json_extract(payload_json,'$.assignment_ref')='a') OR
               (type='ASSIGNMENT_CREATED' AND json_extract(payload_json,'$.node')='second'))
             ORDER BY id",
        )?;
        let evidence = query.query_map([], |r| Ok(json!({
            "id":r.get::<_, i64>(0)?,
            "type":r.get::<_, String>(1)?,
            "at":r.get::<_, String>(2)?,
            "assignment":r.get::<_, String>(3)?,
        })))?.collect::<Result<Vec<_>, _>>()?;
        let b: String = db.query_row("SELECT state FROM capacity_reservations
           WHERE task_id='t' AND connection_id='other'", [], |r| r.get(0))?;
        Ok(json!({"event_boundaries":evidence,"b_capacity":b,
            "c_received":c_received,"c_observed_integrated_a":c_observed_a}))
    }).unwrap().await.unwrap().unwrap();
    println!(
        "orchestration_slice {}",
        json!({
            "scenario":"F2-isolated-checkout",
            "run_id":temp.0.file_name().unwrap().to_string_lossy(),
            "runtime_task":"t",
            "input":"seeded predecessor result with real isolated checkout",
            "evidence":observation
        })
    );
    if !c_received {
        stop.send_replace(true);
        let _ = end_provider_turn(run).await;
        runtime.shutdown().await;
        panic!("C did not receive A's integrated bytes while B ran");
    }
    assert_eq!(
        std::fs::read_to_string(root.join("seen-by-C")).unwrap(),
        "from A\n"
    );
    assert_eq!(
        std::fs::read_to_string(root.join("source.txt")).unwrap(),
        "from A\n"
    );
    runtime.host.executor.read(|db| {
        let state: String = db.query_row("SELECT state FROM assignment_worktrees WHERE task_id='t' AND assignment_ref='a'", [], |r| r.get(0))?;
        let b: String = db.query_row("SELECT state FROM capacity_reservations WHERE task_id='t' AND connection_id='other'", [], |r| r.get(0))?;
        assert_eq!(state, "integrated");
        assert_eq!(b, "reserved");
        Ok(())
    }).unwrap().await.unwrap().unwrap();
    stop.send_replace(true);
    let error = end_provider_turn(run).await.unwrap_err();
    assert!(matches!(
        error.code(),
        "native_task_interrupted" | "native_service_stopped"
    ));
    runtime.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn local_capacity_queue_does_not_queue_the_top_level_start_cap() {
    let root = std::env::temp_dir().join(format!("capacity-cap-{}", crate::identity().unwrap()));
    std::fs::create_dir(&root).unwrap();
    let path = root.clone();
    let runtime = Arc::new(
        tokio::task::spawn_blocking(move || {
            Runtime::open(&path, "project", Arc::new(CapacityPeer))
        })
        .await
        .unwrap()
        .unwrap(),
    );
    let (release, wait) = watch::channel(false);
    runtime.jobs.lock().await.extend((0..32).map(|_| {
        let mut wait = wait.clone();
        tokio::spawn(async move {
            let _ = wait.changed().await;
        })
    }));
    let request = json!({"operation":"tasks.start","target":"draft","requestId":"cap",
        "projectId":"project","expectedVersion":"1","payload":{}});
    let rejected = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        runtime.client_command(
            "project".into(),
            request,
            Some(("incoming".into(), json!({}), None)),
        ),
    )
    .await
    .unwrap()
    .unwrap_err();
    assert!(
        rejected.to_string().contains("native_capacity_unavailable"),
        "{rejected}"
    );
    assert_eq!(runtime.jobs.lock().await.len(), 32);
    release.send_replace(true);
    runtime.shutdown().await;
    assert!(!root.join("starts").exists());
    drop(runtime);
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn strict_kind_route_refusal_is_audited_and_waits_without_launching() {
    use cortex_core::lifecycle::{automatic, domain};

    struct BlockedRoutes;
    impl NativeRoutes for BlockedRoutes {
        fn route(&self, _: &Path, _: &str) -> CoreResult<SessionRoute> {
            panic!("a blocked assignment must not launch or substitute a route")
        }

        fn worker_selection(
            &self,
            _: &Path,
            _: &str,
            _: &Value,
            _: &cortex_core::routing::Evidence,
            _: bool,
            _: Option<&str>,
            context: &mut crate::native_routes::WorkerRouteContext,
        ) -> CoreResult<(SessionRoute, Value)> {
            context.block = json!({"work_kind":"operations","target_tier":"standard",
                "owner_list_exists":true,
                "message":"No usable model is listed for operations work (target tier: standard)."});
            Err(CoreError::Refused(automatic::NO_MODEL_LISTED_FOR_WORK_KIND))
        }
    }

    let (runtime, owner, task, root) = fixture_with_routes(Arc::new(BlockedRoutes)).await;
    let assignments = runtime
        .host
        .refill_execution(task.clone(), owner.clone(), 1)
        .await
        .unwrap();
    let assignment = &assignments[0];
    let assignment_ref = assignment["assignment_ref"].as_str().unwrap();
    let order = Arc::new(WorkerLaunchOrder::default());
    let ticket = order.push(assignment_ref.into(), runtime.host.capacity_changed.clone());
    let (_stop, cancelled) = watch::channel(false);
    let refusal = runtime
        .run_assignment(&task, &owner, assignment, cancelled, ticket)
        .await;
    assert_eq!(
        refusal.unwrap_err().code(),
        automatic::NO_MODEL_LISTED_FOR_WORK_KIND
    );

    runtime
        .host
        .executor
        .write(move |db| {
            assert_eq!(
                domain::stop_tx(db, &task, automatic::NO_MODEL_LISTED_FOR_WORK_KIND)?,
                cortex_core::TaskState::Recovering
            );
            let owed = automatic::owed(db, &task)?.expect("durable route wait");
            assert!(owed.external);
            assert_eq!(owed.evidence["strategy"], "retry_unblocked");
            let probe = &owed.evidence["worker_route"];
            // The owner sees the recorded code (a review block reads as its own code).
            assert_eq!(
                automatic::projection(db, &task)?.unwrap()["pause"]["reason"],
                automatic::NO_MODEL_LISTED_FOR_WORK_KIND
            );
            assert_eq!(probe["escalated"], false);
            assert_eq!(probe["work_kind_block"]["work_kind"], "operations");
            assert_eq!(probe["work_kind_block"]["target_tier"], "standard");
            assert_eq!(
                crate::notifier::progress::reasons(
                    &[crate::notifier::progress::Event {
                        kind: "NATIVE_WORKER_ROUTE_BLOCKED".into(),
                        payload: probe.clone(),
                        at: 0,
                    }],
                    None,
                ),
                ["no usable model listed for operations work (target tier: standard)"]
            );
            let selections: i64 = db.query_row(
            "SELECT count(*) FROM runtime_events WHERE task_id=? AND type='NATIVE_ROUTE_SELECTED'",
            [&task], |row| row.get(0),
        )?;
            assert_eq!(selections, 0);
            Ok(())
        })
        .unwrap()
        .await
        .unwrap()
        .unwrap();

    runtime.shutdown().await;
    drop(runtime);
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn refill_rejects_stale_revision_without_issuing() {
    let (runtime, owner, task, root) = fixture().await;
    let out = runtime
        .host
        .refill_execution(task.clone(), owner, 2)
        .await
        .unwrap();
    assert!(out.is_empty());
    let status = runtime
        .host
        .executor
        .read(move |db| {
            Ok(db.query_row(
                "SELECT status FROM runtime_nodes WHERE task_id='t' AND node_id='next'",
                [],
                |r| r.get::<_, String>(0),
            )?)
        })
        .unwrap()
        .await
        .unwrap()
        .unwrap();
    assert_eq!(status, "pending");
    runtime.shutdown().await;
    drop(runtime);
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn refill_claims_once_and_spends_budget_only_for_claim() {
    let (runtime, owner, task, root) = fixture().await;
    let first = runtime
        .host
        .refill_execution(task.clone(), owner.clone(), 1)
        .await
        .unwrap();
    assert_eq!(first.len(), 1);
    let second = runtime
        .host
        .refill_execution(task.clone(), owner, 1)
        .await
        .unwrap();
    assert!(second.is_empty());
    let used: i64 = runtime.host.executor.read(|db| Ok(db.query_row(
        "SELECT json_extract(result_json,'$.used') FROM runtime_requests WHERE task_id='t' AND actor='native-progress'", [], |r| r.get(0))?)).unwrap().await.unwrap().unwrap();
    assert_eq!(used, 1);
    runtime.shutdown().await;
    drop(runtime);
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn refill_does_not_claim_while_steering_is_pending() {
    let (runtime, owner, task, root) = fixture().await;
    runtime
        .host
        .executor
        .write(|db| {
            cortex_core::lifecycle::event_tx(
                db,
                "t",
                "USER_STEERING",
                json!({"request":"r","delivery":"boundary"}),
            )
        })
        .unwrap()
        .await
        .unwrap()
        .unwrap();
    let out = runtime.host.refill_execution(task, owner, 1).await.unwrap();
    assert!(out.is_empty());
    runtime.shutdown().await;
    drop(runtime);
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn read_only_starts_on_oversized_checkout_and_writer_requires_observation() {
    let (runtime, owner, task, root) = fixture().await;
    std::fs::write(root.join("observations.txt"), "known input").unwrap();
    // Exercise the real non-Git walker with its refusal bound reduced for the fixture.
    {
        let _limit = crate::native_effects::PlainWalkLimit::set(&root, 0);
        runtime
            .host
            .executor
            .write(|db| {
                db.execute(
                    "UPDATE runtime_tasks SET state='PLAN_READY' WHERE task_id='t'",
                    [],
                )?;
                cortex_core::lifecycle::event_tx(
                    db,
                    "t",
                    "PLAN_ACCEPTED",
                    json!({"revision":1,"plan":{"tasks":[{"id":"next","read_only":true}]}}),
                )?;
                Ok(())
            })
            .unwrap()
            .await
            .unwrap()
            .unwrap();
        let dispatch = runtime
            .host
            .advance(task.clone(), owner.clone())
            .await
            .unwrap();
        assert_eq!(dispatch["assignments"][0]["node"], "next");
        let assignment = dispatch["assignments"][0]["assignment_ref"]
            .as_str()
            .unwrap()
            .to_owned();
        let owner_for_channel = owner.clone();
        let channel = runtime.host.executor.write(move |db| {
        use cortex_core::channels::{self,Principal};
        let raw: String = db.query_row("SELECT payload_json FROM runtime_events WHERE task_id='t' AND type='EXECUTION_BASELINE'", [], |r|r.get(0))?;
        let baseline: Value = serde_json::from_str(&raw)?;
        assert_eq!(baseline["kind"],"deferred_read_only");
        assert!(baseline["revision_digest"].is_null() && baseline["incomplete"] == true);
        let c = channels::issue_tx(db,"t",&owner_for_channel,Principal::Worker{assignment:&assignment})?;
        channels::bind_session_tx(db,&c,"reader-session")?;
        let i = channels::authenticate(db,&c.channel_id,c.secret(),true)?;
        assert!(crate::native_engine_policy::read_only(&i));
        Ok(c)
    }).unwrap().await.unwrap().unwrap();
        let error = crate::native_access::observe_before_outside_effect(
            &runtime.host.executor,
            &channel,
            &root,
            true,
        )
        .await
        .unwrap_err();
        assert_eq!(error.code(), "project_unobservable_too_many_paths");
        runtime.host.executor.write(|db| {
        db.execute("UPDATE runtime_nodes SET status='completed',result_json='{}' WHERE node_id='next'", [])?;
        db.execute("INSERT INTO runtime_nodes VALUES ('t',1,'fix','worker-backend-dev','Correct the file','[\"next\"]','[\"src\"]','execution','pending',NULL,NULL)", [])?;
        Ok(())
    }).unwrap().await.unwrap().unwrap();
        let refill = runtime
            .host
            .refill_execution(task.clone(), owner.clone(), 1)
            .await
            .unwrap();
        assert!(refill.is_empty());
        assert_eq!(
            runtime
                .host
                .advance(task.clone(), owner.clone())
                .await
                .unwrap_err()
                .code(),
            "project_unobservable_too_many_paths"
        );
    }
    let dispatch = runtime.host.advance(task, owner).await.unwrap();
    assert_eq!(dispatch["assignments"][0]["node"], "fix");
    runtime.host.executor.read(|db| {
        let (kind, sha): (String,String) = db.query_row(
            "SELECT json_extract(payload_json,'$.kind'),json_extract(payload_json,'$.revision_digest') FROM runtime_events WHERE task_id='t' AND type='EXECUTION_BASELINE' ORDER BY id DESC LIMIT 1", [],
            |r| Ok((r.get(0)?,r.get(1)?)))?;
        assert_eq!(kind,"observed");
        assert_eq!(sha.len(),64);
        Ok(())
    }).unwrap().await.unwrap().unwrap();
    runtime.shutdown().await;
    drop(runtime);
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deferred_read_only_baseline_requires_review_before_native_verification() {
    use cortex_core::{
        channels,
        lifecycle::completion,
        store::documents::{Publication, Publisher},
    };
    let (runtime, owner, task, root) = fixture().await;
    std::fs::write(root.join("input.txt"), "observed\n").unwrap();
    runtime
        .host
        .executor
        .write(|db| {
            let plan = json!({"tasks":[{"id":"next","role":"worker-explorer"}],
            "verification":[["/usr/bin/test","-s","input.txt"]]});
            db.execute(
                "UPDATE runtime_tasks SET state='PLAN_READY',plan_json=? WHERE task_id='t'",
                [plan.to_string()],
            )?;
            db.execute(
                "UPDATE runtime_nodes SET role='worker-explorer' WHERE node_id='next'",
                [],
            )?;
            Ok(())
        })
        .unwrap()
        .await
        .unwrap()
        .unwrap();
    for stage in ["execution", "review"] {
        let step = runtime
            .host
            .advance(task.clone(), owner.clone())
            .await
            .unwrap();
        let assignment = &step["assignments"][0];
        assert_eq!(assignment["stage"], stage, "{step}");
        let assignment = assignment["assignment_ref"].as_str().unwrap().to_owned();
        let owner = owner.clone();
        let mut snapshot = crate::native_effects::observe(root.clone()).await.unwrap();
        runtime.host.executor.publication(move|store|{
            let c = store.write(|db|{
                let channel = channels::issue_tx(db,"t",&owner,channels::Principal::Worker{assignment:&assignment})?;
                channels::bind_session_tx(db,&channel,&assignment)?;
                Ok(channel)
            })?;
            let publisher = Publisher::new(store);
            let draft = publisher.create_draft("t",&assignment,"general","fixture-draft")?;
            let body = format!("{}\n\n# Findings\n\ninput.txt is present.",draft.markdown.lines().next().unwrap());
            publisher.write_draft("t",&assignment,&draft.draft_id,&body)?;
            let report = publisher.publish("t",&assignment,&draft.draft_id,"fixture-report",Publication{
                title:"Findings",summary:"Reviewed the input",author:"Test peer",source_revision:0,artifacts:json!([])
            })?;
            snapshot.artifacts.insert(report.report_id.clone(),report.sha256);
            store.write(|db|{
                let result = json!({"report_ref":report.report_id,"summary":"Inspected the input","checks":[],"verdict":"APPROVE"});
                db.execute("INSERT INTO task_events(task_id,event_type,assignment_ref,dedup_key,payload_json,origin,created_at)
                    VALUES ('t','worker_result',?,?,?,'native-runtime','now')",
                    (&assignment,format!("fixture-{assignment}"),result.to_string()))?;
                completion::record_result_tx(db,"t",&assignment,&result,&snapshot)?;
                db.execute("UPDATE trusted_channels SET revoked_at='now' WHERE channel_id=?",[c.channel_id])?;
                Ok(())
            })
        }).unwrap().await.unwrap().unwrap();
    }
    let step = runtime.host.advance_step(task, owner, true).await.unwrap();
    assert_eq!(step["recheck"], true, "{step}");
    runtime
        .host
        .executor
        .read(|db| {
            let count = |kind: &str| {
                db.query_row(
                    "SELECT count(*) FROM runtime_events WHERE task_id='t' AND type=?",
                    [kind],
                    |r| r.get::<_, i64>(0),
                )
            };
            assert_eq!(count("REVIEW_NOT_REQUIRED")?, 0);
            assert_eq!(count("REVIEW_STARTED")?, 1);
            assert_eq!(count("VERIFICATION_PASSED")?, 1);
            Ok(())
        })
        .unwrap()
        .await
        .unwrap()
        .unwrap();
    runtime.shutdown().await;
    drop(runtime);
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test(flavor = "current_thread")]
async fn reviewed_outcomes_offer_a_parallel_coordinator_turn_and_resume_planning() {
    use cortex_core::lifecycle::{event_tx, obstacles, review};
    let (runtime, owner, task, root) = fixture_with_routes(Arc::new(CapacityPeer)).await;
    runtime.host.executor.write(|db| {
        db.execute("INSERT INTO runtime_nodes VALUES ('t',1,'review1','worker-code-reviewer','Review','[]','[]','review','completed','review-asg',?)",
            [json!({"verdict":"REQUEST_CHANGES","report_ref":"review-report"}).to_string()])?;
        event_tx(db, "t","REVIEW_OUTCOMES_OUTSIDE_PLAN",json!({
            "obstacle":"review:1:review1","revision":1,"review":"review1","report_ref":"review-report",
            "outcomes":[{"id":"search","statement":"Complete searches","deferred":"Operations window"}]
        }))?;
        Ok(())
    }).unwrap().await.unwrap().unwrap();
    let (trigger, prompt) = runtime
        .host
        .owner_decision_turn(&task, None)
        .await
        .unwrap()
        .unwrap();
    assert!(trigger.review_outcomes);
    assert!(prompt.unwrap().contains("review-report"));
    let step = runtime
        .host
        .advance(task.clone(), owner.clone())
        .await
        .unwrap();
    assert_eq!(step["assignments"][0]["node"], "next");
    runtime
        .host
        .executor
        .write(|db| {
            assert!(obstacles::fallback_decision_tx(
                db,
                "t",
                "review:1:review1",
                "no_decision"
            )?);
            assert!(!obstacles::fallback_decision_tx(
                db,
                "t",
                "review:1:review1",
                "no_decision"
            )?);
            assert_eq!(
                review::outside_plan_decision(db, "t")?,
                Some(review::OutsidePlanDecision::Settled)
            );
            let questions: i64 = db.query_row(
                "SELECT count(*) FROM pending_questions WHERE task_id='t'",
                [],
                |r| r.get(0),
            )?;
            assert_eq!(questions, 0);
            Ok(())
        })
        .unwrap()
        .await
        .unwrap()
        .unwrap();
    runtime.shutdown().await;
    drop(runtime);
    std::fs::remove_dir_all(root).unwrap();
}

/// An owner message to a task whose only node is parked on an external-job watch has no
/// worker boundary to wait for: the driver serves it with the dedicated steering turn.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn owner_steering_reaches_a_task_parked_on_a_job_watch() {
    let (runtime, owner, task, root) = fixture_with_routes(Arc::new(CapacityPeer)).await;
    let far = chrono_free_now_ms() + 86_400_000;
    runtime
        .host
        .executor
        .write(move |db| {
            let plan = json!({"tasks":[{"id":"next","role":"worker-devops-engineer",
                "dependencies":[]}],"verification":[]});
            db.execute(
                "UPDATE runtime_tasks SET plan_json=? WHERE task_id='t'",
                [plan.to_string()],
            )?;
            cortex_core::lifecycle::event_tx(
                db,
                "t",
                "WORKER_WAIT_CHANGED",
                json!({"kind":"external_job","wait_id":"ww_parked","task_id":"t",
                    "assignment_ref":"old-work","attempt_id":"old-attempt","channel_id":"old-channel",
                    "owner_epoch":1,"engine_session_ref":"old-session","revision":1,"node_id":"next",
                    "status":"watching","watch":true,"probe_root":"/nonexistent",
                    "job":{"path":"status.jsonl","run_id":"run-1"},"last_observation":null,
                    "deadline_ms":far,"next_probe_ms":far,"overall_deadline_ms":far,
                    "parked_at_ms":far - 86_400_000}),
            )?;
            Ok(())
        })
        .unwrap()
        .await
        .unwrap()
        .unwrap();
    let step = runtime
        .host
        .advance(task.clone(), owner.clone())
        .await
        .unwrap();
    assert_eq!(step["jobWatchWait"], true, "{step}");
    runtime
        .host
        .executor
        .write(|db| {
            cortex_core::lifecycle::event_tx(
                db,
                "t",
                "USER_STEERING",
                json!({"request":"parked-steer","text":"Check the job now","delivery":"boundary"}),
            )?;
            // Pending owner input is owed by the runtime, never a wait on the watch.
            assert_eq!(
                cortex_core::lifecycle::scheduling_watchdog::registered_wait(db, "t")?,
                None
            );
            Ok(())
        })
        .unwrap()
        .await
        .unwrap()
        .unwrap();
    // The coordinator fixture offers the read-only mode a steering turn requires.
    std::fs::write(root.join("observe-owner-language"), "").unwrap();
    runtime.resume_task(task.clone(), owner.clone()).await.unwrap();
    // Within seconds, not at a boundary that never comes.
    let started = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        while !root.join("entered-orchestrator").exists() {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await;
    if started.is_err() {
        let events: Vec<(String, String)> = runtime
            .host
            .executor
            .read(|db| {
                Ok(db
                    .prepare("SELECT type,payload_json FROM runtime_events ORDER BY id DESC LIMIT 15")?
                    .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
                    .collect::<Result<Vec<_>, _>>()?)
            })
            .unwrap()
            .await
            .unwrap()
            .unwrap();
        panic!("no coordinator steering turn started for a task parked on a watch: {events:#?}");
    }
    let handed: i64 = runtime
        .host
        .executor
        .read(|db| {
            Ok(db.query_row(
                "SELECT count(*) FROM runtime_events WHERE task_id='t' AND type='STEERING_HANDED'
                 AND json_extract(payload_json,'$.request')='parked-steer'
                 AND json_type(payload_json,'$.handoff')='integer'",
                [],
                |r| r.get(0),
            )?)
        })
        .unwrap()
        .await
        .unwrap()
        .unwrap();
    assert_eq!(handed, 1);
    assert_eq!(starts(&root), ["orchestrator"]);
    runtime.shutdown().await;
    drop(runtime);
    std::fs::remove_dir_all(root).unwrap();
}

fn chrono_free_now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
}

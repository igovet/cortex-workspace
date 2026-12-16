use super::{call, planning_fixture, Runtime, Service};
use crate::{actor, native_activity};
use cortex_core::{
    channels::{self, Credential, Principal},
    ownership::OwnerEpoch,
    workspace, CoreError,
};
use cortex_engine::environment::EngineKind;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    sync::{mpsc, Arc},
    time::{Duration, Instant},
};
use tokio::{
    sync::{mpsc as async_mpsc, oneshot, watch, Barrier},
    task::JoinSet,
    time::timeout,
};

const WORKERS: usize = 4;
const CALLS: usize = 32;
const FIFTH_REQUEST: &str = "load-fifth-draft";
const FIFTH_TITLE: &str = "Draft saved during four active tasks";
const PRE_RELEASE_LIMIT: Duration = Duration::from_secs(3);
const TEST_LIMIT: Duration = Duration::from_secs(5);

struct Worker {
    task: String,
    worker: String,
    wire: String,
    credential: Credential,
}

fn draft(project: &str, request: &str, description: &str) -> Value {
    json!({"protocol":{"major":1,"minor":17},"projectId":project,"actorId":actor(),
        "requestId":request,"operation":"tasks.create","target":project,
        "expectedVersion":"0","ownerEpoch":null,
        "payload":{"description":description,"checkout":{"kind":"main"}}})
}

// This fixture seeds execution without a planner or engine. Keep its test-only
// boundary explicit because the lifecycle inventory reads each source file alone.
#[cfg(test)]
async fn four_workers(service: &Service, runtime: &Runtime, project: &str) -> Vec<Worker> {
    let executor = &runtime.host.executor;
    let mut workers = Vec::new();
    for index in 0..WORKERS {
        let receipt = service
            .workspace(draft(
                project,
                &format!("load-draft-{index}"),
                "Read project files.",
            ))
            .await
            .unwrap();
        assert_eq!(receipt["outcome"], "recorded", "{receipt}");
        let task = receipt["target"].as_str().unwrap().to_owned();
        let project_id = project.to_owned();
        let task_id = task.clone();
        let worker = format!("load-worker-{index}");
        let assignment = worker.clone();
        let wire = format!("load-wire-{index}");
        let session = wire.clone();
        let credential: Credential = executor
            .publication(move |store| {
                // Use the real start admission, then bind a worker without starting an engine.
                let started = workspace::start_native(store, &project_id, &actor(), &json!({
                    "protocol":{"major":1,"minor":17},"projectId":project_id,"actorId":actor(),
                    "requestId":format!("load-start-{index}"),"operation":"tasks.start","target":task_id,
                    "expectedVersion":receipt["entityVersion"],"ownerEpoch":null,"payload":{}
                }))?;
                let task = started["task"].as_str().unwrap();
                let owner = OwnerEpoch {
                    owner: started["owner"]["owner"].as_str().unwrap().to_owned(),
                    epoch: started["owner"]["epoch"].as_i64().unwrap(),
                };
                store.write(|db| {
                    db.execute("UPDATE runtime_tasks SET state='EXECUTING' WHERE task_id=?", [task])?;
                    db.execute(
                        "INSERT INTO runtime_nodes(task_id,revision,node_id,role,objective,dependencies_json,
                             scope_json,stage,status,assignment_ref)
                         SELECT task_id,revision,'read','worker-general','Read project files',
                             '[]','[]','execution','running',? FROM runtime_tasks WHERE task_id=?",
                        (&assignment, task),
                    )?;
                    let credential = channels::issue_tx(db, task, &owner, Principal::Worker { assignment: &assignment })?;
                    channels::bind_session_tx(db, &credential, &session)?;
                    Ok(credential)
                })
            })
            .unwrap()
            .await
            .unwrap()
            .unwrap();
        workers.push(Worker {
            task,
            worker,
            wire,
            credential,
        });
    }

    workers
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn fifth_draft_is_visible_while_four_workers_have_queued_tool_history() {
    let (_scratch, service, runtime, project) = planning_fixture("owner-draft-load").await;
    let executor = &runtime.host.executor;
    let workers = four_workers(&service, &runtime, &project).await;

    // Hold the writer between transactions so the whole load is queued before the fifth request.
    let (writer_entered, held) = oneshot::channel();
    let (release, writer_gate) = mpsc::channel();
    let writer = executor
        .publication(move |_| {
            let _ = writer_entered.send(());
            writer_gate
                .recv_timeout(Duration::from_secs(12))
                .map_err(|_| CoreError::Refused("owner_draft_load_gate_closed"))
        })
        .unwrap();
    timeout(Duration::from_secs(5), held)
        .await
        .unwrap()
        .unwrap();

    let gate = Arc::new(Barrier::new(2 * WORKERS + 1));
    let (read_ready, mut read_observed) = async_mpsc::channel(WORKERS);
    let (load_done, _) = watch::channel(false);
    let mut writes = JoinSet::new();
    let mut reads = JoinSet::new();
    for Worker {
        task,
        worker,
        wire,
        credential,
    } in workers
    {
        let (reader, reader_project, read_gate) = (service.clone(), project.clone(), gate.clone());
        let ready = read_ready.clone();
        let done = load_done.subscribe();
        reads.spawn(async move {
            read_gate.wait().await;
            let mut completed = 0;
            while completed < 3 || !*done.borrow() {
                let rows = call(
                    &reader,
                    "workers",
                    &reader_project,
                    json!({"taskIds":[task],"workerId":worker}),
                )
                .await;
                let rows = rows.as_array().unwrap();
                assert_eq!(rows.len(), 1, "{rows:?}");
                assert_eq!(rows[0]["id"], worker);
                assert_eq!(rows[0]["status"], "working");
                completed += 1;
                if completed == 1 {
                    ready.send(()).await.unwrap();
                }
            }
        });
        let (executor, write_gate) = (executor.clone(), gate.clone());
        writes.spawn(async move {
            write_gate.wait().await;
            for index in 0..CALLS {
                let id = format!("load-tool-{index}");
                for update in [
                    json!({"sessionUpdate":"tool_call","toolCallId":id,"title":"Read notes","kind":"read",
                        "status":"pending","rawInput":{"path":format!("notes/{index}.md")}}),
                    json!({"sessionUpdate":"tool_call_update","toolCallId":id,"status":"completed",
                        "rawOutput":format!("Read {wire}/{index}\n{}", "File contents\n".repeat(32))}),
                ] {
                    native_activity::record(&executor, &credential, &wire, EngineKind::Claude,
                        json!({"sessionId":wire,"update":update})).await.unwrap();
                }
                tokio::task::yield_now().await;
            }
        });
    }
    drop(read_ready);
    timeout(Duration::from_secs(5), async {
        gate.wait().await;
        while let Some(result) = writes.join_next().await {
            result.unwrap();
        }
        for _ in 0..WORKERS {
            read_observed.recv().await.expect("worker page read");
        }
    })
    .await
    .expect("four tool producers and four worker readers did not enter the load");

    let mut command = draft(
        &project,
        FIFTH_REQUEST,
        "Capture the fifth task while the workers are busy.",
    );
    command["payload"]["draftTitle"] = json!(FIFTH_TITLE);
    let last_tool_ticket = executor.submitted();
    let execution_control = runtime.controls.lock().await;
    let command_control = runtime.command_controls.lock().await;
    let start = Instant::now();
    let mut create = std::pin::pin!(service.workspace(command.clone()));
    timeout(Duration::from_secs(3), async {
        loop {
            tokio::select! {
                biased;
                outcome = &mut create => panic!("draft returned while the writer was held: {outcome:?}"),
                _ = tokio::task::yield_now() => {
                    if executor.submitted() > last_tool_ticket {
                        break;
                    }
                }
            }
        }
    }).await.expect("fifth draft did not reach the writer");
    release.send(()).unwrap();
    let receipt = timeout(Duration::from_secs(5), &mut create)
        .await
        .unwrap()
        .unwrap();
    let acknowledged = start.elapsed();
    drop(command_control);
    drop(execution_control);
    assert_eq!(receipt["requestId"], FIFTH_REQUEST);
    assert_eq!(receipt["outcome"], "recorded", "{receipt}");
    assert_eq!(receipt["entityVersion"], "1", "{receipt}");
    let fifth = receipt["target"].as_str().unwrap();
    let board = timeout(
        Duration::from_secs(5),
        call(&service, "product.board", &project, json!({})),
    )
    .await
    .unwrap();
    assert_eq!(board["tasks"][fifth]["title"], FIFTH_TITLE, "{board}");
    assert_eq!(board["tasks"].as_object().unwrap().len(), WORKERS + 1);
    let visible = start.elapsed();
    // Both clients use the combined query when the service advertises it.
    // Check the projection as well as the product metadata under live traffic.
    let combined_start = Instant::now();
    let combined = timeout(
        Duration::from_secs(5),
        service.native_board_snapshot(json!({
            "protocol":{"major":2,"mapping":2},"requestId":"load-combined-board",
            "projectId":project,"operation":"tasks.board","payload":{"id":project}
        })),
    )
    .await
    .expect("combined board timed out")
    .unwrap();
    let combined_time = combined_start.elapsed();
    assert_eq!(
        combined["boardProduct"]["tasks"][fifth]["title"],
        FIFTH_TITLE
    );
    let items = combined["projection"]["data"]["value"]["items"]
        .as_array()
        .unwrap();
    assert_eq!(
        items.iter().filter(|item| item["taskId"] == fifth).count(),
        1
    );
    load_done.send_replace(true);

    writer.await.unwrap().unwrap();
    assert_eq!(
        timeout(Duration::from_secs(5), service.workspace(command))
            .await
            .unwrap()
            .unwrap(),
        receipt
    );
    timeout(Duration::from_secs(5), async {
        while let Some(result) = reads.join_next().await {
            result.unwrap();
        }
    })
    .await
    .expect("four worker page readers did not finish");
    let bound = fifth.to_owned();
    let fence = executor
        .write(move |db| {
            let history_rows = db.query_row(
                "SELECT count(*) FROM host_updates
             WHERE json_extract(update_json,'$.toolCallId') LIKE '%:load-tool-%'",
                [],
                |row| row.get::<_, i64>(0),
            )?;
            // The transactional outbox sequence shows commit order, even if the remaining
            // tool history finished before the async owner request got its receipt.
            let workers_after_draft = db.query_row(
                "SELECT count(DISTINCT h.entity_id) FROM workspace_outbox h
             WHERE h.kind='execution_history' AND h.sequence>(
                 SELECT sequence FROM workspace_outbox
                 WHERE kind='task' AND entity_id=? AND entity_version=1)",
                [bound],
                |row| row.get::<_, i64>(0),
            )?;
            Ok((history_rows, workers_after_draft))
        })
        .unwrap();
    let (history_rows, workers_after_draft) = timeout(Duration::from_secs(5), fence)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(history_rows, (WORKERS * CALLS * 2) as i64);
    assert_eq!(
        workers_after_draft, WORKERS as i64,
        "tool history drained before the fifth draft"
    );
    eprintln!(
        "Fifth draft acknowledged in {acknowledged:?}, visible in {visible:?}. \
         Combined board query took {combined_time:?}. \
         {workers_after_draft} workers still had tool history to publish at its commit"
    );
    service.stop().await.unwrap();
}

fn tool_call(wire: &str, id: &str) -> Value {
    json!({"sessionId":wire, "update":{"sessionUpdate":"tool_call","toolCallId":id,
        "title":"Read notes","kind":"read","status":"pending"}})
}

async fn owner_progress_while_held(
    service: &Arc<Service>,
    project: &str,
    execution: String,
    holds_project_writer: bool,
    release: impl FnOnce(),
) -> (bool, bool) {
    let owner = service.clone();
    let owner_project = project.to_owned();
    let mut prompt = tokio::spawn(async move {
        owner
            .prompt_execution(
                &owner_project,
                &execution,
                "Continue with the remaining project files.",
                Some("load-owner-prompt"),
                json!([]),
            )
            .await
    });
    let owner = service.clone();
    let owner_project = project.to_owned();
    let mut fifth =
        tokio::spawn(async move {
            let mut command = draft(
                &owner_project,
                FIFTH_REQUEST,
                "Capture the fifth task while the workers are busy.",
            );
            command["payload"]["draftTitle"] = json!(FIFTH_TITLE);
            let receipt = owner.workspace(command).await?;
            let board = owner.native_board_snapshot(json!({
            "protocol":{"major":2,"mapping":2},"requestId":"load-held-board",
            "projectId":owner_project,"operation":"tasks.board","payload":{"id":owner_project}
        })).await?;
            Ok::<_, std::io::Error>((receipt, board))
        });
    let (prompt_before, fifth_before) = tokio::join!(
        timeout(PRE_RELEASE_LIMIT, &mut prompt),
        timeout(PRE_RELEASE_LIMIT, &mut fifth),
    );
    release();
    let prompt_before_release = prompt_before.is_ok();
    let fifth_before_release = fifth_before.is_ok();
    let receipt = match prompt_before {
        Ok(result) => result,
        Err(_) => timeout(TEST_LIMIT, prompt)
            .await
            .expect("owner prompt did not finish after release"),
    }
    .unwrap()
    .unwrap();
    assert_eq!(receipt["outcome"], "recorded", "{receipt}");
    let (receipt, board) = match fifth_before {
        Ok(result) => result,
        Err(_) => timeout(TEST_LIMIT, fifth)
            .await
            .expect("fifth draft and board did not finish after release"),
    }
    .unwrap()
    .unwrap();
    assert_eq!(receipt["requestId"], FIFTH_REQUEST);
    assert_eq!(receipt["outcome"], "recorded", "{receipt}");
    let id = receipt["target"].as_str().unwrap();
    assert_eq!(
        board["boardProduct"]["tasks"][id]["title"], FIFTH_TITLE,
        "{board}"
    );
    let items = board["projection"]["data"]["value"]["items"]
        .as_array()
        .unwrap();
    assert_eq!(items.len(), WORKERS + 1);
    assert_eq!(items.iter().filter(|item| item["taskId"] == id).count(), 1);
    if fifth_before_release && holds_project_writer {
        assert_eq!(board["boardProduct"]["tasks"][id]["draftPending"], true);
    }
    timeout(TEST_LIMIT, async {
        loop {
            let fresh = service
                .native_board_snapshot(json!({
                    "protocol":{"major":2,"mapping":2},"requestId":"load-materialized-board",
                    "projectId":project,"operation":"tasks.board","payload":{"id":project}
                }))
                .await
                .unwrap();
            if fresh["boardProduct"]["tasks"][id]["draftPending"] != true {
                let items = fresh["projection"]["data"]["value"]["items"]
                    .as_array()
                    .unwrap();
                assert_eq!(items.iter().filter(|item| item["taskId"] == id).count(), 1);
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("saved draft never became a materialized task");
    (prompt_before_release, fifth_before_release)
}

async fn execution_for(runtime: &Runtime, worker: &Worker) -> String {
    let task = worker.task.clone();
    runtime
        .host
        .executor
        .read(move |db| {
            Ok(db.query_row(
                "SELECT execution_id FROM workspace_tasks WHERE task_id=?",
                [task],
                |row| row.get(0),
            )?)
        })
        .unwrap()
        .await
        .unwrap()
        .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn owner_prompt_and_fifth_draft_publish_during_stalled_sql_transaction() {
    let (_scratch, service, runtime, project) = planning_fixture("owner-stalled-sql").await;
    let workers = four_workers(&service, &runtime, &project).await;
    let execution = execution_for(&runtime, &workers[1]).await;
    // Keep the accepted steering from launching an engine in this no-paid fixture.
    let controls = runtime.controls.lock().await;
    let (entered, open) = oneshot::channel();
    let (release, gate) = mpsc::channel();
    let task = workers[0].credential.display_task().to_owned();
    let transaction = runtime
        .host
        .executor
        .write(move |tx| {
            assert!(!tx.is_autocommit());
            assert_eq!(
                tx.execute(
                    "UPDATE runtime_tasks SET updated_at='stalled-transaction' WHERE task_id=?",
                    [task]
                )?,
                1
            );
            let _ = entered.send(());
            gate.recv_timeout(Duration::from_secs(12))
                .map_err(|_| CoreError::Refused("owner_sql_gate_closed"))
        })
        .unwrap();
    timeout(TEST_LIMIT, open).await.unwrap().unwrap();
    // Neither snapshot may insert a queued control ahead of the owner
    // requests while another task's transaction is stalled.
    timeout(PRE_RELEASE_LIMIT, async {
        let attachments = runtime
            .draft_attachments(project.clone(), workers[1].task.clone())
            .await
            .unwrap();
        assert_eq!(attachments, json!([]));
        let decisions = runtime
            .decisions(
                project.clone(),
                json!({"operation":"decisions.list","target":execution}),
            )
            .await
            .unwrap();
        assert_eq!(decisions["items"], json!([]));
    })
    .await
    .expect("owner snapshots waited for an unrelated write");
    let (prompt, fifth) = owner_progress_while_held(&service, &project, execution, true, || {
        release.send(()).unwrap();
    })
    .await;
    timeout(TEST_LIMIT, transaction)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    runtime.begin_stop();
    drop(controls);
    service.stop().await.unwrap();
    assert!(
        prompt && fifth,
        "while another task held an open SQL write transaction for {PRE_RELEASE_LIMIT:?},          prompt committed before release: {prompt}, fifth draft was visible before release: {fifth}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn owner_prompt_and_fifth_draft_publish_during_stalled_worker_history_file() {
    use std::os::{fd::AsRawFd, unix::fs::MetadataExt};

    let (_scratch, service, runtime, project) = planning_fixture("owner-stalled-history").await;
    let workers = four_workers(&service, &runtime, &project).await;
    let execution = execution_for(&runtime, &workers[1]).await;
    let controls = runtime.controls.lock().await;
    let Worker {
        wire, credential, ..
    } = workers.into_iter().next().unwrap();
    let executor = &runtime.host.executor;
    let identity = credential.clone();
    let (session, attempt): (String, String) = executor
        .read(move |db| {
            let channel =
                channels::authenticate(db, &identity.channel_id, identity.secret(), true)?;
            let session = db.query_row(
                "SELECT acp_session_id FROM workspace_executions WHERE runtime_task_id=?",
                [channel.task],
                |row| row.get(0),
            )?;
            Ok((session, channel.attempt))
        })
        .unwrap()
        .await
        .unwrap()
        .unwrap();
    native_activity::record(
        executor,
        &credential,
        &wire,
        EngineKind::Claude,
        tool_call(&wire, "fixture-history-seed"),
    )
    .await
    .unwrap();
    let root = executor.screen_reader().unwrap().key().directory();
    let history = root.join("history-jsonl").join(format!(
        "{:x}-{:x}.jsonl",
        Sha256::digest(session.as_bytes()),
        Sha256::digest(attempt.as_bytes())
    ));
    let lock = std::fs::File::options()
        .read(true)
        .write(true)
        .open(history)
        .unwrap();
    let published = |call: &str| {
        let display = session.clone();
        let tool = format!("{attempt}:{call}");
        executor
            .write(move |db| {
                Ok(db.query_row(
                    "SELECT count(*) FROM host_updates
                     WHERE session_id=? AND json_extract(update_json,'$.toolCallId')=?
                       AND json_extract(update_json,'$._cortexHistoryV1.position') IS NOT NULL",
                    (display, tool),
                    |row| row.get::<_, i64>(0),
                )?)
            })
            .unwrap()
    };
    // record() acknowledges admission. Fence the exact seeded update before
    // timing the next producer, and bound any transient lock contention here.
    timeout(TEST_LIMIT, async {
        let count = published("fixture-history-seed").await.unwrap().unwrap();
        assert_eq!(count, 1, "expected one published seed in the worker stream");
        loop {
            match lock.try_lock() {
                Ok(()) => break,
                Err(std::fs::TryLockError::WouldBlock) => {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                Err(std::fs::TryLockError::Error(error)) => {
                    panic!("cannot lock the seeded worker stream: {error}")
                }
            }
        }
    })
    .await
    .expect("seed publication or worker stream lock did not settle");
    let inode = lock.metadata().unwrap();
    let own_fd = lock.as_raw_fd().to_string();
    let size_before = inode.len();
    let publisher = executor.clone();
    let mut producer = tokio::spawn(async move {
        native_activity::record(
            &publisher,
            &credential,
            &wire,
            EngineKind::Claude,
            tool_call(&wire, "fixture-history-blocked"),
        )
        .await
    });
    // The blocking producer retains its independently opened descriptor while
    // trying the exclusive lock. Observe the actual inode, not queue admission.
    timeout(TEST_LIMIT, async {
        loop {
            let arrived = std::fs::read_dir("/proc/self/fd")
                .unwrap()
                .filter_map(Result::ok)
                .filter(|entry| entry.file_name().to_str() != Some(own_fd.as_str()))
                .any(|entry| std::fs::metadata(entry.path()).is_ok_and(|candidate| {
                    candidate.dev() == inode.dev() && candidate.ino() == inode.ino()
                }));
            if arrived {
                break;
            }
            tokio::select! {
                result = &mut producer => panic!("worker ended before reaching the locked stream: {result:?}"),
                _ = tokio::time::sleep(Duration::from_millis(5)) => {}
            }
        }
    })
    .await
    .expect("worker did not open the locked history file");

    let mut blocked_until_release = false;
    let (prompt, fifth) = owner_progress_while_held(&service, &project, execution, false, || {
        blocked_until_release =
            !producer.is_finished() && lock.metadata().unwrap().len() == size_before;
        drop(lock);
    })
    .await;
    timeout(TEST_LIMIT, producer)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(
        timeout(TEST_LIMIT, published("fixture-history-blocked"))
            .await
            .unwrap()
            .unwrap()
            .unwrap(),
        1
    );
    runtime.begin_stop();
    drop(controls);
    service.stop().await.unwrap();
    assert!(
        blocked_until_release,
        "the tool producer had already completed with the file held"
    );
    assert!(
        prompt && fifth,
        "while another worker's history file was locked, prompt committed before release: {prompt},          fifth draft was visible before release: {fifth}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sprint_link_waits_only_for_its_independently_recorded_draft() {
    use std::future::{poll_fn, Future};

    let (_scratch, _root, service, runtime, project, sprint, existing) =
        super::automatic_fixture("dev", "main", "main").await;
    let executor = &runtime.host.executor;
    let (entered, open) = oneshot::channel();
    let (release, gate) = mpsc::channel();
    let transaction = executor
        .write(move |tx| {
            assert_eq!(
                tx.execute(
                    "INSERT INTO tasks SELECT 'busy-task',project_root,'now' FROM workspace_projects",
                    [],
                )?,
                1
            );
            entered.send(()).unwrap();
            gate.recv_timeout(Duration::from_secs(12))
                .map_err(|_| CoreError::Refused("owner_sql_gate_closed"))
        })
        .unwrap();
    timeout(TEST_LIMIT, open).await.unwrap().unwrap();
    let command = draft(&project, "sprint-link-during-sql", "Link this saved task");
    let receipt = timeout(PRE_RELEASE_LIMIT, service.workspace(command.clone()))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(receipt["outcome"], "recorded");
    let task = receipt["target"].as_str().unwrap();
    let link = |id: &str| {
        serde_json::from_value(json!({
            "op":"product.task","projectId":project,
            "params":{"action":"sprint","taskId":id,"sprintId":sprint,"dependencies":[]}
        }))
        .unwrap()
    };

    // Hold the real link slots. A request for an established task reaches
    // them at once. The new draft must wait before taking any of those slots.
    let slots = service
        .helper
        .sprint_links
        .clone()
        .try_acquire_many_owned(4)
        .unwrap();
    let mut pending = std::pin::pin!(service.machine(link(task)));
    poll_fn(|cx| {
        assert!(pending.as_mut().poll(cx).is_pending());
        std::task::Poll::Ready(())
    })
    .await;
    let unrelated = timeout(PRE_RELEASE_LIMIT, service.machine(link(&existing[0])))
        .await
        .expect("unrelated link waited on a different draft")
        .unwrap_err();
    assert_eq!(unrelated.to_string(), "machine_busy");
    poll_fn(|cx| {
        assert!(pending.as_mut().poll(cx).is_pending());
        std::task::Poll::Ready(())
    })
    .await;
    drop(slots);
    release.send(()).unwrap();
    timeout(TEST_LIMIT, transaction)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let linked = timeout(TEST_LIMIT, &mut pending).await.unwrap().unwrap();
    assert_eq!(linked["ok"], true, "{linked}");
    assert_eq!(service.workspace(command).await.unwrap(), receipt);
    let current = super::sprint(&service, &project, &sprint).await;
    assert_eq!(
        current["taskIds"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|id| **id == task)
            .count(),
        1
    );
    service.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sprint_owner_settings_only_serialize_changes_to_the_same_execution() {
    let (_scratch, service, runtime, project) = planning_fixture("settings-fifo").await;
    let workers = four_workers(&service, &runtime, &project).await;
    let first = execution_for(&runtime, &workers[0]).await;
    let other = execution_for(&runtime, &workers[1]).await;
    let update = |execution: &str, language: &str| {
        json!({
            "action":"task_settings", "executionId":execution, "projectId":project,
            "requestId":format!("settings-{language}"),
            "settings":{"model":"fixture-model","effort":"","mode":"guarded","language":language}
        })
    };
    let writer = &runtime.host.executor;
    let (entered, open) = oneshot::channel();
    let (release, gate) = mpsc::channel();
    let held = writer
        .publication(move |_| {
            entered.send(()).unwrap();
            gate.recv_timeout(Duration::from_secs(12))
                .map_err(|_| CoreError::Refused("settings_gate_closed"))
        })
        .unwrap();
    timeout(TEST_LIMIT, open).await.unwrap().unwrap();
    let before = writer.submitted();
    let mut english = std::pin::pin!(service.control_execution(update(&first, "en")));
    let mut russian = std::pin::pin!(service.control_execution(update(&first, "ru")));
    let mut independent = std::pin::pin!(service.control_execution(update(&other, "auto")));
    let remaining = runtime.settings_slots.available_permits() - 3;
    timeout(PRE_RELEASE_LIMIT, async {
        while writer.submitted() == before {
            tokio::select! {
                result = &mut english => panic!("first setting passed the held writer: {result:?}"),
                _ = tokio::task::yield_now() => {}
            }
        }
        // Keep polling both calls until both own their bounded admission
        // slots. A second ticket must now exist for the independent execution.
        while runtime.settings_slots.available_permits() != remaining || writer.submitted() < before + 2 {
            tokio::select! {
                result = &mut russian => panic!("second setting passed the held writer: {result:?}"),
                result = &mut independent => panic!("independent setting passed the held writer: {result:?}"),
                _ = tokio::task::yield_now() => {}
            }
        }
    })
    .await
    .expect("unrelated settings shared a serial queue");
    assert_eq!(writer.submitted(), before + 2);
    release.send(()).unwrap();
    held.await.unwrap().unwrap();
    let (a, b, c) = timeout(TEST_LIMIT, async {
        tokio::join!(&mut english, &mut russian, &mut independent)
    })
    .await
    .unwrap();
    for result in [a, b, c] {
        assert_eq!(result.unwrap()["outcome"], "recorded");
    }
    let languages = writer
        .read(move |db| {
            let mut query = db.prepare(
                "SELECT json_extract(e.payload_json,'$.settings.language')
            FROM runtime_events e JOIN workspace_executions w ON w.runtime_task_id=e.task_id
            WHERE w.execution_id=? AND e.type='NATIVE_TASK_SETTINGS' ORDER BY e.id",
            )?;
            let rows = query.query_map([first], |row| row.get::<_, String>(0))?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        })
        .unwrap()
        .await
        .unwrap()
        .unwrap();
    assert_eq!(languages, ["en", "ru"]);
    service.stop().await.unwrap();
}

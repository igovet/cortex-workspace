use super::*;
use crate::{
    store::{executor::StoreExecutor, journal::tests::Scratch},
    ProjectKey, StoreChannel,
};
use serde_json::json;

fn fixture() -> CoreResult<(Scratch, ProjectKey, StoreExecutor)> {
    let scratch = Scratch::new();
    let key = ProjectKey::new(scratch.0.canonicalize()?, StoreChannel::Dev)?;
    let writer = StoreExecutor::open_workspace(key.clone())?;
    let checkout = key.checkout_root().to_string_lossy().into_owned();
    writer
        .write(move |db| {
            db.execute(
                "INSERT INTO workspace_projects VALUES ('p',?,'owner','now',1)",
                [checkout],
            )?;
            Ok(())
        })?
        .blocking_recv()
        .unwrap()?;
    Ok((scratch, key, writer))
}

fn create(id: &str) -> Value {
    json!({"protocol":{"major":1,"minor":17},"requestId":id,"projectId":"p","actorId":"owner",
        "operation":"tasks.create","target":"p","expectedVersion":"0","ownerEpoch":null,
        "payload":{"description":"Read notes.","checkout":{"kind":"main"}}})
}

// Stop between the file commit and the SQL projection, then again between
// projection and retirement. Both opens use the real workspace startup.
#[test]
fn durable_draft_reconciles_both_interruption_points() -> CoreResult<()> {
    let (_scratch, key, writer) = fixture()?;
    let first = create("first");
    let second = create("second");
    let reader = writer.screen_reader().unwrap();
    let save = |request: &Value, order| {
        claimed(
            &reader,
            None,
            order,
            |store| draft(store, "p", "owner", request, |_| {}),
            || {},
        )
    };
    let mut invalid = create("invalid");
    invalid["payload"]["description"] = json!(" ");
    assert_eq!(
        save(&invalid, 0).unwrap_err().code(),
        "description_required"
    );
    let dir = reader.key().directory().join(DIR);
    assert!(!path(&dir, "p", "owner", &invalid, false)?.exists());
    let receipt = save(&first, 1)?;
    assert_eq!(save(&first, 2)?, receipt);
    let mut changed = first.clone();
    changed["payload"]["description"] = json!("Something else");
    assert_eq!(save(&changed, 3)?["outcome"], "payload_conflict");
    let next = save(&second, 4)?;
    let file = path(&dir, "p", "owner", &first, false)?;
    // The first acknowledgement was lost after SQL commit. Leave the file
    // intact, as with a process exit before directory cleanup.
    writer
        .publication(move |store| load(&file)?.materialize(store))?
        .blocking_recv()
        .unwrap()?;
    drop(reader);
    drop(writer);
    for _ in 0..2 {
        let writer = StoreExecutor::open_workspace(key.clone())?;
        let ids = writer
            .read(|db| {
                let mut query =
                    db.prepare("SELECT task_id FROM workspace_tasks ORDER BY sequence")?;
                let rows = query.query_map([], |r| r.get::<_, String>(0))?;
                Ok(rows.collect::<Result<Vec<_>, _>>()?)
            })?
            .blocking_recv()
            .unwrap()?;
        assert_eq!(json!(ids), json!([receipt["target"], next["target"]]));
        let first = first.clone();
        let replay = writer
            .publication(move |store| workspace::create_draft(store, "p", "owner", &first))?
            .blocking_recv()
            .unwrap()?;
        assert!(!replay.fresh);
        assert_eq!(replay.receipt, receipt);
        assert_eq!(fs::read_dir(&dir)?.count(), 1);
    }
    Ok(())
}

#[test]
fn truncated_claim_blocks_recovery_without_acknowledgement() -> CoreResult<()> {
    let (_scratch, key, writer) = fixture()?;
    let request = create("truncated");
    let reader = writer.screen_reader().unwrap();
    claimed(
        &reader,
        None,
        1,
        |store| draft(store, "p", "owner", &request, |_| {}),
        || {},
    )?;
    let file = path(
        &reader.key().directory().join(DIR),
        "p",
        "owner",
        &request,
        false,
    )?;
    let handle = locks::open_private(&file, false, false)?;
    handle.set_len(handle.metadata()?.len() - 1)?;
    handle.sync_all()?;
    drop(handle);
    drop(reader);
    drop(writer);
    assert!(matches!(
        StoreExecutor::open_workspace(key),
        Err(CoreError::Refused("invalid_owner_command"))
    ));
    assert!(file.exists());
    Ok(())
}

fn active(writer: &StoreExecutor) -> CoreResult<(String, String)> {
    writer
        .publication(|store| {
            let draft = workspace::create_draft(store, "p", "owner", &create("active"))?;
            let start = workspace::start_native(
                store,
                "p",
                "owner",
                &json!({
                    "protocol":{"major":1,"minor":17},"projectId":"p","actorId":"owner",
                    "requestId":"start","operation":"tasks.start","target":draft.receipt["target"],
                    "expectedVersion":"1","ownerEpoch":null,"payload":{}
                }),
            )?;
            let task = start["task"].as_str().unwrap();
            store.write(|db| {
                db.execute(
                    "UPDATE runtime_tasks SET state='EXECUTING' WHERE task_id=?",
                    [task],
                )?;
                Ok(())
            })?;
            Ok((
                task.to_owned(),
                start["receipt"]["target"].as_str().unwrap().to_owned(),
            ))
        })?
        .blocking_recv()
        .unwrap()
}

#[test]
fn owner_draft_lost_ack_retries_once_after_executor_restart() -> CoreResult<()> {
    use std::{future::Future, sync::mpsc, task::Context};

    let (_scratch, key, writer) = fixture()?;
    let (task, _) = active(&writer)?;
    let (entered, ready) = mpsc::channel();
    let (release, stalled) = mpsc::channel();
    let transaction = writer.write(move |db| {
        assert_eq!(
            db.execute(
                "UPDATE runtime_tasks SET updated_at='stalled' WHERE task_id=?",
                [task],
            )?,
            1
        );
        entered.send(()).unwrap();
        stalled
            .recv_timeout(Duration::from_secs(15))
            .map_err(|_| CoreError::Refused("writer_gate_closed"))
    })?;
    ready.recv_timeout(Duration::from_secs(5)).unwrap();

    // Queue a gate on each FIFO reader. Dropping the public future after
    // submission now closes the real response channel before the file commit.
    let mut gates = Vec::new();
    for _ in 0..4 {
        let (open, gate) = mpsc::channel();
        let done = writer.read_store(move |_| {
            gate.recv_timeout(Duration::from_secs(5))
                .map_err(|_| CoreError::Refused("reader_gate_closed"))
        })?;
        gates.push((open, done));
    }
    let request = create("lost-ack");
    let mut submit =
        Box::pin(writer.create_owner_draft("p".into(), "owner".into(), request.clone()));
    assert!(submit
        .as_mut()
        .poll(&mut Context::from_waker(std::task::Waker::noop()))
        .is_pending());
    drop(submit);
    for (open, done) in gates {
        open.send(()).unwrap();
        done.blocking_recv().unwrap()?;
    }
    // A second pass fences publication, without issuing a duplicate command.
    for _ in 0..4 {
        writer.read_store(|_| Ok(()))?.blocking_recv().unwrap()?;
    }
    let file = path(&key.directory().join(DIR), "p", "owner", &request, false)?;
    let original = load(&file)?;
    assert_eq!(original.request, request);
    assert_eq!(original.receipt["outcome"], "recorded");
    release.send(()).unwrap();
    transaction.blocking_recv().unwrap()?;
    drop(writer);

    let writer = StoreExecutor::open_workspace(key)?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()?;
    let retry = runtime.block_on(writer.create_owner_draft("p".into(), "owner".into(), request))?;
    assert_eq!(retry, original.receipt);
    assert!(!file.try_exists()?);
    writer
        .read(move |db| {
            let (count, id, created): (i64, String, String) = db.query_row(
                "SELECT count(*), min(task_id), min(created_at) FROM workspace_tasks
             WHERE project_id='p' AND execution_id IS NULL",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )?;
            assert_eq!(count, 1);
            assert_eq!(id, original.task);
            assert_eq!(created, original.created_at()?);
            Ok(())
        })?
        .blocking_recv()
        .unwrap()
}

#[test]
fn saved_prompt_order_replay_and_stale_quarantine() -> CoreResult<()> {
    for stale in [false, true] {
        let (_scratch, key, writer) = fixture()?;
        let (task, execution) = active(&writer)?;
        let prompt = |id: &str| {
            json!({"projectId":"p","executionId":execution,"action":"prompt",
            "requestId":id,"text":format!("Continue {id}"),"attachments":[]})
        };
        let reader = writer.screen_reader().unwrap();
        for (order, id) in [(0, "two"), (1, "one")] {
            let request = prompt(id);
            let (_, receipt) = claimed(
                &reader,
                Some(task.clone()),
                order,
                |store| admit_prompt(store, "p", "owner", &request),
                || {},
            )?
            .unwrap();
            assert_eq!(
                pending_prompt(&reader, "p", "owner", &request)?,
                Some(receipt)
            );
        }
        let mut changed = prompt("one");
        changed["text"] = json!("Other text");
        assert_eq!(
            pending_prompt(&reader, "p", "owner", &changed)
                .unwrap_err()
                .code(),
            "payload_conflict"
        );
        if stale {
            let task = task.clone();
            writer
                .write(move |db| {
                    db.execute(
                        "UPDATE runtime_tasks SET state='PAUSED' WHERE task_id=?",
                        [task],
                    )?;
                    Ok(())
                })?
                .blocking_recv()
                .unwrap()?;
        }
        drop(reader);
        drop(writer);
        for _ in 0..2 {
            let writer = StoreExecutor::open_workspace(key.clone())?;
            let reader = writer.screen_reader().unwrap();
            let requests = reader.read(|db| {
                let mut query = db.prepare(
                    "SELECT json_extract(payload_json,'$.request')
                    FROM runtime_events WHERE task_id=? AND type='USER_STEERING' ORDER BY id",
                )?;
                let rows = query.query_map([&task], |r| r.get::<_, String>(0))?;
                Ok(rows.collect::<Result<Vec<_>, _>>()?)
            })?;
            if stale {
                assert!(requests.is_empty());
                assert_eq!(
                    pending_prompt(&reader, "p", "owner", &prompt("one"))
                        .unwrap_err()
                        .code(),
                    "stale_owner_prompt"
                );
                assert_eq!(
                    pending_prompt(&reader, "p", "owner", &changed)
                        .unwrap_err()
                        .code(),
                    "payload_conflict"
                );
            } else {
                assert_eq!(requests, ["two", "one"]);
                assert_eq!(
                    control::replay(&reader, "p", "owner", &prompt("one"))?.unwrap()["outcome"],
                    "recorded"
                );
            }
        }
    }
    Ok(())
}

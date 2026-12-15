//! Look ahead among task-local transcripts and standalone drafts. Each parked job
//! keeps its admission permit, so the existing queue bounds cover this buffer.
use super::{live, Deferred, Item, Prepare, Store, TranscriptTarget, Work};
use crate::CoreResult;
use std::{
    collections::{HashSet, VecDeque},
    sync::mpsc::{Receiver, RecvTimeoutError},
    time::{Duration, Instant},
};

#[derive(Default)]
pub(super) struct Queue {
    pub(super) items: VecDeque<Item>,
    high: u64,
}

impl Queue {
    // Keep the display cutoff at the oldest unfinished ticket even if a
    // later peer is already complete. Rejoin the FIFO when the gap closes.
    pub(super) fn dispatched(&mut self, deferred: &Deferred, ticket: u64) {
        self.high = self.high.max(ticket);
        let mut state = deferred.lock();
        if let Some(index) = state.ordered_tickets.iter().position(|&id| id == ticket) {
            state.ordered_tickets.remove(index);
        }
        if self
            .items
            .front()
            .is_none_or(|item| matches!(item, Item::Job(next, ..) if *next > self.high))
        {
            state.dispatched = self.high;
        }
    }

    pub(super) fn select(
        &mut self,
        first: Item,
        recv: &Receiver<Item>,
        deferred: &Deferred,
        store: &Store,
        live: &mut live::Buffer,
    ) -> CoreResult<Item> {
        let Item::Job(ticket, _, Work::Transcript(target, _), _) = &first else {
            return Ok(first);
        };
        let ticket = *ticket;
        if !live.active() && !deferred.lock().task_before(ticket) {
            return Ok(first);
        }
        if !eligible(deferred, ticket, target, live) {
            return Ok(first);
        }
        let Some(head) = target.resolve(store)? else {
            return Ok(first);
        };
        if !live.appending(&head) && !has_live(deferred, &head, ticket) {
            return Ok(first);
        }
        self.items.push_front(first);
        let mut touched = HashSet::from([head.clone()]);
        live.include_tasks(&mut touched);
        // Every display that may leave its queue during this window already
        // has a ticket. Reserve those tasks before the first row is removed.
        touched.extend(
            deferred
                .lock()
                .displays
                .iter()
                .filter(|q| q[0].0 < ticket)
                .filter_map(|q| q[0].2.task.clone()),
        );
        // The first task is reserved by this window, just as when it is
        // published. No other parked ticket is treated as dispatched.
        self.high = self.high.max(ticket);
        deferred.lock().dispatched = if self.items.len() == 1 {
            self.high
        } else {
            ticket
        };
        let index = deferred.admission.during(store, Some(touched), || {
            let mut candidates = vec![(0, ticket, head.clone())];
            let mut seen = HashSet::from([head]);
            let mut scanned = 1;
            let mut fenced = false;
            let mut next_slice = Instant::now();
            loop {
                live.collect(false)?;
                for (index, ticket, task) in &candidates {
                    if ready(deferred, store, live, task, *ticket)? {
                        return Ok(*index);
                    }
                }
                // There may never be another transcript request. Keep
                // servicing already-due display rows up to this head ticket,
                // including when a later shared operation has been parked.
                if Instant::now() >= next_slice {
                    if live.due() == Some(Duration::ZERO) {
                        live.publish(store, false)?;
                    }
                    if deferred.due_in() == Some(Duration::ZERO) {
                        let rows = deferred.take_independent(Some(ticket), live);
                        if !rows.is_empty() {
                            live.drain_workspace(deferred, store, rows)?;
                        }
                    }
                    next_slice = Instant::now() + live::APPEND_POLL;
                }
                // A fence stops lookahead, but earlier peers can still finish
                // in either order. Never pull a later ticket across it.
                if fenced {
                    std::thread::sleep(live::APPEND_POLL);
                    continue;
                }
                if scanned == self.items.len() {
                    match recv.recv_timeout(live::APPEND_POLL) {
                        Ok(Item::Wake) => {
                            deferred.lock().wake_queued = false;
                            continue;
                        }
                        Ok(item) => self.items.push_back(item),
                        Err(RecvTimeoutError::Timeout) => continue,
                        Err(RecvTimeoutError::Disconnected) => {
                            fenced = true;
                            continue;
                        }
                    }
                }
                let index = scanned;
                scanned += 1;
                // A plain draft has no existing transcript. Starts and
                // release drafts use Store and remain hard barriers.
                if let Item::Job(ticket, _, Work::Draft(_), _) = &self.items[index] {
                    if deferred
                        .lock()
                        .pending
                        .first()
                        .is_none_or(|p| p.0 >= *ticket)
                    {
                        return Ok(index);
                    }
                    fenced = true;
                    continue;
                }
                let Item::Job(ticket, _, Work::Transcript(target, _), _) = &self.items[index]
                else {
                    fenced = true;
                    continue;
                };
                if !eligible(deferred, *ticket, target, live) {
                    fenced = true;
                    continue;
                }
                let Some(task) = target.resolve(store)? else {
                    fenced = true;
                    continue;
                };
                if seen.insert(task.clone()) {
                    candidates.push((index, *ticket, task));
                }
            }
        })?;
        Ok(self.items.remove(index).unwrap())
    }
}

fn eligible(
    deferred: &Deferred,
    ticket: u64,
    target: &TranscriptTarget,
    live: &live::Buffer,
) -> bool {
    let state = deferred.lock();
    (!matches!(target, TranscriptTarget::Prompt(_))
        || live.due().is_some()
        || state.task_before(ticket))
        && state.pending.first().is_none_or(|p| p.0 >= ticket)
}

fn has_live(deferred: &Deferred, task: &str, ticket: u64) -> bool {
    deferred.lock().displays.iter().any(|q| {
        q[0].2.task.as_deref() == Some(task)
            && q.iter()
                .take_while(|row| row.0 < ticket)
                .any(|row| matches!(row.2.prepare, Some(Prepare::Live(_))))
    })
}

// A queued message can block just as long as an already running append.
// Stage it in the same bounded append pool before calling publish_task.
fn ready(
    deferred: &Deferred,
    store: &Store,
    live: &mut live::Buffer,
    task: &str,
    ticket: u64,
) -> CoreResult<bool> {
    while !live.appending(task) {
        if !has_live(deferred, task, ticket) {
            return Ok(true);
        }
        if live.slots() == 0 {
            return Ok(false);
        }
        live.publish_task(store, task)?;
        let rows = {
            let mut state = deferred.lock();
            let queue = state
                .displays
                .iter()
                .find(|q| q[0].2.task.as_deref() == Some(task))
                .unwrap();
            let boundary = queue
                .iter()
                .find(|row| matches!(row.2.prepare, Some(Prepare::Live(_))))
                .unwrap()
                .0;
            let through = if boundary == queue[0].0 {
                boundary + 1
            } else {
                boundary
            };
            state.take_prompt_rows(task, through)
        };
        if rows[0]
            .prepare
            .as_ref()
            .is_some_and(|p| matches!(p, Prepare::Live(_)))
        {
            live.drain_workspace(deferred, store, rows)?;
        } else {
            deferred.commit_rows(store, rows)?;
        }
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use crate::{
        store::{
            executor::{LiveTarget, StoreExecutor},
            journal::{stream, tests::Scratch},
            ProjectKey, StoreChannel,
        },
        CoreResult,
    };
    use std::{
        fs,
        os::unix::fs::{DirBuilderExt, OpenOptionsExt},
        sync::mpsc,
        time::Duration,
    };

    #[test]
    fn parked_steering_allows_peer_receipts_until_ordered_fence() -> CoreResult<()> {
        let scratch = Scratch::new();
        let key = ProjectKey::new(scratch.0.canonicalize()?, StoreChannel::Dev)?;
        let executor = StoreExecutor::open_workspace(key.clone())?;
        let root = key.checkout_root().to_string_lossy().into_owned();
        executor.write(move |tx| {
            tx.execute("INSERT INTO workspace_projects VALUES ('p',?,'owner','now',1)", [&root])?;
            for id in ["blocked", "peer", "tools"] {
                tx.execute("INSERT INTO tasks VALUES (?, ?, 'now')", (id, &root))?;
                tx.execute("INSERT INTO acp_host_sessions VALUES (?1,?2,?1,'{}','{}','[]','now',NULL)", (id, &root))?;
            }
            tx.execute("INSERT INTO workspace_tasks(task_id,project_id,description,execution_id,created_at)
                        VALUES ('card','p','peer','exec','now')", [])?;
            tx.execute("INSERT INTO workspace_executions VALUES ('exec','card','peer','peer',1,1,'now')", [])?;
            Ok(())
        })?.blocking_recv().unwrap()?;
        let dir = key.directory().join("history-jsonl");
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&dir)?;
        let lock = fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(dir.join(format!("{}.jsonl", stream::name("blocked"))))?;
        lock.lock()?;
        let limit = Duration::from_secs(5);
        let (entered, started) = mpsc::channel();
        executor.write_live(
            "blocked",
            "message".into(),
            move || {
                entered.send(()).unwrap();
                "first".into()
            },
            |_| {
                Ok(vec![LiveTarget {
                    session: "blocked".into(),
                    seq: 0,
                    message_id: "message".into(),
                }])
            },
            |_| panic!("unexpected fallback"),
        )?;
        started.recv_timeout(limit).unwrap();
        let reply = |task: &'static str, seq: i64| {
            executor.write_steering_reply(task.into(), move |tx| {
                let count: i64 = tx.query_row(
                    "SELECT count(*) FROM host_transcript WHERE session_id=?",
                    [task],
                    |row| row.get(0),
                )?;
                assert_eq!(count, seq);
                tx.execute(
                    "INSERT INTO host_transcript(session_id,seq,kind,text,created_at)
                     VALUES (?,?,'user_message','reply','now')",
                    (task, seq),
                )?;
                Ok(seq)
            })
        };
        // Park a short task-local publication so both tool rows are queued
        // when the writer starts waiting for the locked history file.
        let (entered, waiting) = mpsc::channel();
        let (release, gate) = mpsc::channel();
        let held = executor.write_steering_reply("peer".into(), move |_| {
            entered.send(()).unwrap();
            gate.recv_timeout(limit).unwrap();
            Ok(())
        })?;
        waiting.recv_timeout(limit).unwrap();
        let (reported, observed) = mpsc::channel();
        let display = |seq: i64| {
            let reported = reported.clone();
            executor.write_display("tools", move |tx| {
                tx.execute(
                    "INSERT INTO host_updates VALUES ('tools',?1,?2,'now')",
                    (seq, r#"{"sessionUpdate":"tool_call","toolCallId":"tool"}"#),
                )?;
                reported.send(seq).unwrap();
                Ok(())
            })
        };
        display(0)?;
        let mut first = reply("blocked", 1)?;
        let mut second = reply("blocked", 2)?;
        display(1)?;
        release.send(()).unwrap();
        held.blocking_recv().unwrap()?;
        assert_eq!(observed.recv_timeout(limit).unwrap(), 0);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()?;
        runtime.block_on(async {
            let draft = serde_json::json!({"protocol":{"major":1,"minor":17},"requestId":"parked-draft",
                "projectId":"p","actorId":"owner","operation":"tasks.create","target":"p",
                "expectedVersion":"0","ownerEpoch":null,
                "payload":{"description":"Owner draft","checkout":{"kind":"main"}}});
            let create = || executor.create_owner_draft("p".into(), "owner".into(), draft.clone());
            let receipt = tokio::time::timeout(limit, create()).await.expect("draft stalled")?;
            assert_eq!(receipt["outcome"], "recorded");
            assert_eq!(tokio::time::timeout(limit, create()).await.unwrap()?, receipt);
            let prompt = executor.prompt_publication("exec".into(), |store| store.write(|tx| {
                tx.execute("INSERT INTO host_transcript(session_id,seq,kind,text,created_at)
                            VALUES ('peer',0,'user_message','prompt','now')", [])?;
                Ok(())
            }));
            tokio::time::timeout(limit, prompt).await.expect("prompt stalled")
        })?;
        let peer = reply("peer", 1)?;
        let mut fence = executor.write(|tx| {
            Ok(
                tx.query_row("SELECT count(*) FROM host_transcript", [], |row| {
                    row.get::<_, i64>(0)
                })?,
            )
        })?;
        let mut later = reply("peer", 2)?;
        runtime.block_on(async {
            let result = tokio::time::timeout(limit, peer)
                .await
                .expect("peer waited on blocked response")
                .unwrap()?;
            assert_eq!(result, 1);
            let tool_count = executor
                .read(|db| {
                    Ok(db.query_row(
                        "SELECT count(*) FROM host_updates WHERE session_id='tools'",
                        [],
                        |row| row.get::<_, i64>(0),
                    )?)
                })?
                .await
                .unwrap()?;
            assert_eq!(tool_count, 1);
            assert!(observed.try_recv().is_err());
            for job in [&mut first, &mut second, &mut fence, &mut later] {
                assert!(matches!(
                    job.try_recv(),
                    Err(tokio::sync::oneshot::error::TryRecvError::Empty)
                ));
            }
            drop(lock);
            let remaining =
                tokio::time::timeout(limit, async { tokio::join!(first, second, fence, later) })
                    .await
                    .unwrap();
            assert_eq!(remaining.0.unwrap()?, 1);
            assert_eq!(remaining.1.unwrap()?, 2);
            assert_eq!(remaining.2.unwrap()?, 5);
            assert_eq!(remaining.3.unwrap()?, 2);
            assert_eq!(observed.recv_timeout(limit).unwrap(), 1);
            Ok(())
        })
    }
}

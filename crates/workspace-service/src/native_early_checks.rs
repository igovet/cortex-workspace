//! Cheap checks while a worker is still working in its copy.
//!
//! After the files of a worker's checkout have stopped changing for a debounce
//! interval, the runtime runs the cheap check of each touched unit (`cargo check -p
//! <crate>`, `npm --prefix <dir> run typecheck`; see
//! [`crate::native_check_selection::derive_fast`]) in a separate, confined process
//! of its own, never in the worker's session or commands. A new change cancels the
//! run in flight and restarts the debounce. At most `slots` early checks run at
//! once, and each launch still passes the verification launch admission (memory
//! pressure wait, budgeted slice, low CPU weight). A failure reaches the worker as a
//! runtime note in its next prompt, once per distinct output. A check that did
//! not run (no cheap check known, timeout, cancelled) is reported as
//! not run, never as passed. Early checks never satisfy verification: the full
//! required suite still runs once at the end of the task.
use crate::native_check_selection::{derive_fast, select, FastCheck, Phase};
use cortex_core::{
    channels::{self, Credential},
    store::executor::StoreExecutor,
};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    future::Future,
    path::{Path, PathBuf},
    pin::Pin,
    sync::{Arc, Mutex, OnceLock},
    time::Duration,
};
use tokio::sync::{watch, Semaphore};

/// Quiet interval after the last file change before checks start.
pub(crate) const DEBOUNCE: Duration = Duration::from_secs(8);
/// How often a watched checkout is swept for changes.
pub(crate) const POLL: Duration = Duration::from_secs(3);
/// Early checks running at once, across all tasks of the service.
pub(crate) const SLOTS: usize = 1;
/// One early check never runs longer than this.
const DEADLINE: Duration = Duration::from_secs(600);
const TAIL: usize = 4000;
const CHANGED_LIMIT: usize = 5000;

/// A checkout sweep observes every edit, including another task's. Only an
/// execution writer can act on its failures. Use the channel's write policy
/// even when the engine itself is restricted to writes through Cortex tools.
pub(crate) fn writer_assignment(i: &cortex_core::channels::Identity) -> Option<&str> {
    if i.stage.as_deref() != Some("execution") || crate::native_engine_policy::read_only(i) {
        return None;
    }
    i.assignment.as_deref()
}

#[derive(Clone)]
pub(crate) struct Writer {
    pub(crate) assignment: String,
    credential: Credential,
}

pub(crate) struct Batch {
    pub(crate) text: String,
    units: Vec<(String, String)>,
}

impl Writer {
    pub(crate) fn batch(&self) -> Option<Batch> {
        shared().batch(&self.assignment, &self.credential.channel_id)
    }

    pub(crate) fn acknowledge(&self, batch: Batch) {
        shared().acknowledge(&self.assignment, &self.credential.channel_id, batch);
    }

    pub(crate) fn new(assignment: &str, credential: Credential) -> Self {
        Self {
            assignment: assignment.to_owned(),
            credential,
        }
    }

    /// Grants can arrive mid-turn. Read the current channel and effective scope
    /// together on each nonempty sweep. Missing authority never widens scope.
    async fn scope(&self, executor: &StoreExecutor) -> Option<Vec<String>> {
        let c = self.credential.clone();
        executor
            .read_store(move |store| {
                store.read_transaction(|db| {
                    let i = channels::authenticate(db, &c.channel_id, c.secret(), true)?;
                    crate::native_project::effective_write_scope(db, &i)
                })
            })
            .ok()?
            .await
            .ok()?
            .ok()
    }
}

/// Where a task's worker edits: the physical checkout and, for a linked worktree,
/// the logical project root.
#[derive(Clone, Debug)]
pub(crate) struct Target {
    pub(crate) root: PathBuf,
    pub(crate) logical: Option<PathBuf>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Outcome {
    Passed,
    Failed(String),
    NotRun(&'static str),
}

pub(crate) type Fut<T> = Pin<Box<dyn Future<Output = T> + Send>>;

pub(crate) trait Runner: Send + Sync + 'static {
    /// Run one check; stop promptly when `cancel` turns true (or its sender drops).
    fn run(&self, target: Target, check: FastCheck, cancel: watch::Receiver<bool>) -> Fut<Outcome>;
}

/// Runs the check through the confined, budgeted verification launcher.
pub(crate) struct ConfinedRunner;

fn tail(text: &str) -> String {
    let start = text.len().saturating_sub(TAIL);
    let start = (start..text.len())
        .find(|i| text.is_char_boundary(*i))
        .unwrap_or(text.len());
    text[start..].to_owned()
}

impl Runner for ConfinedRunner {
    fn run(
        &self,
        target: Target,
        check: FastCheck,
        mut cancel: watch::Receiver<bool>,
    ) -> Fut<Outcome> {
        Box::pin(async move {
            let (stop, inner) = watch::channel(false);
            // A cargo check builds in its copy's persistent early-check target below
            // the project's cache (bounded by its eviction), never in the worker's
            // own `target`; without one it falls back to a cold private target.
            let base = target
                .logical
                .clone()
                .unwrap_or_else(|| target.root.clone());
            let cargo = check
                .argv
                .first()
                .is_some_and(|p| p.rsplit('/').next() == Some("cargo"));
            let early = if cargo {
                let (b, c) = (base.clone(), target.root.clone());
                tokio::task::spawn_blocking(move || crate::native_build_cache::early_target(&b, &c))
                    .await
                    .ok()
                    .flatten()
            } else {
                None
            };
            let call = crate::native_effects::verify_early(
                target.root,
                target.logical,
                &check.argv,
                early.clone(),
                inner,
                DEADLINE,
            );
            tokio::pin!(call);
            let mut why = None;
            let result = tokio::select! {
                biased;
                _ = async { let _ = cancel.wait_for(|cancelled| *cancelled).await; } => {
                    why = Some("cancelled");
                    stop.send_replace(true);
                    (&mut call).await
                }
                r = &mut call => r,
            };
            if early.is_some() {
                let _ =
                    tokio::task::spawn_blocking(move || crate::native_build_cache::bound(&base))
                        .await;
            }
            if let Some(why) = why {
                return Outcome::NotRun(why);
            }
            let Ok(receipt) = result else {
                return Outcome::NotRun("early_check_unavailable");
            };
            let seen = &receipt["observation"];
            if seen["complete"] != true {
                return Outcome::NotRun(match seen["failure"].as_str() {
                    Some("command_out_of_memory") => "command_out_of_memory",
                    Some("command_timeout") => "timed_out",
                    _ => "environment_incomplete",
                });
            }
            if seen["exit_code"] == 0 {
                return Outcome::Passed;
            }
            let text = format!(
                "{}\n{}",
                seen["stderr"].as_str().unwrap_or_default(),
                seen["stdout"].as_str().unwrap_or_default()
            );
            Outcome::Failed(tail(text.trim()))
        })
    }
}

/// Index freshness belongs to the physical checkout and survives replacement
/// of the worker that currently receives early check results.
#[derive(Default)]
struct CheckoutChanges {
    generation: u64,
    last_write: BTreeMap<String, u64>,
}

struct AssignmentState {
    target: Target,
    channel: String,
    pending: BTreeSet<String>,
    /// In-scope changes only (bounded).
    changed: BTreeSet<String>,
    /// The plan's declared verification commands.
    declared: Vec<Vec<String>>,
    generation: u64,
    cancel: watch::Sender<bool>,
    /// Latest result per unit.
    results: BTreeMap<String, Value>,
    /// Unconfirmed failures, coalesced by unit until a worker prompt returns.
    notes: BTreeMap<String, String>,
    /// Digest of the failure last delivered per unit.
    delivered: BTreeMap<String, String>,
}

struct Inner {
    runner: Arc<dyn Runner>,
    slots: Arc<Semaphore>,
    debounce: Duration,
    state: Mutex<BTreeMap<String, AssignmentState>>,
    checkouts: Mutex<BTreeMap<String, BTreeMap<PathBuf, CheckoutChanges>>>,
}

#[derive(Clone)]
pub(crate) struct EarlyChecks(Arc<Inner>);

/// The service's one scheduler.
pub(crate) fn shared() -> &'static EarlyChecks {
    static SHARED: OnceLock<EarlyChecks> = OnceLock::new();
    SHARED.get_or_init(|| EarlyChecks::new(Arc::new(ConfinedRunner), DEBOUNCE, SLOTS))
}

pub(crate) fn note_text(unit: &str, argv: &[String], output: &str) -> String {
    format!(
        "Runtime early check failed for {unit} (`{}`). This is an early signal from the runtime, \
         not the final verification and not a review. Fix it within your scope before you submit \
         your result; final verification runs the accepted plan's checks.\n{output}",
        argv.join(" ")
    )
}

impl EarlyChecks {
    pub(crate) fn new(runner: Arc<dyn Runner>, debounce: Duration, slots: usize) -> Self {
        Self(Arc::new(Inner {
            runner,
            slots: Arc::new(Semaphore::new(slots.max(1))),
            debounce,
            state: Mutex::new(BTreeMap::new()),
            checkouts: Mutex::default(),
        }))
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, BTreeMap<String, AssignmentState>> {
        self.0.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    #[cfg(test)]
    pub(crate) fn register(&self, assignment: &str, target: Target, declared: Vec<Vec<String>>) {
        self.register_channel(assignment, assignment, target, declared);
    }

    fn register_channel(
        &self,
        assignment: &str,
        channel: &str,
        target: Target,
        declared: Vec<Vec<String>>,
    ) {
        let mut map = self.lock();
        let generation = map
            .remove(assignment)
            .map(|previous| previous.generation + 1)
            .unwrap_or_default();
        map.insert(
            assignment.to_owned(),
            AssignmentState {
                target,
                channel: channel.to_owned(),
                pending: BTreeSet::new(),
                changed: BTreeSet::new(),
                declared,
                generation,
                cancel: watch::channel(false).0,
                results: BTreeMap::new(),
                notes: BTreeMap::new(),
                delivered: BTreeMap::new(),
            },
        );
    }

    #[cfg(test)]
    pub(crate) fn stop(&self, assignment: &str) {
        self.stop_channel(assignment, assignment);
    }

    /// Keep the review report, but release the channel and cancel its checks.
    fn stop_channel(&self, assignment: &str, channel: &str) {
        if let Some(state) = self
            .lock()
            .get_mut(assignment)
            .filter(|s| s.channel == channel)
        {
            state.generation += 1;
            state.cancel.send_replace(true);
            state.channel.clear();
            state.notes.clear();
            state.pending.clear();
        }
    }

    /// Files changed in the task's checkout. Restarts the debounce and cancels a run
    /// in flight. Must be called inside a Tokio runtime.
    #[cfg(test)]
    pub(crate) fn note_change(&self, task: &str, paths: impl IntoIterator<Item = String>) {
        let root = self.lock()[task].target.root.clone();
        self.note_checkout_change(task, task, task, &root, paths, Some(&[".".to_owned()]));
    }

    fn note_checkout_change(
        &self,
        task: &str,
        assignment: &str,
        channel: &str,
        root: &Path,
        paths: impl IntoIterator<Item = String>,
        scope: Option<&[String]>,
    ) {
        let mut paths: Vec<String> = paths.into_iter().collect();
        if paths.is_empty() {
            return;
        }
        {
            let mut map = self.0.checkouts.lock().unwrap_or_else(|e| e.into_inner());
            let changes = map
                .entry(task.to_owned())
                .or_default()
                .entry(root.to_owned())
                .or_default();
            changes.generation += 1;
            for path in &paths {
                if changes.last_write.len() < CHANGED_LIMIT || changes.last_write.contains_key(path)
                {
                    changes.last_write.insert(path.clone(), changes.generation);
                }
            }
        }
        let Some(scope) = scope else {
            self.note_unobservable(assignment, channel, "write_scope_unavailable");
            return;
        };
        paths.retain(|p| {
            scope
                .iter()
                .any(|s| crate::native_project::scope_covers(s, p))
        });
        if paths.is_empty() {
            return;
        }
        let (generation, cancel) = {
            let mut map = self.lock();
            let Some(state) = map
                .get_mut(assignment)
                .filter(|s| s.channel == channel && root == s.target.root)
            else {
                return;
            };
            if state.changed.len() < CHANGED_LIMIT {
                state.changed.extend(paths.iter().cloned());
            }
            state.pending.extend(paths);
            state.generation += 1;
            state.cancel.send_replace(true);
            let (tx, rx) = watch::channel(false);
            state.cancel = tx;
            (state.generation, rx)
        };
        let this = self.clone();
        let assignment = assignment.to_owned();
        tokio::spawn(async move { this.job(assignment, generation, cancel).await });
    }

    fn current(&self, assignment: &str, generation: u64) -> bool {
        self.lock()
            .get(assignment)
            .is_some_and(|s| s.generation == generation)
    }

    async fn job(&self, assignment: String, generation: u64, mut cancel: watch::Receiver<bool>) {
        tokio::select! {
            _ = tokio::time::sleep(self.0.debounce) => {}
            _ = cancel.changed() => return,
        }
        let (target, paths) = {
            let map = self.lock();
            let Some(state) = map.get(&assignment).filter(|s| s.generation == generation) else {
                return;
            };
            (
                state.target.clone(),
                state.pending.iter().cloned().collect::<Vec<_>>(),
            )
        };
        let root = target.root.clone();
        let list = paths.clone();
        let fast = tokio::task::spawn_blocking(move || derive_fast(&root, &list))
            .await
            .unwrap_or_default();
        if !self.current(&assignment, generation) {
            return;
        }
        if fast.is_empty() {
            self.record(
                &assignment,
                generation,
                "none",
                &[],
                Outcome::NotRun("no_cheap_check_known"),
            );
        }
        for check in fast {
            let permit = tokio::select! {
                p = self.0.slots.clone().acquire_owned() => match p { Ok(p) => p, Err(_) => return },
                _ = cancel.changed() => return,
            };
            if !self.current(&assignment, generation) {
                return;
            }
            let outcome = self
                .0
                .runner
                .run(target.clone(), check.clone(), cancel.clone())
                .await;
            drop(permit);
            if !self.record(&assignment, generation, &check.unit, &check.argv, outcome) {
                return;
            }
        }
        let mut map = self.lock();
        if let Some(state) = map
            .get_mut(&assignment)
            .filter(|s| s.generation == generation)
        {
            for path in &paths {
                state.pending.remove(path);
            }
        }
    }

    /// Record one result without waking or interrupting the worker. False when superseded.
    fn record(
        &self,
        assignment: &str,
        generation: u64,
        unit: &str,
        argv: &[String],
        outcome: Outcome,
    ) -> bool {
        let mut map = self.lock();
        let Some(state) = map
            .get_mut(assignment)
            .filter(|s| s.generation == generation)
        else {
            return false;
        };
        let (status, detail) = match &outcome {
            Outcome::Passed => ("passed", Value::Null),
            Outcome::Failed(output) => ("failed", json!(output)),
            Outcome::NotRun(reason) => ("not_run", json!(reason)),
        };
        state.results.insert(
            unit.to_owned(),
            json!({"unit":unit,"argv":argv,"status":status,"detail":detail}),
        );
        state.notes.remove(unit);
        match outcome {
            Outcome::Failed(output) => {
                let text = note_text(unit, argv, &output);
                if state.delivered.get(unit)
                    != Some(&crate::native_project::digest(text.as_bytes()))
                {
                    state.notes.insert(unit.to_owned(), text);
                }
            }
            Outcome::Passed => {
                state.delivered.remove(unit);
            }
            Outcome::NotRun(_) => {}
        }
        true
    }

    /// Snapshot only settled checks. A new sweep can still replace or clear a
    /// failure while its prompt is running. Leave excess notes for another turn.
    fn batch(&self, assignment: &str, channel: &str) -> Option<Batch> {
        let map = self.lock();
        let state = map
            .get(assignment)
            .filter(|s| s.channel == channel && !channel.is_empty() && s.pending.is_empty())?;
        let mut text = String::new();
        let mut units = Vec::new();
        for (unit, note) in &state.notes {
            if !text.is_empty() {
                if text.len() + note.len() + 2 > 4 * TAIL {
                    break;
                }
                text.push_str("\n\n");
            }
            text.push_str(note);
            units.push((unit.clone(), crate::native_project::digest(note.as_bytes())));
        }
        (!units.is_empty()).then_some(Batch { text, units })
    }

    fn acknowledge(&self, assignment: &str, channel: &str, batch: Batch) {
        let mut map = self.lock();
        let Some(state) = map.get_mut(assignment).filter(|s| s.channel == channel) else {
            return;
        };
        for (unit, digest) in batch.units {
            if state
                .notes
                .get(&unit)
                .is_some_and(|text| crate::native_project::digest(text.as_bytes()) == digest)
            {
                state.notes.remove(&unit);
                state.delivered.insert(unit, digest);
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn fixture_failure(&self, assignment: &str, channel: &str, output: &str) {
        let generation = {
            let map = self.lock();
            assert_eq!(map[assignment].channel, channel);
            map[assignment].generation
        };
        assert!(self.record(
            assignment,
            generation,
            "fixture",
            &["check".into()],
            Outcome::Failed(output.into())
        ));
    }

    pub(crate) fn index_generation(&self, task: &str, root: &Path) -> u64 {
        self.0
            .checkouts
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(task)
            .and_then(|state| state.get(root))
            .map_or(0, |changes| changes.generation)
    }

    /// Only the monotonic counter determines freshness. A full path list
    /// still yields a lower bound when a later write could not be retained.
    pub(crate) fn changes_since_index(&self, task: &str, root: &Path, covered: u64) -> usize {
        let map = self.0.checkouts.lock().unwrap_or_else(|e| e.into_inner());
        let Some(changes) = map.get(task).and_then(|state| state.get(root)) else {
            return 0;
        };
        if changes.generation <= covered {
            return 0;
        }
        changes
            .last_write
            .values()
            .filter(|&&seq| seq > covered)
            .count()
            .max(1)
    }

    /// What ran, failed or did not run for an assignment, and which declared checks relate
    /// to the files changed so far. These are intermediate results only.
    pub(crate) fn report(&self, assignment: &str) -> Value {
        let (results, root, changed, declared) = {
            let map = self.lock();
            let Some(state) = map.get(assignment) else {
                return json!({"early_checks":[], "status":"not_run","reason":"no_early_check_results",
                    "verification_evidence":false});
            };
            (
                state.results.values().cloned().collect::<Vec<_>>(),
                state.target.root.clone(),
                state.changed.iter().cloned().collect::<Vec<_>>(),
                state.declared.clone(),
            )
        };
        let mut report = json!({"early_checks":results,"verification_evidence":false});
        if !declared.is_empty() && !changed.is_empty() {
            report["declared_checks"] =
                select(Phase::Intermediate, &root, Some(&changed), &declared).to_json();
        }
        report
    }

    /// Watch the task's checkout and feed [`Self::note_checkout_change`]. Dropping the guard
    /// ends the watch and cancels what is in flight.
    fn watch(
        &self,
        task: &str,
        writer: &Writer,
        executor: Arc<StoreExecutor>,
        target: Target,
        declared: Vec<Vec<String>>,
    ) -> WatchGuard {
        let assignment = writer.assignment.clone();
        let channel = writer.credential.channel_id.clone();
        self.register_channel(&assignment, &channel, target.clone(), declared);
        let writer = writer.clone();
        let this = self.clone();
        let name = task.to_owned();
        let handle = tokio::spawn(async move {
            let mut since = std::time::SystemTime::now();
            loop {
                tokio::time::sleep(POLL).await;
                let now = std::time::SystemTime::now();
                let touched =
                    crate::native_change_set::touched_since(target.root.clone(), since).await;
                since = now;
                if touched.structure.is_some() {
                    this.note_unobservable(
                        &writer.assignment,
                        &writer.credential.channel_id,
                        "change_detection_unavailable",
                    );
                }
                if !touched.files.is_empty() {
                    let scope = writer.scope(&executor).await;
                    this.note_checkout_change(
                        &name,
                        &writer.assignment,
                        &writer.credential.channel_id,
                        &target.root,
                        touched.files,
                        scope.as_deref(),
                    );
                }
            }
        });
        WatchGuard {
            checks: self.clone(),
            assignment,
            channel,
            handle,
            also: Vec::new(),
        }
    }

    fn note_unobservable(&self, assignment: &str, channel: &str, reason: &str) {
        if let Some(state) = self
            .lock()
            .get_mut(assignment)
            .filter(|s| s.channel == channel)
        {
            state.results.insert(
                "watch".to_owned(),
                json!({"unit":"watch","argv":[],"status":"not_run","detail":reason}),
            );
        }
    }
}

pub(crate) struct WatchGuard {
    checks: EarlyChecks,
    assignment: String,
    channel: String,
    handle: tokio::task::JoinHandle<()>,
    /// Further jobs that live exactly as long as the watch.
    also: Vec<tokio::task::JoinHandle<()>>,
}

impl WatchGuard {
    pub(crate) fn also(mut self, job: tokio::task::JoinHandle<()>) -> Self {
        self.also.push(job);
        self
    }
}

impl Drop for WatchGuard {
    fn drop(&mut self) {
        self.handle.abort();
        for job in &self.also {
            job.abort();
        }
        crate::native_code_intel::clear(&self.channel);
        self.checks.stop_channel(&self.assignment, &self.channel);
    }
}

impl crate::native_sessions::NativeHost {
    /// Start watching the checkout a worker edits. `None` when early checks are off
    /// or the checkout cannot be resolved; the final verification is unaffected.
    pub(crate) async fn start_early_checks(
        &self,
        task: &str,
        owner: &cortex_core::ownership::OwnerEpoch,
        writer: &Writer,
    ) -> Option<WatchGuard> {
        if !enabled() {
            return None;
        }
        let (t, o, a) = (task.to_owned(), owner.clone(), writer.assignment.clone());
        let checkout = self
            .executor
            .publication(move |store| {
                cortex_core::workspace::worktrees::resolve_for_assignment(store, &t, &o, Some(&a))
            })
            .ok()?
            .await
            .ok()?
            .ok()?;
        let target = Target {
            root: checkout.path().to_owned(),
            logical: checkout.worktree.as_ref().map(|_| self.root.clone()),
        };
        let t = task.to_owned();
        let declared = self
            .executor
            .read(move |db| {
                let plan: Option<String> = db.query_row(
                    "SELECT plan_json FROM runtime_tasks WHERE task_id=?",
                    [&t],
                    |r| r.get(0),
                )?;
                Ok(plan
                    .and_then(|p| serde_json::from_str::<Value>(&p).ok())
                    .and_then(|p| {
                        serde_json::from_value::<Vec<Vec<String>>>(p["verification"].clone()).ok()
                    })
                    .unwrap_or_default())
            })
            .ok()?
            .await
            .ok()?
            .unwrap_or_default();
        // The code-memory test-impact hint is refreshed on the same quiet period.
        let hint = crate::native_code_intel::watch_hint(
            self.mcp.clone(),
            self.executor.clone(),
            task.to_owned(),
            writer.credential.channel_id.clone(),
            target.root.clone(),
            DEBOUNCE,
            POLL,
        );
        Some(
            shared()
                .watch(task, writer, self.executor.clone(), target, declared)
                .also(hint),
        )
    }
}

/// Whether the host runs early checks (`CORTEX_EARLY_CHECKS=0` turns them off).
pub(crate) fn enabled() -> bool {
    std::env::var("CORTEX_EARLY_CHECKS").map_or(true, |v| v != "0")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn only_execution_writers_receive_early_check_guidance() {
        let mut i = cortex_core::channels::Identity {
            task: "task".into(),
            attempt: "attempt".into(),
            principal: "worker".into(),
            epoch: 1,
            role: "worker".into(),
            profile: Some("worker-general".into()),
            stage: Some("execution".into()),
            read_only: false,
            assignment: Some("assignment".into()),
            session: None,
        };
        assert_eq!(writer_assignment(&i), Some("assignment"));
        i.read_only = true;
        assert_eq!(writer_assignment(&i), None);
        i.read_only = false;
        i.profile = Some("worker-explorer".into());
        assert_eq!(writer_assignment(&i), None);
        i.profile = Some("worker-code-reviewer".into());
        i.stage = Some("review".into());
        assert_eq!(writer_assignment(&i), None);
        i.profile = Some("worker-general".into());
        i.stage = Some("outcome_review".into());
        assert_eq!(writer_assignment(&i), None);
    }

    struct Fake {
        started: AtomicUsize,
        active: AtomicUsize,
        peak: AtomicUsize,
        finished: AtomicUsize,
        hold: Duration,
        fail: bool,
    }
    impl Runner for Arc<Fake> {
        fn run(
            &self,
            _t: Target,
            _c: FastCheck,
            mut cancel: watch::Receiver<bool>,
        ) -> Fut<Outcome> {
            let me = self.clone();
            Box::pin(async move {
                me.started.fetch_add(1, Ordering::SeqCst);
                let now = me.active.fetch_add(1, Ordering::SeqCst) + 1;
                me.peak.fetch_max(now, Ordering::SeqCst);
                let out = tokio::select! {
                    _ = tokio::time::sleep(me.hold) => {
                        if me.fail { Outcome::Failed("error[E0425]: missing".into()) } else { Outcome::Passed }
                    }
                    _ = cancel.changed() => Outcome::NotRun("cancelled"),
                };
                me.active.fetch_sub(1, Ordering::SeqCst);
                me.finished.fetch_add(1, Ordering::SeqCst);
                out
            })
        }
    }
    fn fake(hold_ms: u64, fail: bool) -> Arc<Fake> {
        Arc::new(Fake {
            started: AtomicUsize::new(0),
            active: AtomicUsize::new(0),
            peak: AtomicUsize::new(0),
            finished: AtomicUsize::new(0),
            hold: Duration::from_millis(hold_ms),
            fail,
        })
    }
    fn project(name: &str, crates: &[&str]) -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "early-checks-{name}-{}",
            crate::native_effects::identity().unwrap()
        ));
        for c in crates {
            std::fs::create_dir_all(root.join(format!("crates/{c}/src"))).unwrap();
            std::fs::write(
                root.join(format!("crates/{c}/Cargo.toml")),
                format!("[package]\nname = \"{c}\"\n"),
            )
            .unwrap();
            std::fs::write(root.join(format!("crates/{c}/src/lib.rs")), "").unwrap();
        }
        root
    }
    fn target(root: PathBuf) -> Target {
        Target {
            root,
            logical: None,
        }
    }

    #[tokio::test(start_paused = true)]
    async fn index_generations_survive_worker_replacement_and_follow_the_observed_checkout() {
        let early = EarlyChecks::new(Arc::new(fake(0, false)), DEBOUNCE, 1);
        let a = Path::new("/first-checkout");
        let b = Path::new("/other-checkout");
        early.register("t", target(a.into()), Vec::new());
        for _ in 0..3 {
            early.note_change("t", ["lib.rs".to_owned()]);
        }
        let covered = early.index_generation("t", a);
        assert_eq!(covered, 3);
        early.register("t", target(a.into()), Vec::new());
        assert_eq!(early.changes_since_index("t", a, covered), 0);
        early.note_change("t", ["lib.rs".to_owned()]);
        assert_eq!(early.index_generation("t", a), 4);
        assert_eq!(early.changes_since_index("t", a, covered), 1);
        early.register("t", target(b.into()), Vec::new());
        assert_eq!(early.changes_since_index("t", a, covered), 1);
        early.note_checkout_change(
            "t",
            "t",
            "t",
            a,
            ["other.rs".to_owned()],
            Some(&[".".into()]),
        );
        assert_eq!(early.index_generation("t", a), 5);
        assert_eq!(early.changes_since_index("t", a, covered), 2);
        assert_eq!(early.index_generation("t", b), 0);
        early.note_change("t", ["lib.rs".to_owned()]);
        assert_eq!(early.index_generation("t", b), 1);
        assert_eq!(early.index_generation("t", a), 5);
    }

    #[tokio::test(start_paused = true)]
    async fn disjoint_changes_refresh_the_index_without_restarting_pending_or_active_checks() {
        let root = project("scope", &["a", "b"]);
        let runner = fake(10_000, true);
        let early = EarlyChecks::new(Arc::new(runner.clone()), Duration::from_secs(2), 1);
        early.register_channel("writer", "current", target(root.clone()), vec![]);
        let a = "crates/a/src/lib.rs";
        let b = "crates/b/src/lib.rs";
        let scope = ["crates/a/**".to_owned()];
        let sweep = |paths: Vec<String>, scope: &[String]| {
            early.note_checkout_change("task", "writer", "current", &root, paths, Some(scope));
        };
        sweep(vec![a.into(), b.into()], &scope);
        tokio::time::sleep(Duration::from_secs(1)).await;
        sweep(vec![b.into()], &scope);
        assert_eq!(early.changes_since_index("task", &root, 0), 2);
        assert_eq!(
            early.lock()["writer"].pending,
            BTreeSet::from([a.to_owned()])
        );
        assert_eq!(
            early.lock()["writer"].changed,
            BTreeSet::from([a.to_owned()])
        );
        tokio::time::sleep(Duration::from_millis(1500)).await;
        assert_eq!(runner.active.load(Ordering::SeqCst), 1);
        sweep(vec![b.into()], &scope);
        tokio::time::sleep(Duration::from_secs(11)).await;
        assert_eq!(runner.started.load(Ordering::SeqCst), 1);
        assert!(early
            .batch("writer", "current")
            .unwrap()
            .text
            .contains("-p a"));
        // A later grant takes effect on the next sweep.
        sweep(vec![b.into()], &[scope[0].clone(), b.into()]);
        assert!(early.lock()["writer"].pending.contains(b));
        early.stop_channel("writer", "current");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn dropping_an_old_guard_cannot_stop_a_sibling_or_a_replacement() {
        let root = project("guards", &["a", "b"]);
        let runner = fake(10, false);
        let early = EarlyChecks::new(Arc::new(runner.clone()), Duration::from_secs(1), 1);
        early.register_channel("a", "old", target(root.clone()), vec![]);
        let old = WatchGuard {
            checks: early.clone(),
            assignment: "a".into(),
            channel: "old".into(),
            handle: tokio::spawn(std::future::pending()),
            also: vec![],
        };
        for id in ["a", "b"] {
            early.register_channel(id, id, target(root.clone()), vec![]);
            early.note_checkout_change(
                "task",
                id,
                id,
                &root,
                ["a", "b"].map(|c| format!("crates/{c}/src/lib.rs")),
                Some(&[format!("crates/{id}")]),
            );
        }
        drop(old);
        tokio::time::sleep(Duration::from_secs(5)).await;
        assert_eq!(runner.started.load(Ordering::SeqCst), 2);
        for id in ["a", "b"] {
            assert_eq!(early.report(id)["early_checks"][0]["status"], "passed");
            assert_eq!(
                early.lock()[id].changed,
                BTreeSet::from([format!("crates/{id}/src/lib.rs")])
            );
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn early_checks_only_acknowledge_current_notes_for_the_same_channel() {
        let early = EarlyChecks::new(Arc::new(fake(0, true)), DEBOUNCE, 1);
        early.register_channel("a", "writer", target("checkout".into()), vec![]);
        let record = |unit, result| assert!(early.record("a", 0, unit, &[], result));
        for unit in ["one", "two", "fixed", "unknown"] {
            record(unit, Outcome::Failed("first".into()));
        }
        record("fixed", Outcome::Passed);
        record("unknown", Outcome::NotRun("timeout"));
        assert!(early.batch("a", "other").is_none());
        let batch = early.batch("a", "writer").unwrap();
        assert_eq!(batch.units.len(), 2);
        assert!(batch.text.contains("for one"));
        assert!(batch.text.contains("for two"));
        // Cancellation leaves the batch pending. A newer result must survive
        // a late acknowledgement of the previous snapshot.
        assert_eq!(early.batch("a", "writer").unwrap().text, batch.text);
        record("two", Outcome::Failed("new error".into()));
        early.acknowledge("a", "writer", batch);
        let next = early.batch("a", "writer").unwrap();
        assert_eq!(next.units.len(), 1);
        assert!(next.text.contains("new error"));
        assert_eq!(early.report("a")["verification_evidence"], false);
        early.stop_channel("a", "writer");
        assert!(early.batch("a", "writer").is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn a_burst_of_changes_runs_one_debounced_check_and_a_failure_reaches_the_worker() {
        let root = project("burst", &["a"]);
        let runner = fake(100, true);
        let early = EarlyChecks::new(Arc::new(runner.clone()), Duration::from_secs(5), 1);
        early.register("t", target(root), Vec::new());
        for _ in 0..3 {
            early.note_change("t", ["crates/a/src/lib.rs".to_owned()]);
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
        assert_eq!(
            runner.started.load(Ordering::SeqCst),
            0,
            "still inside the debounce"
        );
        tokio::time::sleep(Duration::from_secs(10)).await;
        assert_eq!(runner.started.load(Ordering::SeqCst), 1);
        let note = early.batch("t", "t").unwrap();
        assert!(note.text.contains("cargo check --locked --offline -p a"));
        assert!(note.text.contains("E0425"));
        early.acknowledge("t", "t", note);
        // The same output is not delivered twice.
        early.note_change("t", ["crates/a/src/lib.rs".to_owned()]);
        tokio::time::sleep(Duration::from_secs(10)).await;
        assert_eq!(runner.started.load(Ordering::SeqCst), 2);
        assert!(early.batch("t", "t").is_none());
        let report = early.report("t");
        assert_eq!(report["early_checks"][0]["status"], "failed");
        assert_eq!(report["verification_evidence"], false);
        assert!(report.get("final_full_suite_required").is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn a_new_change_cancels_the_run_in_flight() {
        let root = project("cancel", &["a"]);
        let runner = fake(60_000, false);
        let early = EarlyChecks::new(Arc::new(runner.clone()), Duration::from_secs(1), 1);
        early.register("t", target(root), Vec::new());
        early.note_change("t", ["crates/a/src/lib.rs".to_owned()]);
        tokio::time::sleep(Duration::from_secs(3)).await;
        assert_eq!(runner.active.load(Ordering::SeqCst), 1);
        early.note_change("t", ["crates/a/src/lib.rs".to_owned()]);
        tokio::time::sleep(Duration::from_millis(10)).await;
        assert_eq!(runner.active.load(Ordering::SeqCst), 0, "old run cancelled");
        assert_eq!(runner.finished.load(Ordering::SeqCst), 1);
        // The cancelled result is discarded, never recorded as a pass.
        assert_eq!(early.report("t")["early_checks"], json!([]));
    }

    #[tokio::test(start_paused = true)]
    async fn units_share_a_bounded_number_of_slots() {
        let root = project("slots", &["a", "b", "c"]);
        let runner = fake(1_000, false);
        let early = EarlyChecks::new(Arc::new(runner.clone()), Duration::from_secs(1), 1);
        early.register("t", target(root), Vec::new());
        early.note_change(
            "t",
            ["a", "b", "c"].map(|c| format!("crates/{c}/src/lib.rs")),
        );
        tokio::time::sleep(Duration::from_secs(10)).await;
        assert_eq!(runner.started.load(Ordering::SeqCst), 3);
        assert_eq!(runner.peak.load(Ordering::SeqCst), 1);
        let report = early.report("t");
        assert_eq!(report["early_checks"].as_array().unwrap().len(), 3);
    }

    #[tokio::test(start_paused = true)]
    async fn slots_are_shared_between_tasks() {
        let (a, b) = (project("sh-a", &["a"]), project("sh-b", &["a"]));
        let runner = fake(1_000, false);
        let early = EarlyChecks::new(Arc::new(runner.clone()), Duration::from_secs(1), 1);
        early.register("one", target(a), Vec::new());
        early.register("two", target(b), Vec::new());
        early.note_change("one", ["crates/a/src/lib.rs".to_owned()]);
        early.note_change("two", ["crates/a/src/lib.rs".to_owned()]);
        tokio::time::sleep(Duration::from_secs(10)).await;
        assert_eq!(runner.started.load(Ordering::SeqCst), 2);
        assert_eq!(runner.peak.load(Ordering::SeqCst), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn a_change_without_a_cheap_check_is_reported_not_run() {
        let root = project("nocheck", &["a"]);
        std::fs::create_dir_all(root.join("docs")).unwrap();
        std::fs::write(root.join("docs/a.md"), "x").unwrap();
        let runner = fake(10, false);
        let early = EarlyChecks::new(Arc::new(runner.clone()), Duration::from_secs(1), 1);
        early.register("t", target(root), Vec::new());
        early.note_change("t", ["docs/a.md".to_owned()]);
        tokio::time::sleep(Duration::from_secs(3)).await;
        assert_eq!(runner.started.load(Ordering::SeqCst), 0);
        let report = early.report("t");
        assert_eq!(report["early_checks"][0]["status"], "not_run");
        assert_eq!(report["early_checks"][0]["detail"], "no_cheap_check_known");
    }

    #[tokio::test(start_paused = true)]
    async fn the_report_lists_related_declared_checks_and_not_run_ones() {
        let root = project("declared", &["a", "b"]);
        let runner = fake(10, false);
        let early = EarlyChecks::new(Arc::new(runner), Duration::from_secs(1), 1);
        let a: Vec<String> = ["cargo", "test", "-p", "a"].map(String::from).to_vec();
        let b: Vec<String> = ["cargo", "test", "-p", "b"].map(String::from).to_vec();
        early.register("t", target(root), vec![a, b]);
        early.note_change("t", ["crates/b/src/lib.rs".to_owned()]);
        let declared = &early.report("t")["declared_checks"];
        assert_eq!(declared["selected"].as_array().unwrap().len(), 1);
        assert_eq!(declared["not_run"][0]["reason"], "unrelated_to_changes");
    }

    #[tokio::test(start_paused = true)]
    async fn stopping_a_task_cancels_pending_checks() {
        let root = project("stop", &["a"]);
        let runner = fake(10, false);
        let early = EarlyChecks::new(Arc::new(runner.clone()), Duration::from_secs(5), 1);
        early.register("t", target(root), Vec::new());
        early.note_change("t", ["crates/a/src/lib.rs".to_owned()]);
        early.stop("t");
        tokio::time::sleep(Duration::from_secs(20)).await;
        assert_eq!(runner.started.load(Ordering::SeqCst), 0);
    }
}

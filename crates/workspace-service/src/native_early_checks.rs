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
//! runtime note on its guidance channel, once per distinct output. A check that did
//! not run (no cheap check known, memory pressure, timeout, cancelled) is reported as
//! not run, never as passed. Early checks never satisfy verification: the full
//! required suite still runs once at the end of the task.
use crate::native_check_selection::{derive_fast, select, FastCheck, Phase};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    future::Future,
    path::PathBuf,
    pin::Pin,
    sync::{Arc, Mutex, OnceLock},
    time::Duration,
};
use tokio::sync::{mpsc, watch, Semaphore};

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
    fn run(&self, target: Target, check: FastCheck, mut cancel: watch::Receiver<bool>) -> Fut<Outcome> {
        Box::pin(async move {
            let (stop, inner) = watch::channel(false);
            // A cargo check builds in its copy's persistent early-check target below
            // the project's cache (bounded by its eviction), never in the worker's
            // own `target`; without one it falls back to a cold private target.
            let base = target.logical.clone().unwrap_or_else(|| target.root.clone());
            let cargo = check.argv.first().is_some_and(|p| p.rsplit('/').next() == Some("cargo"));
            let early = if cargo {
                let (b, c) = (base.clone(), target.root.clone());
                tokio::task::spawn_blocking(move || crate::native_build_cache::early_target(&b, &c))
                    .await
                    .ok()
                    .flatten()
            } else {
                None
            };
            let call = async {
                match (&early, &target.logical) {
                    (Some(dir), _) => {
                        crate::native_effects::verify_early(
                            target.root.clone(),
                            target.logical.clone(),
                            &check.argv,
                            dir.clone(),
                            inner,
                        )
                        .await
                    }
                    (None, Some(_)) => {
                        crate::native_effects::verify_worktree(
                            target.root.clone(),
                            target.logical.clone().unwrap_or_default(),
                            &check.argv,
                            inner,
                        )
                        .await
                    }
                    (None, None) => {
                        crate::native_effects::verify_cancelled(target.root.clone(), &check.argv, inner)
                            .await
                    }
                }
            };
            tokio::pin!(call);
            let mut why = None;
            let result = tokio::select! {
                r = &mut call => r,
                _ = tokio::time::sleep(DEADLINE) => { why = Some("timed_out"); stop.send_replace(true); (&mut call).await }
                _ = cancel.changed() => { why = Some("cancelled"); stop.send_replace(true); (&mut call).await }
            };
            if early.is_some() {
                let _ = tokio::task::spawn_blocking(move || crate::native_build_cache::bound(&base)).await;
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

struct TaskState {
    target: Target,
    pending: BTreeSet<String>,
    /// Every path changed while the worker ran (bounded).
    changed: BTreeSet<String>,
    /// The plan's declared verification commands.
    declared: Vec<Vec<String>>,
    generation: u64,
    cancel: watch::Sender<bool>,
    sender: Option<mpsc::Sender<Value>>,
    /// Latest result per unit.
    results: BTreeMap<String, Value>,
    /// Digest of the failure last delivered per unit.
    delivered: BTreeMap<String, String>,
}

struct Inner {
    runner: Arc<dyn Runner>,
    slots: Arc<Semaphore>,
    debounce: Duration,
    state: Mutex<BTreeMap<String, TaskState>>,
}

#[derive(Clone)]
pub(crate) struct EarlyChecks(Arc<Inner>);

/// The service's one scheduler.
pub(crate) fn shared() -> &'static EarlyChecks {
    static SHARED: OnceLock<EarlyChecks> = OnceLock::new();
    SHARED.get_or_init(|| EarlyChecks::new(Arc::new(ConfinedRunner), DEBOUNCE, SLOTS))
}

fn note_text(unit: &str, argv: &[String], output: &str) -> String {
    format!(
        "Runtime early check failed for {unit} (`{}`). This is an early signal from the runtime, \
         not the final verification and not a review. Fix it within your scope before you submit \
         your result; the full required checks still run once at the end.\n{output}",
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
        }))
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, BTreeMap<String, TaskState>> {
        self.0.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Register a task's checkout and the channel that carries runtime notes to its
    /// worker. Replaces an earlier registration.
    pub(crate) fn register(
        &self,
        task: &str,
        target: Target,
        declared: Vec<Vec<String>>,
        sender: Option<mpsc::Sender<Value>>,
    ) {
        self.lock().insert(
            task.to_owned(),
            TaskState {
                target,
                pending: BTreeSet::new(),
                changed: BTreeSet::new(),
                declared,
                generation: 0,
                cancel: watch::channel(false).0,
                sender,
                results: BTreeMap::new(),
                delivered: BTreeMap::new(),
            },
        );
    }

    /// Stop everything of a task (its worker ended); the report is kept.
    pub(crate) fn stop(&self, task: &str) {
        if let Some(state) = self.lock().get_mut(task) {
            state.generation += 1;
            state.cancel.send_replace(true);
            state.cancel = watch::channel(false).0;
            state.pending.clear();
        }
    }

    /// Files changed in the task's checkout. Restarts the debounce and cancels a run
    /// in flight. Must be called inside a Tokio runtime.
    pub(crate) fn note_change(&self, task: &str, paths: impl IntoIterator<Item = String>) {
        let (generation, cancel) = {
            let mut map = self.lock();
            let Some(state) = map.get_mut(task) else { return };
            let paths: Vec<String> = paths.into_iter().collect();
            if state.changed.len() < CHANGED_LIMIT {
                state.changed.extend(paths.iter().cloned());
            }
            state.pending.extend(paths);
            if state.pending.is_empty() {
                return;
            }
            state.generation += 1;
            state.cancel.send_replace(true);
            let (tx, rx) = watch::channel(false);
            state.cancel = tx;
            (state.generation, rx)
        };
        let this = self.clone();
        let task = task.to_owned();
        tokio::spawn(async move { this.job(task, generation, cancel).await });
    }

    fn current(&self, task: &str, generation: u64) -> bool {
        self.lock().get(task).is_some_and(|s| s.generation == generation)
    }

    async fn job(&self, task: String, generation: u64, mut cancel: watch::Receiver<bool>) {
        tokio::select! {
            _ = tokio::time::sleep(self.0.debounce) => {}
            _ = cancel.changed() => return,
        }
        let (target, paths) = {
            let map = self.lock();
            let Some(state) = map.get(&task).filter(|s| s.generation == generation) else {
                return;
            };
            (state.target.clone(), state.pending.iter().cloned().collect::<Vec<_>>())
        };
        let root = target.root.clone();
        let list = paths.clone();
        let fast = tokio::task::spawn_blocking(move || derive_fast(&root, &list))
            .await
            .unwrap_or_default();
        if !self.current(&task, generation) {
            return;
        }
        if fast.is_empty() {
            self.record(&task, generation, "none", &[], Outcome::NotRun("no_cheap_check_known"));
        }
        for check in fast {
            let permit = tokio::select! {
                p = self.0.slots.clone().acquire_owned() => match p { Ok(p) => p, Err(_) => return },
                _ = cancel.changed() => return,
            };
            if !self.current(&task, generation) {
                return;
            }
            let outcome = self
                .0
                .runner
                .run(target.clone(), check.clone(), cancel.clone())
                .await;
            drop(permit);
            if !self.record(&task, generation, &check.unit, &check.argv, outcome) {
                return;
            }
        }
        let mut map = self.lock();
        if let Some(state) = map.get_mut(&task).filter(|s| s.generation == generation) {
            for path in &paths {
                state.pending.remove(path);
            }
        }
    }

    /// Record one result; deliver a failure once. False when superseded.
    fn record(&self, task: &str, generation: u64, unit: &str, argv: &[String], outcome: Outcome) -> bool {
        let mut map = self.lock();
        let Some(state) = map.get_mut(task).filter(|s| s.generation == generation) else {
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
        match outcome {
            Outcome::Failed(output) => {
                let digest = format!("{:x}", Sha256::digest(output.as_bytes()));
                if state.delivered.get(unit) != Some(&digest) {
                    let note = json!({"requestId":null,"runtime_note":true,
                        "text":note_text(unit, argv, &output)});
                    // A full channel keeps the failure in the report and retries on
                    // the next distinct result.
                    if state.sender.as_ref().is_some_and(|s| s.try_send(note).is_ok()) {
                        state.delivered.insert(unit.to_owned(), digest);
                    }
                }
            }
            Outcome::Passed => {
                state.delivered.remove(unit);
            }
            Outcome::NotRun(_) => {}
        }
        true
    }

    /// What ran, failed or did not run for a task, and which declared checks relate
    /// to the files changed so far (the others are not run, never passed). Neither
    /// is a verification pass; the full required suite still runs once at the end.
    /// How many files of the task's checkout changed since its watch began.
    pub(crate) fn changed_files(&self, task: &str) -> usize {
        self.lock().get(task).map_or(0, |s| s.changed.len())
    }

    /// How many times the task's checkout changed since its watch began.
    pub(crate) fn generation(&self, task: &str) -> u64 {
        self.lock().get(task).map_or(0, |s| s.generation)
    }

    pub(crate) fn report(&self, task: &str) -> Value {
        let (results, root, changed, declared) = {
            let map = self.lock();
            let Some(state) = map.get(task) else {
                return json!({"early_checks":[], "status":"not_run","reason":"no_early_check_results",
                    "final_full_suite_required":true});
            };
            (
                state.results.values().cloned().collect::<Vec<_>>(),
                state.target.root.clone(),
                state.changed.iter().cloned().collect::<Vec<_>>(),
                state.declared.clone(),
            )
        };
        let mut report = json!({"early_checks":results,"final_full_suite_required":true});
        if !declared.is_empty() && !changed.is_empty() {
            report["declared_checks"] = select(Phase::Intermediate, &root, Some(&changed), &declared).to_json();
        }
        report
    }

    /// Watch the task's checkout and feed [`Self::note_change`]. Dropping the guard
    /// ends the watch and cancels what is in flight.
    pub(crate) fn watch(
        &self,
        task: &str,
        target: Target,
        declared: Vec<Vec<String>>,
        sender: Option<mpsc::Sender<Value>>,
    ) -> WatchGuard {
        self.register(task, target.clone(), declared, sender);
        let this = self.clone();
        let name = task.to_owned();
        let handle = tokio::spawn(async move {
            let mut since = std::time::SystemTime::now();
            loop {
                tokio::time::sleep(POLL).await;
                let now = std::time::SystemTime::now();
                let touched = crate::native_change_set::touched_since(target.root.clone(), since).await;
                since = now;
                if touched.structure.is_some() {
                    this.note_unobservable(&name);
                }
                if !touched.files.is_empty() {
                    this.note_change(&name, touched.files);
                }
            }
        });
        WatchGuard { checks: self.clone(), task: task.to_owned(), handle, also: Vec::new() }
    }

    fn note_unobservable(&self, task: &str) {
        if let Some(state) = self.lock().get_mut(task) {
            state.results.insert(
                "watch".to_owned(),
                json!({"unit":"watch","argv":[],"status":"not_run","detail":"change_detection_unavailable"}),
            );
        }
    }
}

pub(crate) struct WatchGuard {
    checks: EarlyChecks,
    task: String,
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
        crate::native_code_intel::clear(&self.task);
        self.checks.stop(&self.task);
    }
}

impl crate::native_sessions::NativeHost {
    /// Start watching the checkout a worker edits. `None` when early checks are off
    /// or the checkout cannot be resolved; the final verification is unaffected.
    pub(crate) async fn start_early_checks(
        &self,
        task: &str,
        owner: &cortex_core::ownership::OwnerEpoch,
        assignment: &str,
        sender: Option<mpsc::Sender<Value>>,
    ) -> Option<WatchGuard> {
        if !enabled() {
            return None;
        }
        let (t, o, a) = (task.to_owned(), owner.clone(), assignment.to_owned());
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
                let plan: Option<String> = db
                    .query_row("SELECT plan_json FROM runtime_tasks WHERE task_id=?", [&t], |r| r.get(0))?;
                Ok(plan
                    .and_then(|p| serde_json::from_str::<Value>(&p).ok())
                    .and_then(|p| serde_json::from_value::<Vec<Vec<String>>>(p["verification"].clone()).ok())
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
            target.root.clone(),
            DEBOUNCE,
            POLL,
        );
        Some(shared().watch(task, target, declared, sender).also(hint))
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

    struct Fake {
        started: AtomicUsize,
        active: AtomicUsize,
        peak: AtomicUsize,
        finished: AtomicUsize,
        hold: Duration,
        fail: bool,
    }
    impl Runner for Arc<Fake> {
        fn run(&self, _t: Target, _c: FastCheck, mut cancel: watch::Receiver<bool>) -> Fut<Outcome> {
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
            std::fs::write(root.join(format!("crates/{c}/Cargo.toml")), format!("[package]\nname = \"{c}\"\n")).unwrap();
            std::fs::write(root.join(format!("crates/{c}/src/lib.rs")), "").unwrap();
        }
        root
    }
    fn target(root: PathBuf) -> Target {
        Target { root, logical: None }
    }

    #[tokio::test(start_paused = true)]
    async fn a_burst_of_changes_runs_one_debounced_check_and_a_failure_reaches_the_worker() {
        let root = project("burst", &["a"]);
        let runner = fake(100, true);
        let early = EarlyChecks::new(Arc::new(runner.clone()), Duration::from_secs(5), 1);
        let (tx, mut rx) = mpsc::channel(8);
        early.register("t", target(root), Vec::new(), Some(tx));
        for _ in 0..3 {
            early.note_change("t", ["crates/a/src/lib.rs".to_owned()]);
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
        assert_eq!(runner.started.load(Ordering::SeqCst), 0, "still inside the debounce");
        tokio::time::sleep(Duration::from_secs(10)).await;
        assert_eq!(runner.started.load(Ordering::SeqCst), 1);
        let note = rx.try_recv().expect("failure delivered as a runtime note");
        assert_eq!(note["runtime_note"], true);
        assert!(note["text"].as_str().unwrap().contains("cargo check --locked --offline -p a"));
        assert!(note["text"].as_str().unwrap().contains("E0425"));
        // The same output is not delivered twice.
        early.note_change("t", ["crates/a/src/lib.rs".to_owned()]);
        tokio::time::sleep(Duration::from_secs(10)).await;
        assert_eq!(runner.started.load(Ordering::SeqCst), 2);
        assert!(rx.try_recv().is_err());
        let report = early.report("t");
        assert_eq!(report["early_checks"][0]["status"], "failed");
        assert_eq!(report["final_full_suite_required"], true);
    }

    #[tokio::test(start_paused = true)]
    async fn a_new_change_cancels_the_run_in_flight() {
        let root = project("cancel", &["a"]);
        let runner = fake(60_000, false);
        let early = EarlyChecks::new(Arc::new(runner.clone()), Duration::from_secs(1), 1);
        early.register("t", target(root), Vec::new(), None);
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
        early.register("t", target(root), Vec::new(), None);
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
        early.register("one", target(a), Vec::new(), None);
        early.register("two", target(b), Vec::new(), None);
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
        early.register("t", target(root), Vec::new(), None);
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
        early.register("t", target(root), vec![a, b], None);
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
        early.register("t", target(root), Vec::new(), None);
        early.note_change("t", ["crates/a/src/lib.rs".to_owned()]);
        early.stop("t");
        tokio::time::sleep(Duration::from_secs(20)).await;
        assert_eq!(runner.started.load(Ordering::SeqCst), 0);
    }
}

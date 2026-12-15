//! Graph facts the runtime applies itself, from the bundled code-memory server's
//! `detect_changes`, so no model has to remember to ask for them.
//!
//! * A review packet carries the affected symbols of the task's diff: each changed
//!   symbol with a risk and its direct callers, in at most [`LINES`] lines.
//! * A worker's capsule carries a test-impact hint, refreshed after the worker's
//!   writes have been quiet for the early-check debounce. It only suggests targeted
//!   tests; the runtime's final verification is complete and unchanged.
//!
//! Every fact comes from one contained, runtime-owned session over the checkout (see
//! `Registry::code_intel`). When the server is missing, the index fails or times out, or
//! the graph has nothing to say, the section is omitted and the reason is recorded as a
//! `NATIVE_CODE_INTEL_SKIPPED` event. Nothing here ever blocks or fails a task.
use crate::native_mcp::{code_payload, Registry};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, OnceLock},
    time::Duration,
};

/// Lines of affected symbols one review packet carries.
pub(crate) const LINES: usize = 60;
const CALLERS_PER_LINE: usize = 5;
const SEEDS: usize = 200;
const DEADLINE: Duration = Duration::from_secs(60);
const QUEUE_LIMIT: Duration = Duration::from_secs(1);

/// One graph session at a time: each indexes a whole checkout.
fn gate() -> &'static tokio::sync::Semaphore {
    static GATE: OnceLock<tokio::sync::Semaphore> = OnceLock::new();
    GATE.get_or_init(|| tokio::sync::Semaphore::new(1))
}

async fn graph_turn(
    gate: &tokio::sync::Semaphore,
) -> Result<(tokio::sync::SemaphorePermit<'_>, Duration), &'static str> {
    let start = tokio::time::Instant::now();
    let permit = tokio::time::timeout(QUEUE_LIMIT, gate.acquire())
        .await
        .map_err(|_| "code_index_queue_timeout")?
        .map_err(|_| "code_index_unavailable")?;
    let elapsed = start.elapsed();
    if elapsed >= QUEUE_LIMIT {
        return Err("code_index_queue_timeout");
    }
    Ok((permit, DEADLINE.saturating_sub(elapsed)))
}

/// What one session produced, and each section it left out with the reason.
#[derive(Default)]
pub(crate) struct Facts {
    pub affected: Option<Value>,
    pub tests: Option<Value>,
    pub skipped: Vec<(&'static str, &'static str)>,
}

/// The affected-symbols section and/or the test-impact hint of the change `root`
/// holds since `base` (a commit; the server's default base when `None`).
pub(crate) async fn facts(
    registry: &Registry,
    root: &Path,
    base: Option<&str>,
    affected: bool,
    tests: bool,
) -> Facts {
    scoped_facts(registry, root, base, affected, tests, None).await
}

pub(crate) async fn scoped_facts(
    registry: &Registry,
    root: &Path,
    base: Option<&str>,
    affected: bool,
    tests: bool,
    review_paths: Option<&BTreeSet<&str>>,
) -> Facts {
    let mut facts = Facts::default();
    let mut calls = Vec::new();
    let with_base = |mut arguments: Value| {
        if let Some(base) = base {
            arguments["base_branch"] = json!(base);
        }
        arguments
    };
    if affected {
        calls.push((
            "detect_changes",
            with_base(json!({"scope":"impact","depth":1,
            "seeds":"list","via":true,"format":"json","limit":SEEDS,"seed_limit":SEEDS})),
        ));
    }
    if tests {
        calls.push((
            "detect_changes",
            with_base(json!({"scope":"tests","format":"json"})),
        ));
    }
    if calls.is_empty() {
        return facts;
    }
    let session = match graph_turn(gate()).await {
        Ok((_turn, budget)) => registry.code_intel(root, calls, budget).await,
        Err(reason) => Err(reason),
    };
    let (project, mut results) = match session {
        Ok(done) => done,
        Err(reason) => {
            for (wanted, section) in [(affected, "affected_symbols"), (tests, "test_impact_hint")] {
                if wanted {
                    facts.skipped.push((section, reason));
                }
            }
            return facts;
        }
    };
    results.reverse();
    if affected {
        match results
            .pop()
            .as_ref()
            .and_then(code_payload)
            .ok_or("detect_changes_failed")
        {
            Ok(payload) => match affected_symbols(&payload, &project, review_paths) {
                Some(section) => facts.affected = Some(section),
                None => facts
                    .skipped
                    .push(("affected_symbols", "no_changed_symbols")),
            },
            Err(reason) => facts.skipped.push(("affected_symbols", reason)),
        }
    }
    if tests {
        match results
            .pop()
            .as_ref()
            .and_then(code_payload)
            .ok_or("detect_changes_failed")
        {
            Ok(payload) => match test_hint(&payload) {
                Some(hint) => facts.tests = Some(hint),
                None => facts
                    .skipped
                    .push(("test_impact_hint", "test_selection_unavailable")),
            },
            Err(reason) => facts.skipped.push(("test_impact_hint", reason)),
        }
    }
    facts
}

/// Compact lines for the changed symbols of a `detect_changes` impact payload taken with
/// `via`: `risk symbol [label] file:line, direct callers (n): a, b, +k`. The risk is
/// derived here from the number of direct callers (10 or more high, 3 or more medium,
/// otherwise low) because the server reports none. `None` without a changed symbol.
pub(crate) fn affected_symbols(
    payload: &Value,
    project: &str,
    review_paths: Option<&BTreeSet<&str>>,
) -> Option<Value> {
    let seeds = payload["seeds"].as_array().filter(|s| !s.is_empty())?;
    let prefix = format!("{project}.");
    let short = |qn: &str| qn.strip_prefix(&prefix).unwrap_or(qn).to_owned();
    let mut callers: BTreeMap<&str, Vec<String>> = BTreeMap::new();
    for caller in payload["impacted"].as_array().into_iter().flatten() {
        if let (Some(via), Some(qn)) = (caller["via_qn"].as_str(), caller["qn"].as_str()) {
            if caller["hop"].as_i64().unwrap_or(1) <= 1 {
                callers.entry(via).or_default().push(short(qn));
            }
        }
    }
    let mut rows: Vec<(usize, String)> = seeds
        .iter()
        .filter_map(|seed| {
            // Only changed symbols are scoped. Their direct callers can be
            // anywhere in the project and remain useful dependency evidence.
            if let Some(paths) = review_paths {
                if !paths.contains(seed["file"].as_str()?) {
                    return None;
                }
            }
            let qn = seed["qn"].as_str()?;
            let direct = callers.get(qn).cloned().unwrap_or_default();
            let risk = match direct.len() {
                10.. => "high",
                3.. => "medium",
                _ => "low",
            };
            let mut line = format!(
                "{risk} {} [{}] {}:{}",
                short(qn),
                seed["label"].as_str().unwrap_or("?"),
                seed["file"].as_str().unwrap_or("?"),
                seed["start"].as_i64().unwrap_or(0)
            );
            if direct.is_empty() {
                line.push_str(", no direct callers");
            } else {
                let shown = direct
                    .iter()
                    .take(CALLERS_PER_LINE)
                    .cloned()
                    .collect::<Vec<_>>();
                line.push_str(&format!(
                    ", direct callers ({}): {}",
                    direct.len(),
                    shown.join(", ")
                ));
                if direct.len() > shown.len() {
                    line.push_str(&format!(", +{}", direct.len() - shown.len()));
                }
            }
            Some((direct.len(), line))
        })
        .collect();
    rows.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    let total = rows.len();
    if total == 0 {
        return None;
    }
    let lines: Vec<String> = rows.into_iter().take(LINES).map(|(_, line)| line).collect();
    let mut section = json!({
        "source":"codebase-memory-mcp detect_changes",
        "risk_basis":"direct caller count",
        "lines":lines,
        "truncated":total > LINES || payload["seed_has_more"] == true || payload["impacted_has_more"] == true,
    });
    // Server totals describe the entire checkout, including omitted seeds.
    if review_paths.is_none() {
        section["changed_files"] = payload["changed_total"].clone();
        section["changed_symbols"] = payload["seed_total"].clone();
        section["impacted_total"] = payload["impacted_total"].clone();
    }
    Some(section)
}

/// The suggestion of a `scope: tests` payload, only when the server selected a subset.
/// A `run_all` decision names no tests, so it yields no hint.
pub(crate) fn test_hint(payload: &Value) -> Option<Value> {
    let impact = payload["test_impact"].as_object()?;
    let decision = impact.get("decision")?.as_str()?;
    if decision != "run_selected" {
        return None;
    }
    let impact_lanes = impact.get("lanes")?.as_array()?;
    if impact_lanes.is_empty() {
        return None;
    }
    const MAX_LANES: usize = 8;
    let lanes: Vec<Value> = impact_lanes
        .iter()
        .map(|l| {
            json!({"lane":l["lane"],"decision":l["decision"],
            "runner_filter":l["runner_filter"],"suites":l["suites"]})
        })
        .take(MAX_LANES)
        .collect();
    Some(json!({
        "source":"codebase-memory-mcp detect_changes",
        "decision":decision,
        "lanes":lanes,
        "totals":impact.get("totals").cloned().unwrap_or(Value::Null),
        "suggestion_only":true,
        "truncated":impact_lanes.len() > MAX_LANES,
    }))
}

fn hints() -> &'static Mutex<BTreeMap<String, Value>> {
    static HINTS: OnceLock<Mutex<BTreeMap<String, Value>>> = OnceLock::new();
    HINTS.get_or_init(Default::default)
}

/// Each channel has its own server cache, including workers on the same task.
#[derive(Clone)]
struct IndexSession {
    proxy: std::sync::Weak<cortex_engine::external::ExternalProxy>,
    root: PathBuf,
    project: String,
    generation: u64,
}

type IndexSessions = BTreeMap<(String, String), IndexSession>;

fn sessions() -> &'static Mutex<IndexSessions> {
    static SESSIONS: OnceLock<Mutex<IndexSessions>> = OnceLock::new();
    SESSIONS.get_or_init(Default::default)
}

pub(crate) fn register_session(
    task: &str,
    channel: &str,
    proxy: &Arc<cortex_engine::external::ExternalProxy>,
    root: &Path,
    project: &str,
    generation: u64,
) {
    let mut map = sessions().lock().unwrap_or_else(|e| e.into_inner());
    map.retain(|_, session| session.proxy.strong_count() > 0);
    map.insert(
        (task.to_owned(), channel.to_owned()),
        IndexSession {
            proxy: Arc::downgrade(proxy),
            root: root.to_path_buf(),
            project: project.to_owned(),
            generation,
        },
    );
}

pub(crate) fn index_coverage(task: &str, channel: &str, root: &Path) -> u64 {
    sessions()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&(task.to_owned(), channel.to_owned()))
        .filter(|session| session.root == root)
        .map_or(0, |session| session.generation)
}

/// Cover only the generation observed before the call. A concurrent write
/// or another channel's success cannot make this channel's index fresh.
async fn refresh_index(task: &str, root: &Path, generation: u64) -> BTreeSet<&'static str> {
    let active: Vec<_> = sessions()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .filter(|((owner, _), session)| owner == task && session.root == root)
        .map(|(key, session)| (key.clone(), session.clone()))
        .collect();
    let mut observed = false;
    let mut failures = BTreeSet::new();
    for (key, session) in active {
        let Some(proxy) = session.proxy.upgrade() else {
            continue;
        };
        observed = true;
        if session.generation >= generation {
            continue;
        }
        let reply = proxy
            .runtime_call(
                "index_repository",
                json!({"repo_path":root,"mode":"fast","persistence":false}),
                DEADLINE,
            )
            .await;
        let mut map = sessions().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(current) = map.get_mut(&key).filter(|s| s.proxy.ptr_eq(&session.proxy)) {
            if let Err(reason) = finish_refresh(current, generation, reply) {
                failures.insert(reason);
            }
        }
    }
    if !observed {
        failures.insert("code_index_session_unavailable");
    }
    failures
}

fn finish_refresh(
    session: &mut IndexSession,
    generation: u64,
    reply: Result<Value, cortex_engine::Error>,
) -> Result<(), &'static str> {
    let project = crate::native_mcp::runtime_index_project(reply)?;
    if project != session.project {
        return Err("code_index_project_mismatch");
    }
    session.generation = session.generation.max(generation);
    Ok(())
}

/// The channel's current test-impact hint, if its last quiet period produced one.
pub(crate) fn hint(channel: &str) -> Option<Value> {
    hints()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(channel)
        .cloned()
}

fn set_hint(channel: &str, hint: Option<Value>) {
    let mut map = hints().lock().unwrap_or_else(|e| e.into_inner());
    match hint {
        Some(hint) => {
            map.insert(channel.to_owned(), hint);
        }
        None => {
            map.remove(channel);
        }
    }
}

/// A worker ending does not reset a sibling session's index coverage.
pub(crate) fn clear(channel: &str) {
    set_hint(channel, None);
}

/// Record that a section was left out, durably and without secrets. Failures to record
/// are ignored: a missing record never stops the work.
pub(crate) async fn record_skipped(
    executor: &Arc<cortex_core::store::executor::StoreExecutor>,
    task: &str,
    stage: &'static str,
    skipped: &[(&'static str, &'static str)],
) {
    if skipped.is_empty() {
        return;
    }
    let (task, rows) = (task.to_owned(), skipped.to_vec());
    let Ok(write) = executor.write(move |db| {
        for (section, reason) in &rows {
            cortex_core::lifecycle::event_tx(
                db,
                &task,
                "NATIVE_CODE_INTEL_SKIPPED",
                json!({"stage":stage,"section":section,"reason":reason}),
            )?;
        }
        Ok(())
    }) else {
        return;
    };
    let _ = write.await;
}

/// Refresh the channel's hint after its writes have been quiet for `quiet`: ends with the
/// returned handle. `generation` reads the task's change counter.
pub(crate) fn watch_hint(
    registry: Registry,
    executor: Arc<cortex_core::store::executor::StoreExecutor>,
    task: String,
    channel: String,
    root: PathBuf,
    quiet: Duration,
    poll: Duration,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut done = 0;
        let mut seen = 0;
        let mut since = std::time::Instant::now();
        let mut recorded = BTreeSet::new();
        loop {
            tokio::time::sleep(poll).await;
            let now = crate::native_early_checks::shared().index_generation(&task, &root);
            if now != seen {
                seen = now;
                since = std::time::Instant::now();
            }
            if seen == done || since.elapsed() < quiet {
                continue;
            }
            done = seen;
            let refresh_failures = refresh_index(&task, &root, seen).await;
            let t = task.clone();
            let base = executor
                .read(move |db| {
                    Ok(rusqlite::OptionalExtension::optional(db.query_row(
                        "SELECT json_extract(payload_json,'$.head') FROM runtime_events
                         WHERE task_id=? AND type='EXECUTION_BASELINE' ORDER BY id DESC LIMIT 1",
                        [&t],
                        |r| r.get::<_, Option<String>>(0),
                    ))?
                    .flatten())
                })
                .ok();
            let base = match base {
                Some(read) => read.await.ok().and_then(Result::ok).flatten(),
                None => None,
            };
            let facts = facts(&registry, &root, base.as_deref(), false, true).await;
            set_hint(&channel, facts.tests);
            let mut skipped = facts.skipped;
            for reason in refresh_failures {
                skipped.push(("code_index_refresh", reason));
            }
            let fresh: Vec<_> = skipped
                .into_iter()
                .filter(|row| recorded.insert(*row))
                .collect();
            record_skipped(&executor, &task, "worker_delivery", &fresh).await;
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn graph_queue_wait_is_bounded_and_charged_to_the_session() {
        let gate = tokio::sync::Semaphore::new(0);
        assert!(matches!(
            graph_turn(&gate).await,
            Err("code_index_queue_timeout")
        ));
        let delay = QUEUE_LIMIT / 2;
        let (turn, ()) = tokio::join!(graph_turn(&gate), async {
            tokio::time::sleep(delay).await;
            gate.add_permits(1);
        });
        let (permit, remaining) = turn.unwrap();
        assert_eq!(remaining, DEADLINE - delay);
        assert_eq!(gate.available_permits(), 0);
        drop(permit);
        assert_eq!(gate.available_permits(), 1);
    }

    fn payload() -> Value {
        json!({"changed_total":2,"seed_total":3,"impacted_total":9,
            "seeds":[
                {"qn":"p.src.lib.helper","label":"Function","file":"src/lib.rs","start":1},
                {"qn":"p.src.lib.lonely","label":"Function","file":"src/lib.rs","start":9},
                {"qn":"p.src.lib.busy","label":"Method","file":"src/lib.rs","start":20}],
            "impacted":[
                {"qn":"p.src.lib.a","hop":1,"via_qn":"p.src.lib.helper"},
                {"qn":"p.src.lib.b","hop":1,"via_qn":"p.src.lib.helper"},
                {"qn":"p.src.lib.c","hop":1,"via_qn":"p.src.lib.helper"},
                {"qn":"p.src.lib.d","hop":1,"via_qn":"p.src.lib.helper"},
                {"qn":"p.src.lib.e","hop":1,"via_qn":"p.src.lib.helper"},
                {"qn":"p.src.lib.f","hop":1,"via_qn":"p.src.lib.helper"},
                {"qn":"p.src.lib.g","hop":1,"via_qn":"p.src.lib.busy"},
                {"qn":"p.src.lib.far","hop":2,"via_qn":"p.src.lib.a"}],
            "seed_has_more":false,"impacted_has_more":false})
    }

    #[test]
    fn affected_symbols_rank_by_direct_callers_with_a_derived_risk() {
        let section = affected_symbols(&payload(), "p", None).unwrap();
        let lines: Vec<&str> = section["lines"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            .collect();
        assert_eq!(
            lines,
            [
                "medium src.lib.helper [Function] src/lib.rs:1, direct callers (6): src.lib.a, src.lib.b, src.lib.c, src.lib.d, src.lib.e, +1",
                "low src.lib.busy [Method] src/lib.rs:20, direct callers (1): src.lib.g",
                "low src.lib.lonely [Function] src/lib.rs:9, no direct callers",
            ]
        );
        assert_eq!(section["changed_symbols"], 3);
        assert_eq!(section["truncated"], false);
    }

    #[test]
    fn affected_symbols_are_bounded_and_empty_without_a_changed_symbol() {
        let seeds: Vec<Value> = (0..150)
            .map(|n| json!({"qn":format!("p.s.f{n}"),"label":"Function","file":"s.rs","start":n}))
            .collect();
        let section = affected_symbols(&json!({"seeds":seeds,"impacted":[]}), "p", None).unwrap();
        assert_eq!(section["lines"].as_array().unwrap().len(), LINES);
        assert_eq!(section["truncated"], true);
        assert!(affected_symbols(&json!({"seeds":[],"impacted":[]}), "p", None).is_none());
        assert!(affected_symbols(&json!({}), "p", None).is_none());
    }

    #[test]
    fn a_test_hint_exists_only_when_the_server_selected_tests() {
        let all = json!({"test_impact":{"decision":"run_all","lanes":[]}});
        assert!(test_hint(&all).is_none());
        let some = json!({"test_impact":{"decision":"run_selected","totals":{"tests":2},
            "lanes":[{"lane":"unit","decision":"run_selected","runner_filter":"-p a","suites":["a"]}]}});
        let hint = test_hint(&some).unwrap();
        assert_eq!(hint["suggestion_only"], true);
        assert_eq!(hint["truncated"], false);
        assert!(hint.get("final_full_suite_required").is_none());
        assert_eq!(hint["lanes"][0]["runner_filter"], "-p a");
        assert!(test_hint(&json!({})).is_none());
        assert!(
            test_hint(&json!({"test_impact":{"decision":"run_selected","lanes":[]}})).is_none()
        );
        assert!(test_hint(&json!({"test_impact":{"decision":"unknown","lanes":[{}]}})).is_none());
        let many = json!({"test_impact":{
            "decision":"run_selected","lanes":vec![some["test_impact"]["lanes"][0].clone();9]
        }});
        let hint = test_hint(&many).unwrap();
        assert_eq!(hint["lanes"].as_array().unwrap().len(), 8);
        assert_eq!(hint["truncated"], true);
    }

    #[tokio::test]
    async fn without_the_server_both_sections_are_skipped_with_a_reason() {
        let facts = facts(
            &Registry::default(),
            Path::new("/nonexistent"),
            None,
            true,
            true,
        )
        .await;
        assert!(facts.affected.is_none() && facts.tests.is_none());
        assert_eq!(
            facts.skipped,
            [
                ("affected_symbols", "code_index_not_installed"),
                ("test_impact_hint", "code_index_not_installed")
            ]
        );
    }

    #[test]
    fn a_refresh_that_indexed_the_checkout_returns_the_stale_index_to_fresh() {
        let mut session = IndexSession {
            proxy: std::sync::Weak::new(),
            root: "/checkout".into(),
            project: "p".into(),
            generation: 0,
        };
        let ok = json!({"structuredContent":{"status":"indexed","project":"p"}});
        assert!(finish_refresh(&mut session, 3, Ok(ok)).is_ok());
        assert_eq!(session.generation, 3);
        let wrong = json!({"structuredContent":{"status":"indexed","project":"other"}});
        assert_eq!(
            finish_refresh(&mut session, 4, Ok(wrong)),
            Err("code_index_project_mismatch")
        );
        let aborted = json!({"isError":true,"structuredContent":{
            "status":"aborted_previous_preserved","cause":"semantic_manifest_failed"}});
        assert_eq!(
            finish_refresh(&mut session, 4, Ok(aborted)),
            Err("code_index_semantic_manifest_failed_before_publication")
        );
        assert_eq!(
            finish_refresh(&mut session, 4, Err(cortex_engine::Error::Unknown)),
            Err("code_index_timeout")
        );
        assert_eq!(session.generation, 3);
    }

    #[tokio::test]
    async fn without_a_live_session_the_refresh_reports_why() {
        assert_eq!(
            refresh_index("no-session", Path::new("/checkout"), 1).await,
            BTreeSet::from(["code_index_session_unavailable"])
        );
    }

    #[test]
    fn hints_are_set_and_cleared_per_channel() {
        set_hint("hint-task", Some(json!({"decision":"run_selected"})));
        assert_eq!(hint("hint-task").unwrap()["decision"], "run_selected");
        set_hint("hint-task", None);
        assert!(hint("hint-task").is_none());
    }
}

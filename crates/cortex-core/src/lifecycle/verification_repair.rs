//! Routing of a failed runtime verification by what failed.
//!
//! The runtime's own verification runs every command of the plan on the reviewed
//! bytes. A failed command is one of two kinds, judged from its retained receipt:
//!
//! - **Infrastructure-like** ([`infrastructure_failure`]): the command or a stage of it
//!   hit a wall-clock limit (exit 124 or 137, a `test-fast` stage that exited 124 or
//!   137, the verifier's own deadline) or every failing test failed on a timing
//!   deadline (`Elapsed(())`, `deadline has elapsed`, `exceeded 60s`). The service
//!   reruns only that command once, admitted through the same resource gate as every
//!   verification command (it waits while the host is under memory pressure), and only
//!   a repeat failure counts. Memory pressure after an exclusive rerun goes to
//!   the coordinator for diagnosis before another product change.
//! - **Product**: anything else with complete output (a failed assertion, a compile
//!   error, a lint), and repeat failures outside the diagnostic cases above.
//!
//! A product failure whose failing files every belong to current plan branches goes
//! back to those branches as a targeted repair of the same revision ([`route_tx`]):
//! one `_fix_<cycle>_<node>` execution node per owning branch, with the failed command
//! and its bounded failure excerpt in the objective, the same node shape and routing a
//! review repair uses. The repair is reviewed (a re-review scoped to the repair delta)
//! and verification runs again, the previously failed commands first
//! ([`rerun_first`]); the full set must still pass on the final bytes. A command that
//! already received [`MAX_TARGETED_REPAIRS`] targeted repairs in the task, a failure
//! with no failing file, or a file no branch owns goes to the coordinator with the
//! failure history instead (`VERIFICATION_REPAIR_LIMIT_REACHED`,
//! `VERIFICATION_REPAIR_UNROUTED`).
use super::{diagnosis, domain, event_tx, loop_guard};
use crate::{CoreResult, TaskState};
use rusqlite::{Connection, OptionalExtension, Transaction};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};

/// Recorded when failed verification commands go back to the branches that own them.
pub const ASSIGNED: &str = "VERIFICATION_REPAIR_ASSIGNED";
/// Recorded when a failed command already had its targeted repairs.
pub const LIMIT_REACHED: &str = "VERIFICATION_REPAIR_LIMIT_REACHED";
/// Recorded when a product failure has no branch that owns it.
pub const UNROUTED: &str = "VERIFICATION_REPAIR_UNROUTED";
const MEMORY_RERUN: &str = "memory_pressure_after_exclusive_rerun";
const MEMORY_INSTRUCTION: &str = "What caused the command to fail even when run alone? Compare both receipts with memory measurements at failure time. The marker alone cannot establish resource exhaustion or a product defect. Keep the reviewed files unchanged until the cause is understood. If resources were exhausted, wait for recovery. Keep every required check on the final revision.";
/// Recorded when a failed command passed on its rerun: the flaky test is kept as
/// evidence and no repair cycle opens.
pub const FLAKY_TEST: &str = "VERIFICATION_FLAKY_TEST";
/// Recorded once per command and task when the command was run against the task's base
/// revision, whatever the verdict (including "not checked").
pub const BASE_CHECKED: &str = "VERIFIER_BASE_CHECKED";
/// Recorded when a plan-supplied command fails identically on the task's base revision:
/// the verifier itself is broken, not the product.
pub const VERIFIER_BROKEN: &str = "VERIFIER_BROKEN";
/// Targeted repairs one failing command receives in a task before the coordinator
/// replans with the failure history.
pub const MAX_TARGETED_REPAIRS: usize = 2;
const OUTPUT_TAIL: usize = 256 * 1024;
const MAX_FILES: usize = 16;
const EXCERPT_CHARS: usize = 3000;
const SOURCE_EXTENSIONS: &[&str] = &[
    "rs", "ts", "tsx", "js", "jsx", "mjs", "cjs", "mts", "cts", "py", "go", "sh", "slint", "kt",
    "java", "swift", "c", "h", "cc", "cpp", "hpp", "vue", "svelte", "css", "html",
];

/// Markers of a test that failed on a timing deadline rather than on its assertion,
/// matched on the normalized panic message (`loop_guard::normalize`: lower case,
/// digit runs as `#`).
const DEADLINE_MARKERS: &[&str] = &[
    "elapsed(())",
    "deadline has elapsed",
    "exceeded #s",
    "exceeded #ms",
    "timed out after",
];

/// The retained output text of a verification command's observation.
fn output(observation: &Value) -> String {
    let field = |k: &str| observation[k].as_str().unwrap_or("");
    let text = format!(
        "{}\n{}\n{}",
        field("stdout"),
        field("stderr"),
        field("test_fast_failures")
    );
    let mut start = text.len().saturating_sub(OUTPUT_TAIL);
    while !text.is_char_boundary(start) {
        start += 1;
    }
    text[start..].to_owned()
}

fn infrastructure_scenario(scenario: &str) -> bool {
    if let Some(stage) = scenario.strip_prefix("stage ") {
        return stage.ends_with(" exit 124") || stage.ends_with(" exit 137");
    }
    if scenario.starts_with("restart-failure: deadline") {
        return true;
    }
    match scenario.split_once(" :: ") {
        Some((_, marker)) => DEADLINE_MARKERS.iter().any(|m| marker.contains(m)),
        None => false,
    }
}

/// Why a failed verification command's outcome looks like the host rather than the
/// reviewed work: `command_timeout` (the verifier's own deadline), `time_limit` (exit
/// 124), `killed` (exit 137), `stage_time_limit` (a `test-fast` stage that hit its
/// limit) or `test_deadline` (every failing test failed on a timing deadline). `None`
/// for a pass, an environmental outcome handled by `completion::verifier_environment`,
/// truncated output, or anything that names a real failure (an assertion, a compile
/// error, a lint, a test without a deadline marker).
pub fn infrastructure_failure(observation: &Value) -> Option<&'static str> {
    if observation["failure"] == "command_timeout" {
        return Some("command_timeout");
    }
    if observation["complete"] != true
        || !observation["failure"].is_null()
        || observation["output_truncated"] == true
    {
        return None;
    }
    let code = observation["exit_code"].as_i64()?;
    if code == 0 {
        return None;
    }
    let scenarios = diagnosis::scenarios(&output(observation));
    if !scenarios.is_empty() {
        if !scenarios.iter().all(|s| infrastructure_scenario(s)) {
            return None;
        }
        return Some(if scenarios.iter().all(|s| s.starts_with("stage ")) {
            "stage_time_limit"
        } else {
            "test_deadline"
        });
    }
    match code {
        124 => Some("time_limit"),
        137 => Some("killed"),
        _ => None,
    }
}

/// Diagnostic output markers of a command that ran out of memory. Structured process
/// termination evidence is handled separately by the native verifier. Keep this list to
/// messages a tool emits when it asserts an allocation or OOM failure. In particular,
/// do not include `oom_kill`: that is also a valid test identifier.
const MEMORY_MARKERS: &[&str] = &[
    "out of memory",
    "memory allocation of",
    "cannot allocate memory",
    "oom-kill",
    "oom killer",
    "std::bad_alloc",
    "signal: 9, sigkill",
];

/// Whether one output line is a test runner's identifier or status line. Test names are
/// user-controlled and may contain words such as `oom_kill`, so they cannot provide
/// memory-pressure evidence.
fn is_test_status_line(line: &str) -> bool {
    let line = line.trim_start();
    line.starts_with("test ")
        || line.starts_with("running ")
        || line.starts_with("fail ")
        || line.starts_with("pass ")
        || line.starts_with("----")
}

fn has_memory_pressure_diagnostic(text: &str) -> bool {
    text.lines().any(|line| {
        let line = line.trim().to_ascii_lowercase();
        !is_test_status_line(&line) && MEMORY_MARKERS.iter().any(|marker| line.contains(marker))
    })
}

/// The class of a failed verification command, judged from its retained observation:
///
/// - `timeout`: the command, a stage of it or a test hit a wall-clock limit
///   ([`infrastructure_failure`] other than a bare kill);
/// - `memory_pressure`: out-of-memory markers in the output, or the command was killed
///   (exit 137 or SIGKILL) without a time limit;
/// - `test_failure`: complete output whose failures are identified failing tests (no
///   compile, lint or suite-level error);
/// - `product`: any other complete failure (a compile error, a lint, a failure with no
///   named test).
///
/// `None` for a pass, truncated or incomplete output, and environmental outcomes.
pub fn classify(observation: &Value) -> Option<&'static str> {
    if observation["failure"] == "command_timeout" {
        return Some("timeout");
    }
    if observation["complete"] != true
        || !observation["failure"].is_null()
        || observation["output_truncated"] == true
    {
        return None;
    }
    let signal = observation["signal"].as_i64();
    let code = observation["exit_code"]
        .as_i64()
        .or_else(|| signal.map(|s| 128 + s))?;
    if code == 0 {
        return None;
    }
    let text = output(observation);
    let lower = text.to_lowercase();
    if has_memory_pressure_diagnostic(&text) {
        return Some("memory_pressure");
    }
    match infrastructure_failure(observation) {
        Some("killed") => return Some("memory_pressure"),
        Some(_) => return Some("timeout"),
        None => {}
    }
    if code == 137 || signal == Some(9) {
        return Some("memory_pressure");
    }
    let scenarios = diagnosis::scenarios(&text);
    let compile_error = lower.contains("error[e")
        || lower.contains("could not compile")
        || lower.contains("error ts")
        || lower.contains("error: aborting due to");
    // Scenarios are `test <name>`; a vitest `FAIL` line names a test only when it has
    // the `file > test` form, a bare file or suite line is a suite-level error.
    let named_test = |s: &String| {
        s.strip_prefix("test ")
            .is_some_and(|name| !name.starts_with("fail ") || name.contains(" > "))
    };
    if !scenarios.is_empty() && !compile_error && scenarios.iter().all(named_test) {
        return Some("test_failure");
    }
    Some("product")
}

/// The class when the failure is one the runtime reruns once before it counts
/// (`timeout`, `memory_pressure`, `test_failure`); `None` for a product failure, a pass
/// and anything incomplete.
pub fn rerun_class(observation: &Value) -> Option<&'static str> {
    classify(observation).filter(|class| *class != "product")
}

/// The failing-scenario signature that compares two runs of one command: its
/// scenarios, else the normalized error lines of its output with `roots` (the
/// checkout the command ran in) removed. Empty when the output names no failure.
pub fn failure_signature(observation: &Value, roots: &[String]) -> Vec<String> {
    let text = output(observation);
    let scenarios = diagnosis::scenarios(&text);
    if !scenarios.is_empty() {
        return scenarios;
    }
    let mut lines: BTreeSet<String> = text
        .lines()
        .filter(|l| l.to_lowercase().contains("error"))
        .map(|l| {
            let mut l = l.to_owned();
            for root in roots.iter().filter(|r| !r.is_empty()) {
                l = l.replace(root.trim_end_matches('/'), "");
            }
            loop_guard::normalize(&l)
        })
        .filter(|l| !l.is_empty())
        .collect();
    while lines.len() > 20 {
        lines.pop_last();
    }
    lines.into_iter().collect()
}

/// How a command's run on the task's base revision compares with its failure now:
/// `identical` (the same failing scenarios, so the verifier is broken), `base_passes`,
/// `differs` or `inconclusive` (the base run was incomplete, truncated, or named nothing).
pub fn base_verdict(
    current: &Value,
    current_roots: &[String],
    base: &Value,
    base_roots: &[String],
) -> (&'static str, Vec<String>) {
    if base["complete"] != true
        || !base["failure"].is_null()
        || base["output_truncated"] == true
        || base["exit_code"].as_i64().is_none()
    {
        return ("inconclusive", Vec::new());
    }
    if base["exit_code"] == 0 {
        return ("base_passes", Vec::new());
    }
    if !matches!(classify(base), Some("product" | "test_failure")) {
        return ("inconclusive", Vec::new());
    }
    let (now, then) = (
        failure_signature(current, current_roots),
        failure_signature(base, base_roots),
    );
    if !now.is_empty() && now == then && current["exit_code"] == base["exit_code"] {
        ("identical", now)
    } else {
        ("differs", then)
    }
}

/// The identity of one broken verifier: its command and the failure it shows.
pub fn verifier_fingerprint(argv: &Value, signature: &[String]) -> String {
    loop_guard::key(
        "verifier_broken",
        "",
        &format!("{argv}|{}", signature.join("\n")),
    )
}

/// The instruction the coordinator receives for a verifier that fails the same way on
/// the task's base revision.
pub const BROKEN_INSTRUCTION: &str = "This verification command fails identically on the task's base revision, before any change of this task. The verifier itself is broken: fix or replace the command in the plan's verification (or the project's test setup it depends on), and do not change the product to satisfy it.";

/// Whether the task already ran `argv` against its base revision.
pub fn base_checked(db: &Connection, task: &str, argv: &Value) -> CoreResult<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM runtime_events WHERE task_id=?1 AND type=?2
           AND json_extract(payload_json,'$.argv')=json(?3))",
        (task, BASE_CHECKED, argv.to_string()),
        |r| r.get(0),
    )?)
}

/// Record the one base-revision check of `argv`. `verdict` is one of
/// [`base_verdict`]'s, or `not_checked` with `reason` when an exact base run was not
/// possible (no recorded base, no Git, the run could not start); nothing is inferred.
/// An `identical` verdict also records [`VERIFIER_BROKEN`].
#[allow(clippy::too_many_arguments)]
pub fn record_base_check_tx(
    db: &Transaction<'_>,
    task: &str,
    revision: i64,
    argv: &Value,
    base: Option<&str>,
    verdict: &str,
    reason: Option<&str>,
    signature: &[String],
    base_receipt: Option<&Value>,
) -> CoreResult<()> {
    let fingerprint = (verdict == "identical").then(|| verifier_fingerprint(argv, signature));
    event_tx(
        db,
        task,
        BASE_CHECKED,
        json!({"revision":revision,"argv":argv,"base":base,"verdict":verdict,"reason":reason,
            "fingerprint":fingerprint,"base_receipt":base_receipt}),
    )?;
    if let Some(fingerprint) = fingerprint {
        event_tx(
            db,
            task,
            VERIFIER_BROKEN,
            json!({"revision":revision,"argv":argv,"base":base,"fingerprint":fingerprint,
                "scenarios":signature,"instruction":BROKEN_INSTRUCTION}),
        )?;
    }
    Ok(())
}

/// Records that the runtime reruns `argv` once, alone on the host, because its first
/// outcome was of `class` (`reason` is the finer cause, such as `test_deadline`).
pub fn record_rerun_tx(
    db: &Transaction<'_>,
    task: &str,
    argv: &Value,
    class: &str,
    reason: &str,
    first_receipt: &Value,
) -> CoreResult<()> {
    let (_, revision) = domain::task_tx(db, task)?;
    event_tx(
        db,
        task,
        "VERIFICATION_RERUN",
        json!({"revision":revision,"argv":argv,"reason":reason,"class":class,
            "exclusive":true,"first_receipt":first_receipt}),
    )?;
    Ok(())
}

/// Records a command that failed as a test failure and passed on its rerun. It is
/// evidence of a flaky test; no repair cycle opens for it.
pub fn record_flaky_tx(
    db: &Transaction<'_>,
    task: &str,
    argv: &Value,
    first_receipt: &Value,
    rerun_receipt: &Value,
    scenarios: &[String],
) -> CoreResult<()> {
    let (_, revision) = domain::task_tx(db, task)?;
    event_tx(
        db,
        task,
        FLAKY_TEST,
        json!({"revision":revision,"argv":argv,"first_receipt":first_receipt,
            "rerun_receipt":rerun_receipt,"scenarios":scenarios}),
    )?;
    Ok(())
}

/// The class of each failed check of a verification (by retained receipt), for the
/// failure record.
pub fn failure_classes(db: &Connection, task: &str, checks: &[Value]) -> CoreResult<Vec<Value>> {
    let mut out = Vec::new();
    for check in checks {
        if check["complete"] == true && check["exit_code"] == 0 {
            continue;
        }
        let seen = observation(db, task, check["receipt_ref"].as_str().unwrap_or(""))?;
        let class = classify(&seen).unwrap_or("unclassified");
        out.push(json!({"argv":check["argv"],"class":class}));
    }
    Ok(out)
}

/// Bind the two native outputs to the same verification run, slot and reviewed
/// bytes. A previous plan's rerun of the same argv cannot identify this pair.
pub(super) fn memory_rerun_evidence(
    db: &Connection,
    task: &str,
    check: &Value,
) -> CoreResult<Option<Value>> {
    let rows = db.prepare(
        "SELECT e.id,a.result_json,b.result_json,json_extract(e.payload_json,'$.class')
         FROM runtime_requests b JOIN runtime_requests a
           ON a.task_id=b.task_id AND a.actor=b.actor AND a.operation=b.operation
          AND substr(b.request_key,-6)=':rerun' AND a.request_key=substr(b.request_key,1,length(b.request_key)-6)
         JOIN runtime_events e ON e.task_id=b.task_id AND e.type='VERIFICATION_RERUN'
          AND e.actor='runtime' AND json_extract(e.payload_json,'$.exclusive')=1
          AND json_extract(e.payload_json,'$.first_receipt')=json_extract(a.result_json,'$.tool_call_ref')
         WHERE b.task_id=?1 AND b.actor='native-verifier-output' AND b.operation='native_command_output'
           AND json_extract(b.result_json,'$.tool_call_ref')=?2
           AND json_extract(e.payload_json,'$.revision')=?3 AND json_extract(e.payload_json,'$.argv')=json(?4)
           AND json_type(e.payload_json,'$.class')='text'
           AND NOT EXISTS(SELECT 1 FROM runtime_requests x WHERE x.task_id=b.task_id AND x.actor=b.actor
             AND x.operation=b.operation AND x.request_key NOT IN (a.request_key,b.request_key)
             AND json_extract(x.result_json,'$.tool_call_ref') IN (?2,json_extract(a.result_json,'$.tool_call_ref')))
           AND e.id>coalesce((SELECT max(id) FROM runtime_events WHERE task_id=?1 AND type IN
             ('VERIFICATION_FAILED','VERIFICATION_PASSED','PLAN_ACCEPTED','TASK_REOPENED','USER_STEERING')),0)
         LIMIT 2",
    )?.query_map(
        (task, check["receipt_ref"].as_str(), check["revision"].as_i64(), check["argv"].to_string()),
        |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, String>(3)?)),
    )?.collect::<Result<Vec<_>, _>>()?;
    let [(event, first, second, first_class)] = rows.as_slice() else {
        return Ok(None);
    };
    let first: Value = serde_json::from_str(first)?;
    let second: Value = serde_json::from_str(second)?;
    if first["tool_call_ref"].as_str().is_none_or(str::is_empty)
        || first["tool_call_ref"] == second["tool_call_ref"]
        || first["run"].as_str().is_none_or(str::is_empty)
        || first["run"] != second["run"]
        || rerun_class(&first["observation"]) != Some(first_class.as_str())
        || classify(&second["observation"]) != Some("memory_pressure")
        || first["observed_checkout_digest"] != second["observed_checkout_digest"]
        || first["checkout"] != second["checkout"]
        || second["observation"]["exit_code"] != check["exit_code"]
        || [&first, &second].iter().any(|r| {
            r["argv"] != check["argv"]
                || r.get("task").is_some_and(|id| id != task)
                || r["revision_digest"] != check["revision_digest"]
                || r["owner_epoch"] != check["owner_epoch"]
                || r["revision"] != check["revision"]
                || r["truncated"] == true
                || r["output_truncated"] == true
                || r["observation"]["truncated"] == true
        })
    {
        return Ok(None);
    }
    let previous: Option<i64> = db.query_row(
        "SELECT e.id FROM runtime_events e JOIN json_each(e.payload_json,'$.memory_pressure_reruns') c
         JOIN runtime_events r ON r.task_id=e.task_id AND r.type='VERIFICATION_RERUN' AND r.actor='runtime'
           AND r.id=json_extract(c.value,'$.rerun_event') AND r.id<e.id
           AND json_extract(r.payload_json,'$.exclusive')=1
           AND json_extract(r.payload_json,'$.first_receipt')=json_extract(c.value,'$.first_receipt')
           AND json_extract(r.payload_json,'$.revision')=json_extract(e.payload_json,'$.revision')
           AND json_extract(r.payload_json,'$.argv')=json(?2)
         WHERE e.task_id=?1 AND e.actor='runtime' AND e.type='VERIFICATION_FAILED'
           AND r.id>coalesce((SELECT max(id) FROM runtime_events WHERE task_id=?1
             AND type IN ('VERIFICATION_PASSED','TASK_REOPENED','USER_STEERING','AUTOMATIC_CAP_RENEWED')),0)
           AND json_extract(c.value,'$.argv')=json(?2) AND json_extract(c.value,'$.exit_code')=?3
           AND json_extract(c.value,'$.revision_digest')=json_extract(e.payload_json,'$.revision_digest')
           AND EXISTS(SELECT 1 FROM json_each(e.payload_json,'$.checks') k
             WHERE json_extract(k.value,'$.receipt_ref')=json_extract(c.value,'$.rerun_receipt')
             AND json_extract(k.value,'$.exit_code')=?3 AND json_extract(k.value,'$.argv')=json(?2))
         ORDER BY e.id DESC LIMIT 1",
        (task, check["argv"].to_string(), check["exit_code"].as_i64()),
        |r| r.get(0),
    ).optional()?;
    let marker = |receipt: &Value| {
        output(&receipt["observation"])
            .lines()
            .find(|line| has_memory_pressure_diagnostic(line))
            .map(|line| {
                super::completion::redact_diagnostic_line(line)
                    .chars()
                    .take(300)
                    .collect::<String>()
            })
    };
    Ok(Some(json!({
        "argv":check["argv"],"revision":check["revision"],"revision_digest":check["revision_digest"],
        "observed_checkout_digest":second["observed_checkout_digest"],"rerun_event":event,
        "first_receipt":first["tool_call_ref"],"first_exit_code":first["observation"]["exit_code"],
        "first_class":first_class,"first_marker":marker(&first),
        "rerun_receipt":second["tool_call_ref"],"exit_code":check["exit_code"],
        "rerun_marker":marker(&second),"previous_failure_event":previous,
        "memory_at_failure":"unobserved"
    })))
}

/// Whether `argv` failing with `signature` is a verifier recorded as broken in the task.
fn broken_verifier(
    db: &Connection,
    task: &str,
    argv: &Value,
    signature: &[String],
) -> CoreResult<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM runtime_events WHERE task_id=?1 AND type=?2
           AND json_extract(payload_json,'$.argv')=json(?3) AND json_extract(payload_json,'$.fingerprint')=?4)",
        (task, VERIFIER_BROKEN, argv.to_string(), verifier_fingerprint(argv, signature)),
        |r| r.get(0),
    )?)
}

/// Project-relative source files named where a failure is reported: a panic location,
/// a compiler or linter `-->` location, a test runner's failed file. Absolute paths
/// inside one of `roots` become relative; anything else outside the project, a
/// dependency or a build output is left out. Sorted and bounded.
pub fn failing_files(output: &str, roots: &[String]) -> Vec<String> {
    let mut files = BTreeSet::new();
    for line in output.lines() {
        let lower = line.to_lowercase();
        let reported = lower.contains("panicked at ")
            || lower.contains("--> ")
            || lower.trim_start().starts_with("fail ")
            || line.contains('❯')
            || lower.contains("error");
        if !reported {
            continue;
        }
        for token in line.split(|c: char| c.is_whitespace() || "()[]{}<>\"'`,;❯".contains(c)) {
            if let Some(path) = source_path(token, roots) {
                files.insert(path);
            }
        }
    }
    files.into_iter().take(MAX_FILES).collect()
}

fn source_path(token: &str, roots: &[String]) -> Option<String> {
    // Drop a trailing `:line:column:` location.
    let mut path = token.trim_end_matches(':');
    while let Some((head, tail)) = path.rsplit_once(':') {
        if !tail.is_empty() && tail.chars().all(|c| c.is_ascii_digit()) {
            path = head;
        } else {
            break;
        }
    }
    let ext = path.rsplit_once('.').map(|(_, e)| e)?;
    if !SOURCE_EXTENSIONS.contains(&ext) {
        return None;
    }
    let mut relative = path;
    if relative.starts_with('/') {
        relative = roots.iter().find_map(|root| {
            relative
                .strip_prefix(root.trim_end_matches('/'))
                .and_then(|rest| rest.strip_prefix('/'))
        })?;
    }
    let relative = relative.trim_start_matches("./");
    let excluded = relative.is_empty()
        || relative.starts_with('/')
        || relative.contains("://")
        || relative.contains(['$', '~', '\\', '*'])
        || relative
            .split('/')
            .any(|part| matches!(part, "" | "." | ".." | "node_modules" | "target" | ".cargo"));
    (!excluded).then(|| relative.to_owned())
}

fn observation(db: &Connection, task: &str, receipt: &str) -> CoreResult<Value> {
    let raw: Option<String> = db
        .query_row(
            "SELECT json_extract(result_json,'$.observation') FROM runtime_requests
             WHERE task_id=? AND actor='native-verifier-output' AND operation='native_command_output'
               AND json_extract(result_json,'$.tool_call_ref')=? LIMIT 1",
            (task, receipt),
            |r| r.get(0),
        )
        .optional()?
        .flatten();
    Ok(raw
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or(Value::Null))
}

/// Whether the runtime already reran `argv` in the verification run that recorded
/// `event` (a `VERIFICATION_RERUN` after the previous verification outcome).
fn rerun_in_run(
    db: &Connection,
    task: &str,
    revision: i64,
    argv: &Value,
    event: i64,
) -> CoreResult<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM runtime_events WHERE task_id=?1 AND type='VERIFICATION_RERUN'
           AND json_extract(payload_json,'$.revision')=?2 AND json_extract(payload_json,'$.argv')=json(?3)
           AND id<?4 AND id>coalesce((SELECT max(id) FROM runtime_events WHERE task_id=?1
               AND type IN ('VERIFICATION_PASSED','VERIFICATION_FAILED') AND id<?4),0))",
        (task, revision, argv.to_string(), event),
        |r| r.get(0),
    )?)
}

fn roots(db: &Connection, task: &str, check: &Value) -> CoreResult<Vec<String>> {
    let mut roots: Vec<String> = Vec::new();
    if let Some(cwd) = check["cwd"].as_str() {
        roots.push(cwd.to_owned());
    }
    let stored: Vec<String> = db
        .prepare(
            "SELECT project_root FROM tasks WHERE id=?1 AND project_root IS NOT NULL
             UNION SELECT workspace_root FROM task_workspaces WHERE task_id=?1 AND workspace_root IS NOT NULL",
        )?
        .query_map([task], |r| r.get(0))?
        .collect::<Result<_, _>>()?;
    roots.extend(stored);
    // The longest root first, so a nested checkout wins over its parent.
    roots.sort_by_key(|root| std::cmp::Reverse(root.len()));
    roots.dedup();
    Ok(roots)
}

/// Earlier targeted repairs of the task (since it was last reopened), oldest first.
fn prior_repairs(db: &Connection, task: &str) -> CoreResult<Vec<(i64, Value)>> {
    let rows = db
        .prepare(
            "SELECT id,payload_json FROM runtime_events WHERE task_id=?1 AND type=?2
               AND id>coalesce((SELECT max(id) FROM runtime_events WHERE task_id=?1 AND type='TASK_REOPENED'),0)
             ORDER BY id",
        )?
        .query_map((task, ASSIGNED), |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows
        .into_iter()
        .filter_map(|(id, raw)| serde_json::from_str(&raw).ok().map(|v| (id, v)))
        .collect())
}

fn excerpt(verification: &Value, argv: &Value, observation: &Value) -> String {
    let recorded = verification["diagnostics"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|d| d["argv"] == *argv)
        .and_then(|d| d["excerpt"].as_str())
        .map(str::to_owned);
    let text = recorded.unwrap_or_else(|| diagnosis::scenarios(&output(observation)).join("\n"));
    text.chars().take(EXCERPT_CHARS).collect()
}

fn unrouted_tx(
    db: &Transaction<'_>,
    task: &str,
    revision: i64,
    event: i64,
    reason: &str,
    detail: Value,
) -> CoreResult<bool> {
    event_tx(
        db,
        task,
        UNROUTED,
        json!({"revision":revision,"verification_event":event,"reason":reason,"detail":detail}),
    )?;
    Ok(false)
}

/// Route the failed verification `event` (payload `verification`) of `revision` as a
/// targeted repair when every failure is a product failure in files current branches
/// own and no failing command is past [`MAX_TARGETED_REPAIRS`]. Creates one fix node
/// per owning branch, records [`ASSIGNED`] and moves the task to EXECUTING. Returns
/// false, having changed no state, when the coordinator route applies.
pub fn route_tx(
    db: &Transaction<'_>,
    task: &str,
    revision: i64,
    event: i64,
    verification: &Value,
) -> CoreResult<bool> {
    if domain::task_tx(db, task)? != (TaskState::Verifying, revision) {
        return Ok(false);
    }
    let failed: Vec<&Value> = verification["checks"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|c| !(c["complete"] == true && c["exit_code"] == 0))
        .collect();
    if failed.is_empty() {
        return Ok(false);
    }
    if let Some(evidence) = verification["memory_pressure_reruns"].as_array() {
        let commands: Vec<_> = evidence.iter().map(|item| &item["argv"]).collect();
        return unrouted_tx(
            db,
            task,
            revision,
            event,
            MEMORY_RERUN,
            json!({"commands":commands,"instruction":MEMORY_INSTRUCTION,"evidence":evidence}),
        );
    }
    // Product failures to repair, and infrastructure-like failures this run did not
    // rerun (an earlier failure already failed the run): those are rerun first next time.
    let mut product: Vec<(&Value, Value)> = Vec::new();
    let mut pending_infrastructure: Vec<Value> = Vec::new();
    for check in &failed {
        let observed = check["complete"] == true
            && check["failure"].is_null()
            && check["output_truncated"] != true
            && check["truncated"] != true
            && check["exit_code"]
                .as_i64()
                .is_some_and(|code| (1..126).contains(&code) || code == 137);
        if !observed {
            return unrouted_tx(
                db,
                task,
                revision,
                event,
                "incomplete_check",
                json!({"argv":check["argv"],"exit_code":check["exit_code"],"failure":check["failure"]}),
            );
        }
        let seen = observation(db, task, check["receipt_ref"].as_str().unwrap_or(""))?;
        if rerun_class(&seen).is_some() && !rerun_in_run(db, task, revision, &check["argv"], event)?
        {
            pending_infrastructure.push(check["argv"].clone());
            continue;
        }
        if classify(&seen) == Some("memory_pressure") {
            // A missing or ambiguous pair cannot justify a product repair either.
            return unrouted_tx(
                db,
                task,
                revision,
                event,
                "memory_pressure_receipts_unconfirmed",
                json!({"commands":[check["argv"]],"instruction":MEMORY_INSTRUCTION}),
            );
        }
        product.push((check, seen));
    }
    if product.is_empty() {
        return unrouted_tx(
            db,
            task,
            revision,
            event,
            "infrastructure_only",
            json!({"commands":pending_infrastructure}),
        );
    }
    // A command that fails identically on the task's base revision is a broken verifier:
    // the coordinator fixes the verifier, no branch repairs the product for it.
    let mut broken = Vec::new();
    for (check, seen) in &product {
        let signature = failure_signature(seen, &roots(db, task, check)?);
        if !signature.is_empty() && broken_verifier(db, task, &check["argv"], &signature)? {
            broken.push(check["argv"].clone());
        }
    }
    if !broken.is_empty() {
        return unrouted_tx(
            db,
            task,
            revision,
            event,
            "verifier_broken",
            json!({"commands":broken,"instruction":BROKEN_INSTRUCTION}),
        );
    }
    let prior = prior_repairs(db, task)?;
    let attempts = |argv: &Value| {
        prior
            .iter()
            .filter(|(_, p)| {
                p["commands"]
                    .as_array()
                    .is_some_and(|commands| commands.contains(argv))
            })
            .count()
    };
    let exhausted: Vec<Value> = product
        .iter()
        .map(|(check, _)| &check["argv"])
        .filter(|argv| attempts(argv) >= MAX_TARGETED_REPAIRS)
        .cloned()
        .collect();
    if !exhausted.is_empty() {
        let history: Vec<Value> = prior
            .iter()
            .filter(|(_, p)| {
                p["commands"]
                    .as_array()
                    .is_some_and(|commands| exhausted.iter().any(|argv| commands.contains(argv)))
            })
            .map(|(id, p)| {
                json!({"event":id,"verification_event":p["verification_event"],"attempt":p["attempt"],
                    "fixes":p["fixes"],"commands":p["commands"]})
            })
            .collect();
        event_tx(
            db,
            task,
            LIMIT_REACHED,
            json!({"revision":revision,"verification_event":event,"commands":exhausted,
                "limit":MAX_TARGETED_REPAIRS,"repairs":history}),
        )?;
        return Ok(false);
    }
    // Each owning branch with the failures (command, its files there, excerpt) it repairs.
    let mut grouped: BTreeMap<String, Vec<(Value, Vec<String>, String)>> = BTreeMap::new();
    let mut routes = Vec::new();
    for (check, seen) in &product {
        let files = failing_files(&output(seen), &roots(db, task, check)?);
        if files.is_empty() {
            return unrouted_tx(
                db,
                task,
                revision,
                event,
                "no_failing_file",
                json!({"argv":check["argv"]}),
            );
        }
        let Some(owners) = super::review::verification_failure_owners(db, task, revision, &files)?
        else {
            return unrouted_tx(
                db,
                task,
                revision,
                event,
                "unowned_files",
                json!({"argv":check["argv"],"files":files}),
            );
        };
        let text = excerpt(verification, &check["argv"], seen);
        routes.push(
            json!({"argv":check["argv"],"files":files,"nodes":owners.keys().collect::<Vec<_>>()}),
        );
        for (node, owned) in owners {
            grouped
                .entry(node)
                .or_default()
                .push((check["argv"].clone(), owned, text.clone()));
        }
    }
    let cycle: i64 = db.query_row(
        "SELECT review_cycle FROM runtime_tasks WHERE task_id=?",
        [task],
        |r| r.get(0),
    )?;
    let plan: Value = {
        let raw: Option<String> = db.query_row(
            "SELECT plan_json FROM runtime_tasks WHERE task_id=?",
            [task],
            |r| r.get(0),
        )?;
        serde_json::from_str(raw.as_deref().unwrap_or("{}"))?
    };
    let mut nodes = Vec::new();
    for node in grouped.keys() {
        let fix = format!("_fix_{cycle}_{node}");
        let exists: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM runtime_nodes WHERE task_id=? AND revision=? AND node_id=?)",
            (task, revision, &fix),
            |r| r.get(0),
        )?;
        if exists {
            return unrouted_tx(
                db,
                task,
                revision,
                event,
                "repair_node_exists",
                json!({"node":fix}),
            );
        }
        let (role, scope, assignment): (String, String, Option<String>) = db.query_row(
            "SELECT role,scope_json,assignment_ref FROM runtime_nodes
             WHERE task_id=? AND revision=? AND node_id=? AND stage='execution'",
            (task, revision, node),
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?;
        let scope =
            crate::scheduler::policy::effective_scope_tx(db, task, assignment.as_deref(), &scope)?;
        nodes.push((node.clone(), fix, role, scope));
    }
    let attempt = product
        .iter()
        .map(|(check, _)| attempts(&check["argv"]))
        .max()
        .unwrap_or(0)
        + 1;
    let mut fixes = Vec::new();
    for (node, fix, role, scope) in nodes {
        let items = &grouped[&node];
        let mut objective = String::from(
            "The runtime's final verification of this revision failed after the review approved it. Repair the failure within your assigned scope:\n",
        );
        let mut files = Vec::new();
        for (argv, owned, text) in items {
            let command = argv
                .as_array()
                .map(|parts| {
                    parts
                        .iter()
                        .map(|p| p.as_str().unwrap_or_default())
                        .collect::<Vec<_>>()
                        .join(" ")
                })
                .unwrap_or_default();
            objective.push_str(&format!(
                "- Command: {command}\n  Failing files in your scope: {}\n  Failure excerpt:\n{}\n",
                owned.join(", "),
                text.lines()
                    .map(|line| format!("    {line}"))
                    .collect::<Vec<_>>()
                    .join("\n")
            ));
            files.extend(owned.iter().cloned());
        }
        objective.push_str(
            "\nFind the cause from the excerpt, fix it, and run the failing test or check itself before reporting. Leave unrelated issues alone and report any required change outside your scope. In your report, list every changed project-relative path and your verification. The runtime reruns the failed commands first, then the full verification.\n",
        );
        db.execute(
            "INSERT INTO runtime_nodes(task_id,revision,node_id,role,objective,dependencies_json,scope_json,stage,status)
             VALUES (?,?,?,'worker-general',?,?,?,'execution','pending')",
            (task, revision, &fix, objective, json!([node]).to_string(), json!(scope).to_string()),
        )?;
        let routing = super::review::repair_routing(
            &plan,
            &node,
            &role,
            &scope,
            &files,
            "runtime_verification_repair",
        );
        super::plan::record_node_routing_tx(db, task, &fix, &routing)?;
        fixes.push(fix);
    }
    let commands: Vec<Value> = product.iter().map(|(c, _)| c["argv"].clone()).collect();
    let mut rerun_first = commands.clone();
    for argv in pending_infrastructure {
        if !rerun_first.contains(&argv) {
            rerun_first.push(argv);
        }
    }
    // The re-review that follows covers the repair, not the same review problem coming
    // back: the review cycle counter restarts like a review raising a new problem.
    event_tx(
        db,
        task,
        "REVIEW_CYCLE_RESET",
        json!({"review":Value::Null,"revision":revision,"base":cycle,"reason":"verification_repair"}),
    )?;
    let key = loop_guard::key(
        "verification_repair",
        "",
        &commands
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("|"),
    );
    event_tx(
        db,
        task,
        ASSIGNED,
        json!({"revision":revision,"verification_event":event,"attempt":attempt,
            "limit":MAX_TARGETED_REPAIRS,"fixes":fixes,"commands":commands,
            "rerun_first":rerun_first,"routes":routes,"key":key}),
    )?;
    domain::state_tx(db, task, TaskState::Executing, None)?;
    Ok(true)
}

/// The commands the next verification of the current revision runs first: those of
/// the targeted repair not yet followed by a verification outcome.
pub fn rerun_first(db: &Connection, task: &str) -> CoreResult<Vec<Value>> {
    let raw: Option<String> = db
        .query_row(
            "SELECT e.payload_json FROM runtime_events e JOIN runtime_tasks t ON t.task_id=e.task_id
             WHERE e.task_id=?1 AND e.type=?2 AND json_extract(e.payload_json,'$.revision')=t.revision
               AND NOT EXISTS(SELECT 1 FROM runtime_events v WHERE v.task_id=?1 AND v.id>e.id
                   AND v.type IN ('VERIFICATION_PASSED','VERIFICATION_FAILED','PLAN_ACCEPTED','TASK_REOPENED'))
             ORDER BY e.id DESC LIMIT 1",
            (task, ASSIGNED),
            |r| r.get(0),
        )
        .optional()?;
    Ok(raw
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        .and_then(|v| v["rerun_first"].as_array().cloned())
        .unwrap_or_default())
}

/// The targeted repairs since the latest passing verification, with any limit or
/// unrouted decision, for the coordinator's view of the failure history.
pub fn history(db: &Connection, task: &str) -> CoreResult<Vec<Value>> {
    let rows = db
        .prepare(
            "SELECT id,type,payload_json FROM runtime_events WHERE task_id=?1 AND type IN (?2,?3,?4)
               AND id>coalesce((SELECT max(id) FROM runtime_events WHERE task_id=?1 AND type='VERIFICATION_PASSED'),0)
             ORDER BY id DESC LIMIT 6",
        )?
        .query_map((task, ASSIGNED, LIMIT_REACHED, UNROUTED), |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows
        .into_iter()
        .rev()
        .filter_map(|(id, kind, raw)| {
            let v: Value = serde_json::from_str(&raw).ok()?;
            Some(match kind.as_str() {
                ASSIGNED => {
                    json!({"event":id,"type":kind,"verification_event":v["verification_event"],
                    "attempt":v["attempt"],"fixes":v["fixes"],"commands":v["commands"]})
                }
                LIMIT_REACHED => {
                    json!({"event":id,"type":kind,"verification_event":v["verification_event"],
                    "commands":v["commands"],"limit":v["limit"]})
                }
                _ if v["reason"] == MEMORY_RERUN
                    || v["reason"] == "memory_pressure_receipts_unconfirmed" =>
                {
                    json!({"event":id,"type":kind,"verification_event":v["verification_event"],
                    "reason":v["reason"],"commands":v["detail"]["commands"],
                    "instruction":v["detail"]["instruction"],"evidence":v["detail"]["evidence"]})
                }
                _ if v["reason"] == "verifier_broken" => {
                    json!({"event":id,"type":kind,"verification_event":v["verification_event"],
                    "reason":v["reason"],"commands":v["detail"]["commands"],
                    "instruction":v["detail"]["instruction"]})
                }
                _ => json!({"event":id,"type":kind,"verification_event":v["verification_event"],
                    "reason":v["reason"]}),
            })
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn observed(code: i64, stdout: &str) -> Value {
        json!({"complete":true,"exit_code":code,"failure":null,"output_truncated":false,"stdout":stdout,"stderr":""})
    }

    #[test]
    fn memory_rerun_history_requires_a_bound_pair_in_the_current_steering_window() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE runtime_events(id INTEGER PRIMARY KEY,task_id TEXT,actor TEXT,type TEXT,payload_json TEXT);
             CREATE TABLE runtime_requests(task_id TEXT,actor TEXT,request_key TEXT,operation TEXT,result_json TEXT);"
        ).unwrap();
        let argv = json!(["cargo", "test"]);
        let event = |id, kind, payload: Value| {
            db.execute(
                "INSERT INTO runtime_events VALUES (?,'t','runtime',?,?)",
                (id, kind, payload.to_string()),
            )
            .unwrap();
        };
        let rerun = |revision, first: &str| {
            json!({"revision":revision,"argv":argv,
            "exclusive":true,"class":"memory_pressure","first_receipt":first})
        };
        event(1, "VERIFICATION_RERUN", rerun(1, "old-first"));
        let prior = json!({"revision":1,"revision_digest":"old","failure_classes":[
            {"class":"memory_pressure","argv":argv}],
            "checks":[{"argv":argv,"exit_code":1,"receipt_ref":"old-second"}]});
        event(2, "VERIFICATION_FAILED", prior.clone());
        event(4, "VERIFICATION_RERUN", rerun(2, "first"));
        let check = json!({"revision":2,"revision_digest":"current","owner_epoch":1,
            "argv":argv,"exit_code":1,"receipt_ref":"second"});
        for (key, reference) in [("run:0", "first"), ("run:0:rerun", "second")] {
            let receipt = json!({"tool_call_ref":reference,"argv":argv,"run":"run","revision":2,
                "revision_digest":"current","owner_epoch":1,"observation":observed(1,"out of memory")});
            db.execute("INSERT INTO runtime_requests VALUES ('t','native-verifier-output',?,'native_command_output',?)",
                (key,receipt.to_string())).unwrap();
        }
        let read = || memory_rerun_evidence(&db, "t", &check).unwrap();
        assert!(read().unwrap()["previous_failure_event"].is_null());
        let mut bound = prior;
        bound["memory_pressure_reruns"] = json!([{"argv":argv,"exit_code":1,
            "revision_digest":"old","rerun_event":1,"first_receipt":"old-first","rerun_receipt":"old-second"}]);
        db.execute(
            "UPDATE runtime_events SET payload_json=? WHERE id=2",
            [bound.to_string()],
        )
        .unwrap();
        assert_eq!(read().unwrap()["previous_failure_event"], 2);
        db.execute("UPDATE runtime_events SET task_id='other' WHERE id=1", [])
            .unwrap();
        assert!(read().unwrap()["previous_failure_event"].is_null());
        db.execute("UPDATE runtime_events SET task_id='t' WHERE id=1", [])
            .unwrap();
        event(3, "USER_STEERING", json!({"text":"changed requirement"}));
        assert!(read().unwrap()["previous_failure_event"].is_null());
        db.execute("UPDATE runtime_requests SET result_json=json_set(result_json,'$.run','stale') WHERE request_key='run:0'",[]).unwrap();
        assert!(read().is_none());
    }

    #[test]
    fn a_timing_deadline_or_stage_limit_is_infrastructure_like() {
        // cortex t_5181 609926: one flaky `Elapsed` test and a stage at its time limit.
        let elapsed = "test-fast: step=1 stage=cargo exit=101\n\
            test native_driver::verification::cargo_provenance_tests::host_verification ... FAILED\n\
            thread 'native_driver::verification::cargo_provenance_tests::host_verification' (3938840) panicked at crates/workspace-service/src/native_driver/verification.rs:1148:19:\n\
            independent assignment blocked by the verifier: Elapsed(())\n";
        assert_eq!(
            infrastructure_failure(&observed(1, elapsed)),
            Some("test_deadline")
        );
        let stage = "test-fast: step=1 stage=ui exit=124\nStep 1: exit=124, 600.01s\n";
        assert_eq!(
            infrastructure_failure(&observed(1, stage)),
            Some("stage_time_limit")
        );
        let exceeded = "thread 'main' (3136536) panicked at crates/workspace-service/tests/native_sessions.rs:16540:13:\n\
            native session case exceeded 60s: inline_result_is_published_once()\n";
        assert_eq!(
            infrastructure_failure(&observed(101, exceeded)),
            Some("test_deadline")
        );
        assert_eq!(
            infrastructure_failure(&observed(124, "")),
            Some("time_limit")
        );
        assert_eq!(infrastructure_failure(&observed(137, "")), Some("killed"));
        assert_eq!(
            infrastructure_failure(&json!({"complete":false,"failure":"command_timeout"})),
            Some("command_timeout")
        );
    }

    #[test]
    fn an_assertion_compile_error_or_mixed_failure_is_a_product_failure() {
        let assertion = "test pins::tests::consistent ... FAILED\n\
            thread 'pins::tests::consistent' (1) panicked at crates/cortex-xtask/src/pins.rs:418:9:\n\
            assertion `left == right` failed\n";
        assert_eq!(infrastructure_failure(&observed(101, assertion)), None);
        let mixed = format!(
            "{assertion}thread 'other' (2) panicked at src/a.rs:1:1:\nindependent: Elapsed(())\n"
        );
        assert_eq!(infrastructure_failure(&observed(101, &mixed)), None);
        let compile = "error[E0308]: mismatched types\n  --> src/lib.rs:3:5\n";
        assert_eq!(infrastructure_failure(&observed(101, compile)), None);
        assert_eq!(infrastructure_failure(&observed(1, "")), None);
        let mut truncated = observed(124, "");
        truncated["output_truncated"] = json!(true);
        assert_eq!(infrastructure_failure(&truncated), None);
        assert_eq!(infrastructure_failure(&observed(0, "")), None);
    }

    #[test]
    fn a_failed_command_is_classified_by_what_its_output_shows() {
        let test = "test a::b ... FAILED\nthread 'a::b' (1) panicked at src/a.rs:1:1:\nassertion `left == right` failed\n";
        assert_eq!(classify(&observed(101, test)), Some("test_failure"));
        let vitest = " FAIL  tests/ui.test.ts > suite > case\nAssertionError: expected 1 to be 2\n";
        assert_eq!(classify(&observed(1, vitest)), Some("test_failure"));
        // A suite-level failure and a compile error are product failures.
        let suite =
            " FAIL  tests/ui.test.ts [ tests/ui.test.ts ]\nError: Failed to resolve import\n";
        assert_eq!(classify(&observed(1, suite)), Some("product"));
        let compile = "error[E0308]: mismatched types\n  --> src/lib.rs:3:5\ntest x ... FAILED\n";
        assert_eq!(classify(&observed(101, compile)), Some("product"));
        assert_eq!(classify(&observed(1, "lint failed\n")), Some("product"));
        // Wall-clock limits.
        assert_eq!(classify(&observed(124, "")), Some("timeout"));
        assert_eq!(
            classify(&json!({"complete":false,"failure":"command_timeout"})),
            Some("timeout")
        );
        let elapsed = "test t ... FAILED\nthread 't' (1) panicked at src/a.rs:1:1:\nElapsed(())\n";
        assert_eq!(classify(&observed(101, elapsed)), Some("timeout"));
        // Memory: a kill, or out-of-memory markers whatever the exit code.
        assert_eq!(classify(&observed(137, "")), Some("memory_pressure"));
        let mut killed = observed(1, "");
        killed["exit_code"] = Value::Null;
        killed["signal"] = json!(9);
        assert_eq!(classify(&killed), Some("memory_pressure"));
        for marker in [
            "memory allocation of 8589934592 bytes failed\n",
            "error: process didn't exit successfully: (signal: 9, SIGKILL: kill)\n",
            "fatal: Cannot allocate memory\n",
            "FATAL ERROR: JavaScript heap out of memory\n",
            "Memory cgroup out of memory: oom-kill:constraint=CONSTRAINT_MEMCG\n",
        ] {
            assert_eq!(
                classify(&observed(134, marker)),
                Some("memory_pressure"),
                "{marker}"
            );
        }
        // A passing test may contain an OOM-looking identifier. Its name and status are
        // not host evidence, so a separate failed assertion remains a test failure.
        let named_marker = concat!(
            "running 2 tests\n",
            "test oom_kill ... ok\n",
            "test unrelated_failure ... FAILED\n",
            "thread 'unrelated_failure' panicked at src/a.rs:1:1:\n",
            "assertion `left == right` failed\n",
        );
        assert_eq!(classify(&observed(101, named_marker)), Some("test_failure"));
        // Passes, truncated output and environmental failures are not classified.
        assert_eq!(classify(&observed(0, "")), None);
        let mut truncated = observed(101, test);
        truncated["output_truncated"] = json!(true);
        assert_eq!(classify(&truncated), None);
        assert_eq!(
            classify(&json!({"complete":false,"failure":"program_not_found"})),
            None
        );
        // Reruns cover everything except a product failure.
        assert_eq!(rerun_class(&observed(101, test)), Some("test_failure"));
        assert_eq!(rerun_class(&observed(137, "")), Some("memory_pressure"));
        assert_eq!(rerun_class(&observed(1, "lint failed\n")), None);
    }

    #[test]
    fn a_base_run_is_judged_by_the_same_failure_scenarios() {
        let failing = "test a::b ... FAILED\nthread 'a::b' (1) panicked at /work/head/src/a.rs:1:1:\nassertion failed: x == 1\n";
        let base_same = "test a::b ... FAILED\nthread 'a::b' (9) panicked at /work/base/src/a.rs:1:1:\nassertion failed: x == 1\n";
        let other = "test c::d ... FAILED\nthread 'c::d' (9) panicked at src/c.rs:1:1:\nassertion failed: y\n";
        let head = ["/work/head".to_owned()];
        let base = ["/work/base".to_owned()];
        let (verdict, signature) = base_verdict(
            &observed(101, failing),
            &head,
            &observed(101, base_same),
            &base,
        );
        assert_eq!(verdict, "identical");
        assert_eq!(signature.len(), 1);
        assert_eq!(
            base_verdict(&observed(101, failing), &head, &observed(101, other), &base).0,
            "differs"
        );
        assert_eq!(
            base_verdict(&observed(101, failing), &head, &observed(0, ""), &base).0,
            "base_passes"
        );
        // A base run that did not complete, or hit a limit, proves nothing.
        assert_eq!(
            base_verdict(&observed(101, failing), &head, &observed(124, ""), &base).0,
            "inconclusive"
        );
        let mut incomplete = observed(101, base_same);
        incomplete["complete"] = json!(false);
        assert_eq!(
            base_verdict(&observed(101, failing), &head, &incomplete, &base).0,
            "inconclusive"
        );
        // Without a named scenario the normalized error lines, minus the checkout, compare.
        let compile =
            |root: &str| format!("error[E0308]: mismatched types\n  --> {root}/src/lib.rs:3:5\n");
        assert_eq!(
            base_verdict(
                &observed(101, &compile("/work/head")),
                &head,
                &observed(101, &compile("/work/base")),
                &base
            )
            .0,
            "identical"
        );
        // Output that names no failure at all cannot be compared.
        assert_eq!(
            base_verdict(&observed(1, "bad\n"), &head, &observed(1, "bad\n"), &base).0,
            "differs"
        );
    }

    #[test]
    fn failing_files_are_the_reported_project_locations() {
        let out = "     Running tests/native_sessions.rs (target/debug/deps/native-abc)\n\
            thread 'a' (9) panicked at crates/x/src/pins.rs:418:9:\n\
            error[E0308]: mismatched types\n  --> /work/repo/crates/y/src/lib.rs:3:5\n\
            thread 'b' panicked at /rustc/abc/library/core/src/panicking.rs:1:1:\n\
            thread 'c' panicked at /home/u/.cargo/registry/src/dep/lib.rs:2:2:\n\
             FAIL  tests/ui.test.ts > suite > case\n\
             ❯ ./tests/ui.test.ts:12:3\n";
        assert_eq!(
            failing_files(out, &["/work/repo".into()]),
            vec![
                "crates/x/src/pins.rs",
                "crates/y/src/lib.rs",
                "tests/ui.test.ts"
            ]
        );
        assert!(failing_files("assertion failed: left == right\n", &[]).is_empty());
    }
}

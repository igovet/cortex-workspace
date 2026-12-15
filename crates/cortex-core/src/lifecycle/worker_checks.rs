//! Worker check history is evidence, not a model-provided certification.
//! Parity reference: delegation/evidence.py current_outcomes/accept_checks.
use super::{
    completion::{
        compound_checks_diagnostic, diagnostic_exit, search_command, trivial_command,
        unproved_inline_shell,
    },
    probe_correction,
};
use crate::{CoreError, CoreResult};
use rusqlite::{Connection, OptionalExtension};
use serde_json::{json, Value};

mod workflow_query;

#[derive(Clone, Debug)]
pub struct Run {
    pub operation: String,
    pub receipt: Value,
    pub order: i64,
    pub output_verified: bool,
    /// A runtime-verified work-set binding of this run (`work_set_binding`): the
    /// run's work set was unchanged across the run and is unchanged at submission.
    /// Only the host's own observation (or, at completion, the recorded result of
    /// that observation) sets it; never a model argument.
    pub work_set: Option<Value>,
}
fn python_or_curl(argv: &Value) -> bool {
    argv[0]
        .as_str()
        .and_then(|s| s.rsplit('/').next())
        .is_some_and(|s| matches!(s, "python" | "python3" | "curl"))
}

impl Run {
    /// Tie the complete inline stdout/stderr to the independently verified artifact.
    pub fn bind_output_body(&mut self, hash: &str) {
        use sha2::{Digest, Sha256};
        let argv = &self.receipt["argv"];
        if !((argv[0] == "gh" && (argv[1] == "workflow" || argv[1] == "run"))
            || (argv[0] == "git" && argv[1] == "push")
            || python_or_curl(argv))
        {
            return;
        }
        let matches = self.receipt["output"].as_str().is_some_and(|body| {
            self.receipt["byte_count"].as_u64() == Some(body.len() as u64)
                && format!("{:x}", Sha256::digest(body.as_bytes())) == hash
        });
        self.receipt["verified_output_body"] = json!(matches);
    }
    fn reference(&self) -> &str {
        self.receipt["tool_call_ref"].as_str().unwrap_or("")
    }
    /// The run was bound to the whole checkout and that checkout is the submitted one.
    fn exact(&self, digest: Option<&str>) -> bool {
        self.receipt["revision_digest"]
            .as_str()
            .is_some_and(|d| d.len() == 64 && Some(d) == digest)
    }
    fn identity(&self) -> bool {
        self.receipt["argv"]
            .as_array()
            .is_some_and(|a| !a.is_empty() && a.iter().all(Value::is_string))
            && self.receipt["cwd"].is_string()
            && self.receipt["profile"].is_string()
    }
    /// A receipt the runtime itself settled as provably never launched: its payload
    /// was never released to the sandbox (`settle_unrecorded_tx`, `command_not_started`).
    /// No process ran, so it cannot be an unknown later run of a check: it neither
    /// blocks closing an earlier failure nor counts as a later run of the same command.
    /// A settled receipt with an unknown outcome is not this and still blocks.
    fn never_launched(&self) -> bool {
        self.receipt["settled"] == true
            && self.receipt["launched"] == false
            && self.receipt["outcome"] == "not_started"
            && self.receipt["failure"] == "command_not_started"
            && self.receipt["exit_code"].is_null()
    }
    pub(super) fn same(&self, other: &Self) -> bool {
        !self.never_launched()
            && !other.never_launched()
            && self.identity()
            && other.identity()
            && self.receipt["argv"] == other.receipt["argv"]
            && self.receipt["cwd"] == other.receipt["cwd"]
            && self.receipt.get("checkout") == other.receipt.get("checkout")
            && (self.operation != other.operation
                || self.receipt["profile"] == other.receipt["profile"])
    }
    /// The same intent as `other`: the same argv in the same working directory, on
    /// any profile or operation. Only used to let a later verified pass of a later
    /// revision supersede an earlier revision's failed check
    /// (`repair_checks::require_prior_worker_repairs`), never inside one attempt.
    pub(super) fn same_intent(&self, other: &Self) -> bool {
        !self.never_launched()
            && !other.never_launched()
            && self.identity()
            && other.identity()
            && self.receipt["argv"] == other.receipt["argv"]
            && self.receipt["cwd"] == other.receipt["cwd"]
            && self.receipt.get("checkout") == other.receipt.get("checkout")
    }
    pub fn verified_failure(&self) -> bool {
        self.complete()
            && self.receipt["exit_code"].as_i64().is_some_and(|c| c != 0)
            && !self.technical_failure()
            && !self.diagnostic_result()
    }
    /// A Git-specific probe cannot be evidence of a project check when the
    /// checkout has no Git repository.  Exit 128 is Git's environment error;
    /// retain the receipt as an observed limitation, but do not turn it into a
    /// check failure which asks the worker to repeat an inapplicable argv.
    ///
    /// The diagnostic is deliberately narrow: only `git check-ignore` with
    /// Git's explicit "not a git repository" message qualifies.  Other Git
    /// exit-128 failures (including malformed arguments) remain real failures.
    pub fn technical_failure(&self) -> bool {
        if !self.complete()
            || self.receipt["exit_code"].as_i64() != Some(128)
            || !self.receipt["failure"].is_null()
        {
            return false;
        }
        let Ok(argv) = serde_json::from_value::<Vec<String>>(self.receipt["argv"].clone()) else {
            return false;
        };
        if argv.len() < 2
            || argv[0].rsplit('/').next().unwrap_or(&argv[0]) != "git"
            || argv[1] != "check-ignore"
        {
            return false;
        }
        let text = format!(
            "{} {}",
            self.receipt["failure"].as_str().unwrap_or_default(),
            self.receipt["output"].as_str().unwrap_or_default()
        )
        .to_ascii_lowercase();
        text.contains("not a git repository")
    }
    pub fn diagnostic_result(&self) -> bool {
        self.complete()
            && self.receipt["exit_code"].as_i64().is_some_and(|code| {
                serde_json::from_value::<Vec<String>>(self.receipt["argv"].clone())
                    .is_ok_and(|argv| diagnostic_exit(&argv, code))
            })
    }
    /// The run was launched and settled, but ended without an exit status (killed by
    /// a signal, for example an emulator that crashed while shutting down). Its result
    /// is not established: it is neither a pass nor a verified failure.
    pub fn ended_without_exit(&self) -> bool {
        !self.never_launched()
            && self.receipt["settled"] == true
            && self.receipt["exit_code"].is_null()
            && (!self.receipt["signal"].is_null() || !self.receipt["failure"].is_null())
    }
    pub fn presented_failure(&self) -> bool {
        self.verified_failure()
            || self.receipt["complete"] != true
            || !self.receipt["failure"].is_null()
            || self.receipt["exit_code"].as_i64().is_none()
    }
    fn is_unproved_inline_shell(&self) -> bool {
        serde_json::from_value::<Vec<String>>(self.receipt["argv"].clone())
            .is_ok_and(|argv| unproved_inline_shell(&argv))
    }
    fn latest_rerun<'a>(&self, runs: &'a [Self]) -> Option<&'a Self> {
        runs.iter()
            .filter(|r| r.order > self.order && r.same(self))
            .max_by_key(|r| r.order)
    }
    fn unique_reference(&self, runs: &[Self]) -> bool {
        !self.reference().is_empty()
            && runs
                .iter()
                .filter(|r| r.reference() == self.reference())
                .take(2)
                .count()
                == 1
    }
    fn complete(&self) -> bool {
        self.receipt["complete"] == true
            && self.receipt["failure"].is_null()
            && self.receipt["exit_code"].as_i64().is_some()
            && self.output_verified
    }
}

/// Only the authenticated attempt's channels may be passed here. Keep pending
/// requests too: a later unknown identity must prevent closing an old failure.
pub fn load_runs(db: &Connection, task: &str, channel: &str) -> CoreResult<Vec<Run>> {
    Ok(load_runs_with_checkout_gaps(db, task, channel)?.0)
}

/// Keep only reference counts for receipts excluded by checkout validation.
/// A rejected receipt must never become evidence or close an earlier failure.
pub fn load_runs_with_checkout_gaps(
    db: &Connection,
    task: &str,
    channel: &str,
) -> CoreResult<(Vec<Run>, std::collections::BTreeMap<String, usize>)> {
    // Request intents are inserted serially before launch. Use their single
    // order domain even for pending requests without a started event.
    let mut q = db.prepare(
        "SELECT r.operation,r.result_json,r.rowid
        FROM runtime_requests r WHERE r.task_id=? AND r.actor IN
          (SELECT channel_id FROM trusted_channels WHERE task_id=? AND
            (channel_id=? OR (attempt_id IS NOT NULL AND attempt_id=
              (SELECT attempt_id FROM trusted_channels WHERE channel_id=?))))
        AND r.operation IN ('command_run','outside_command') ORDER BY 3,r.rowid",
    )?;
    let rows = q
        .query_map((task, task, channel, channel), |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    let runs = rows
        .into_iter()
        .map(|(operation, raw, order)| {
            let saved: Value = serde_json::from_str(&raw)?;
            let mut receipt = if operation == "outside_command" {
                let mut receipt = saved["reply"]["structuredContent"].clone();
                crate::workspace::worktrees::bind_outside_receipt(db, task, &mut receipt)?;
                receipt
            } else {
                saved
            };
            if workflow_query::malformed_query(&receipt["argv"]).is_some() || python_or_curl(&receipt["argv"]) {
                let required: bool = db.query_row(
                    "SELECT EXISTS(SELECT 1 FROM runtime_tasks t, json_each(t.plan_json,'$.verification') v
                     WHERE t.task_id=? AND json(v.value)=json(?))",
                    (task, receipt["argv"].to_string()), |r| r.get(0))?;
                receipt["required_plan_check"] = json!(required);
                if receipt["argv"].as_array().and_then(|a| a.last()).and_then(Value::as_str)
                    .is_some_and(|source| source.contains("subprocess") && source.contains("assert")) {
                    let unchanged: bool = db.query_row(
                        "SELECT count(*)=1 AND coalesce(min(
                            json_extract(payload_json,'$.receipt.observation.changed_paths_complete')=1
                            AND json_extract(payload_json,'$.receipt.observation.changed_paths')='[]'),0)
                         FROM runtime_events WHERE task_id=? AND type='NATIVE_COMMAND_FINISHED'
                         AND actor='runtime' AND json_extract(payload_json,'$.receipt.tool_call_ref')=?",
                        (task,receipt["tool_call_ref"].as_str()),|r|r.get(0))?;
                    receipt["probe_checkout_unchanged"]=json!(unchanged);
                }
            }
            Ok(Run {
                operation,
                receipt,
                order,
                output_verified: false,
                work_set: None,
            })
        })
        .collect::<CoreResult<Vec<_>>>()?;
    let mut matched = Vec::new();
    let mut rejected = std::collections::BTreeMap::new();
    for run in runs {
        let matching = match crate::workspace::worktrees::assignments::worker_receipt_matches(
            db,
            task,
            channel,
            &run.receipt,
        )? {
            Some(matching) => matching,
            None => crate::workspace::worktrees::receipt_matches(db, task, &run.receipt, false)?,
        };
        if matching {
            matched.push(run);
        } else if run.receipt["complete"] != true && run.receipt["checkout"].is_null() {
            // A not-yet-observed intent is not proof of any checkout.
            matched.push(run);
        } else if !run.reference().is_empty() {
            *rejected.entry(run.reference().to_owned()).or_default() += 1;
        }
    }
    Ok((matched, rejected))
}

/// At most this many entries (scope entries plus written paths) form a work set;
/// a larger one is not recorded and its runs bind only to the whole checkout.
pub const WORK_SET_LIMIT: usize = 256;
/// A scope entry that names the whole project (or something outside it) leaves no
/// narrower set: `overlaps` treats an empty literal prefix as everything.
fn whole_project(entry: &str) -> bool {
    let entry = crate::scheduler::policy::canonical(entry);
    let prefix = entry[..entry.find(['*', '?', '[']).unwrap_or(entry.len())]
        .trim_end_matches('/')
        .to_owned();
    prefix.is_empty()
        || prefix == "."
        || entry.starts_with('/')
        || entry.split('/').any(|part| part == "..")
}
fn written_paths(
    db: &Connection,
    task: &str,
    assignment: &str,
    after: Option<i64>,
) -> CoreResult<Vec<String>> {
    // Every channel of this assignment (all its attempts): project_write/edit and
    // the file operations (`NATIVE_PROJECT_CHANGED`) record their path.
    let rows = db
        .prepare(
            "SELECT DISTINCT json_extract(e.payload_json,'$.path') FROM runtime_events e
             JOIN trusted_channels c ON c.task_id=e.task_id
               AND c.channel_id=json_extract(e.payload_json,'$.channel_id')
             WHERE e.task_id=? AND c.assignment_id=? AND e.id>?
               AND e.type IN ('NATIVE_PROJECT_WRITTEN','NATIVE_PROJECT_CHANGED')
               AND length(json_extract(e.payload_json,'$.path'))>0",
        )?
        .query_map((task, assignment, after.unwrap_or(0)), |r| r.get(0))?
        .collect::<Result<Vec<String>, _>>()?;
    Ok(rows)
}
/// The work set of an assignment's command, taken in the transaction that records
/// the command's start: its declared scope entries plus every path its own tools
/// (project_write/edit, delete, mkdir) wrote so far. `None` when that set is the
/// whole project (a `.`/`**` scope), too large, or there is no assignment: such a run
/// binds only to the whole checkout, as before.
pub fn work_set_tx(
    db: &Connection,
    task: &str,
    assignment: Option<&str>,
    scope: &[String],
) -> CoreResult<Option<Vec<String>>> {
    let Some(assignment) = assignment else {
        return Ok(None);
    };
    if scope.iter().any(|s| whole_project(s)) {
        return Ok(None);
    }
    let mut set: std::collections::BTreeSet<String> = scope
        .iter()
        .map(|s| crate::scheduler::policy::canonical(s))
        .collect();
    for path in written_paths(db, task, assignment, None)? {
        if whole_project(&path) {
            return Ok(None);
        }
        set.insert(crate::scheduler::policy::canonical(&path));
    }
    if set.is_empty() || set.len() > WORK_SET_LIMIT {
        return Ok(None);
    }
    Ok(Some(set.into_iter().collect()))
}
/// Whether a path belongs to a work set (the scheduler's conservative overlap).
pub fn in_work_set(path: &str, work_set: &[String]) -> bool {
    work_set
        .iter()
        .any(|entry| crate::scheduler::policy::overlaps(path, entry))
}
/// Retain the work-set observation of one settled command run: the work-set digest
/// before launch and after the process ended. Written by the host only.
pub fn record_work_set_tx(
    db: &Connection,
    task: &str,
    reference: &str,
    assignment: &str,
    work_set: &[String],
    start: &str,
    end: &str,
) -> CoreResult<()> {
    let started: Option<(i64, String)> = db
        .query_row(
            "SELECT id,payload_json FROM runtime_events WHERE task_id=? AND type='NATIVE_COMMAND_STARTED'
             AND json_extract(payload_json,'$.ref')=? ORDER BY id LIMIT 1",
            (task, reference),
            |r| Ok((r.get(0)?,r.get(1)?)),
        )
        .optional()?;
    let Some((started, payload)) = started else {
        return Ok(());
    };
    let seen: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM runtime_events WHERE task_id=? AND type='NATIVE_CHECK_WORK_SET'
         AND json_extract(payload_json,'$.ref')=?)",
        (task, reference),
        |r| r.get(0),
    )?;
    if seen {
        return Ok(());
    }
    let payload: Value = serde_json::from_str(&payload)?;
    let mut event = json!({"ref":reference,"assignment_ref":assignment,"work_set":work_set,
        "started_event":started,"start_digest":start,"end_digest":end,"stable":start==end});
    if let Some(checkout) = payload.get("checkout") {
        event["checkout"] = checkout.clone();
        event["cwd"] = payload["cwd"].clone();
    }
    super::event_tx(db, task, "NATIVE_CHECK_WORK_SET", event)?;
    Ok(())
}
/// The retained work-set observation of `reference`, when it is stable (the work
/// set had the same digest before launch and after the process ended).
pub fn work_set_record(db: &Connection, task: &str, reference: &str) -> CoreResult<Option<Value>> {
    let rows = db
        .prepare(
            "SELECT payload_json FROM runtime_events WHERE task_id=? AND type='NATIVE_CHECK_WORK_SET'
             AND json_extract(payload_json,'$.ref')=? LIMIT 2",
        )?
        .query_map((task, reference), |r| r.get::<_, String>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    let [raw] = rows.as_slice() else {
        return Ok(None);
    };
    let v: Value = serde_json::from_str(raw)?;
    let valid = v["stable"] == true
        && v["end_digest"]
            .as_str()
            .is_some_and(|d| d.len() == 64 && d.bytes().all(|b| b.is_ascii_hexdigit()))
        && v["start_digest"] == v["end_digest"]
        && v["work_set"]
            .as_array()
            .is_some_and(|a| !a.is_empty() && a.iter().all(Value::is_string))
        && v["started_event"].is_i64();
    Ok(valid.then_some(v))
}
/// The retained work-set observation of `reference` for diagnostics only: the
/// recorded scope and whether it was stable across the run, even when it no longer
/// qualifies as a binding. Never evidence by itself; `work_set_record` and
/// `work_set_binding` remain the only way to verify a check.
pub fn work_set_observation(
    db: &Connection,
    task: &str,
    reference: &str,
) -> CoreResult<Option<Value>> {
    let raw: Option<String> = db
        .query_row(
            "SELECT payload_json FROM runtime_events WHERE task_id=? AND type='NATIVE_CHECK_WORK_SET'
             AND json_extract(payload_json,'$.ref')=? ORDER BY id LIMIT 1",
            (task, reference),
            |r| r.get(0),
        )
        .optional()?;
    let Some(raw) = raw else {
        return Ok(None);
    };
    let v: Value = serde_json::from_str(&raw)?;
    let scope: Vec<&str> = v["work_set"]
        .as_array()
        .map(|a| a.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    if scope.is_empty() {
        return Ok(None);
    }
    Ok(Some(json!({"scope":scope,"stable":v["stable"] == true
        && v["start_digest"] == v["end_digest"]})))
}
/// Whether this assignment's own tools wrote a path outside `work_set` after the
/// run started: that later work is not what the check ran against.
pub fn wrote_outside_after(
    db: &Connection,
    task: &str,
    assignment: &str,
    started: i64,
    work_set: &[String],
) -> CoreResult<bool> {
    Ok(written_paths(db, task, assignment, Some(started))?
        .iter()
        .any(|p| !in_work_set(p, work_set)))
}
/// The binding a verified work-set run gives its passed check.
pub fn work_set_binding(record: &Value) -> Value {
    let mut binding =
        json!({"kind":"work_set","work_set":record["work_set"],"digest":record["end_digest"]});
    if let Some(checkout) = record.get("checkout") {
        binding["checkout"] = checkout.clone();
        binding["cwd"] = record["cwd"].clone();
    }
    binding
}
/// At completion, re-establish each recorded work-set binding from the runtime's own
/// records: the submission-time comparison was made by the host and recorded with
/// the result; the observation it compared must still be the retained stable one.
pub fn accept_recorded_bindings(
    db: &Connection,
    task: &str,
    checks: &[Value],
    runs: &mut [Run],
) -> CoreResult<()> {
    for check in checks {
        if check["evidence_strength"] != "verified" {
            continue;
        }
        let (binding, reference) = if check["outcome"] == "failed"
            && check["closed_as"] == "runtime_observed_inline_rerun"
        {
            (&check["rerun_binding"], &check["closed_by"])
        } else {
            let primary = &check["revision_binding"];
            let binding = if primary["kind"] == "work_set" {
                primary
            } else {
                &check["verified_work_set"]
            };
            (binding, &check["tool_call_ref"])
        };
        if binding["kind"] != "work_set" {
            continue;
        }
        let Some(reference) = reference.as_str() else {
            continue;
        };
        let Some(record) = work_set_record(db, task, reference)? else {
            continue;
        };
        if work_set_binding(&record) != *binding {
            continue;
        }
        for run in runs.iter_mut().filter(|r| r.reference() == reference) {
            if binding.get("checkout") == run.receipt.get("checkout")
                && (binding.get("checkout").is_none() || binding["cwd"] == run.receipt["cwd"])
            {
                run.work_set = Some(binding.clone());
            }
        }
    }
    Ok(())
}

/// The exit status a cited check asserts. Omission defaults to 0. The runtime
/// compares the expectation with the recorded receipt.
pub fn expected_exit(check: &Value) -> i64 {
    check["expected_exit_code"]
        .as_i64()
        .filter(|code| (0..=255).contains(code))
        .unwrap_or(0)
}
/// A supplied `expected_exit_code` must be an integer from 0 to 255.
fn valid_expectation(check: &Value) -> bool {
    check
        .get("expected_exit_code")
        .is_none_or(|code| code.as_i64().is_some_and(|code| (0..=255).contains(&code)))
}

/// Only cited commands and their matching history need full output hashing.
/// Unrelated identities still remain in history, including unknown identities.
pub fn relevant_references(checks: &[Value], runs: &[Run]) -> std::collections::BTreeSet<String> {
    let cited: std::collections::BTreeSet<_> = checks
        .iter()
        .filter(|c| matches!(c["outcome"].as_str(), Some("passed" | "failed")))
        .filter_map(|c| c["tool_call_ref"].as_str())
        .collect();
    let identities: Vec<_> = runs
        .iter()
        .filter(|r| cited.contains(r.reference()))
        .collect();
    runs.iter()
        .filter(|r| {
            cited.contains(r.reference())
                || identities
                    .iter()
                    .any(|c| r.same(c) || workflow_query::related(c, r))
        })
        .map(|r| r.reference().to_owned())
        .collect()
}

/// Only the latest matching inline-shell rerun of an observed failure needs a
/// submission-time work-set comparison. Its exit status can close history, not
/// prove the named check passed.
pub fn inline_rerun_references(
    checks: &[Value],
    runs: &[Run],
) -> std::collections::BTreeSet<String> {
    checks
        .iter()
        .filter(|c| c["outcome"] == "failed")
        .filter_map(|c| c["tool_call_ref"].as_str())
        .filter_map(|reference| runs.iter().find(|r| r.reference() == reference))
        .filter(|r| r.verified_failure() && r.is_unproved_inline_shell())
        .filter_map(|r| r.latest_rerun(runs))
        .filter(|r| r.complete() && r.receipt["exit_code"] == 0 && r.unique_reference(runs))
        .map(|r| r.reference().to_owned())
        .collect()
}

/// Snapshot hashes are runtime observations, never model-supplied links.
pub fn observe_outputs(
    db: &Connection,
    task: &str,
    runs: &mut [Run],
    artifacts: &std::collections::BTreeMap<String, String>,
) -> CoreResult<()> {
    for run in runs {
        let Some(id) = run.receipt["large_output_id"].as_str() else {
            continue;
        };
        if !artifacts.contains_key(id) {
            continue;
        }
        let row:Option<(String,i64,bool,Option<i64>,Option<String>)>=db.query_row(
            "SELECT source_ref,byte_count,truncated,exit_code,failure FROM large_outputs WHERE task_id=? AND id=?",
            (task,id),|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?))).optional()?;
        if let Some((hash, count, truncated, code, failure)) = row {
            run.output_verified = artifacts.get(id) == Some(&hash)
                && !truncated
                && run.receipt["byte_count"].as_i64() == Some(count)
                && run.receipt["exit_code"].as_i64() == code
                && run.receipt["failure"] == json!(failure);
            if run.output_verified {
                run.bind_output_body(&hash);
            }
        }
    }
    Ok(())
}

#[derive(Clone)]
struct Assessment {
    run: Option<usize>,
    strength: &'static str,
    gap: Option<&'static str>,
}
fn assess(check: &Value, runs: &[Run], digest: Option<&str>, duplicate: bool) -> Assessment {
    let weak = |gap| Assessment {
        run: None,
        strength: "weak",
        gap: Some(gap),
    };
    if !matches!(check["outcome"].as_str(), Some("passed" | "failed")) {
        return Assessment {
            run: None,
            strength: "none",
            gap: None,
        };
    }
    let Some(reference) = check["tool_call_ref"].as_str().filter(|s| !s.is_empty()) else {
        return weak("tool_call_ref_missing");
    };
    if duplicate {
        return weak("ref_already_cited");
    }
    let found: Vec<_> = runs
        .iter()
        .enumerate()
        .filter(|(_, r)| r.reference() == reference)
        .collect();
    if found.len() != 1 {
        return weak(if found.is_empty() {
            "tool_call_ref_unknown"
        } else {
            "ambiguous_ref"
        });
    }
    let (index, run) = found[0];
    let expected = expected_exit(check);
    let gap = if !run.complete() {
        Some("call_incomplete")
    } else if check["outcome"] == "failed" && run.technical_failure() {
        Some("technical_environment_failure")
    } else if check["outcome"] == "passed" && run.receipt["exit_code"] != expected {
        Some(if expected == 0 {
            "nonzero_exit"
        } else {
            "unexpected_exit"
        })
    } else if check["outcome"] == "failed" && run.receipt["exit_code"] == expected {
        Some(if expected == 0 {
            "zero_exit"
        } else {
            "expected_exit"
        })
    } else if !run.identity() {
        Some("command_unrecorded")
    } else if check["outcome"] == "passed"
        && serde_json::from_value::<Vec<String>>(run.receipt["argv"].clone())
            // A search whose stated expected exit is "no match" asserts by its status.
            .map(|a| trivial_command(&a) && !(expected == 1 && search_command(&a)))
            .unwrap_or(true)
    {
        Some("trivial_command")
    } else if check["outcome"] == "passed" && !run.exact(digest) && run.work_set.is_none() {
        // Neither the whole submitted checkout nor a runtime-verified work set
        // (`work_set_binding`) is what this run observed.
        Some("revision_mismatch")
    } else {
        None
    };
    Assessment {
        run: Some(index),
        strength: if gap.is_none() { "verified" } else { "weak" },
        gap,
    }
}

/// Recompute, including all uncited later runs. Retain failed history and derive
/// closure/retraction links; never accept a link supplied by the model.
pub fn evaluate(checks: &[Value], runs: &[Run], digest: Option<&str>) -> CoreResult<Vec<Value>> {
    evaluate_with_review(checks, runs, digest, false)
}

/// Re-evaluate the reported successful invocation behind an unverified revised expectation.
pub fn reevaluate_recorded(
    checks: &[Value],
    runs: &[Run],
    digest: Option<&str>,
    reviewer: bool,
) -> CoreResult<Vec<Value>> {
    if !reviewer || !checks.iter().any(|c| c["diagnostic_for"].is_string()) {
        return evaluate_with_review(checks, runs, digest, reviewer);
    }
    let mut claims = checks.to_vec();
    for check in &mut claims {
        if check["outcome"] == "unverified"
            && check["diagnostic_for"].as_str().is_some_and(|failed| {
                checks.iter().any(|c| {
                    c["tool_call_ref"] == failed
                        && c["retracted_by"] == check["tool_call_ref"]
                        && c["invocation_error"]["corrected_by"] == check["tool_call_ref"]
                })
            })
        {
            check["outcome"] = json!("passed");
        }
    }
    evaluate_with_review(&claims, runs, digest, reviewer)
}

pub fn evaluate_with_review(
    checks: &[Value],
    runs: &[Run],
    digest: Option<&str>,
    reviewer: bool,
) -> CoreResult<Vec<Value>> {
    if !checks.iter().all(valid_expectation) {
        return Err(CoreError::Refused("invalid_native_result"));
    }
    let mut cited = std::collections::BTreeSet::new();
    let assessments: Vec<_> = checks
        .iter()
        .map(|c| {
            let duplicate = c["tool_call_ref"]
                .as_str()
                .is_some_and(|r| !cited.insert(r.to_owned()));
            assess(c, runs, digest, duplicate)
        })
        .collect();
    let mut out = Vec::new();
    for (check, a) in checks.iter().zip(&assessments) {
        let mut c = check.clone();
        for field in [
            "closed_by",
            "diagnostic_for",
            "retracted_by",
            "superseded_by",
            "current_outcome",
            "evidence_gap",
            "claimed_outcome",
            "revision_digest",
            "revision_binding",
            "verified_work_set",
            "closed_as",
            "rerun_binding",
            "flaky",
            "attributed_to",
            "foreign_failure",
            "replacement_review",
        ] {
            c.as_object_mut()
                .ok_or(CoreError::Refused("invalid_native_result"))?
                .remove(field);
        }
        c["evidence_strength"] = json!(a.strength);
        if let Some(gap) = a.gap {
            c["evidence_gap"] = json!(gap)
        }
        if check["outcome"] == "passed" {
            let mut gap = a.gap;
            if a.strength == "verified" {
                let run = &runs[a.run.unwrap()];
                c["revision_digest"] = run.receipt["revision_digest"].clone();
                // The exact checkout and the independently observed stable work
                // set can both remain applicable to this command.
                if let Some(binding) = &run.work_set {
                    c["verified_work_set"] = binding.clone();
                }
                // What the pass is bound to: the exact submitted checkout, or only
                // the run's work set (its scope and own writes; other files may differ).
                c["revision_binding"] = match (&run.work_set, run.exact(digest)) {
                    (_, true) => json!({"kind":"checkout"}),
                    (Some(binding), false) => binding.clone(),
                    (None, false) => Value::Null,
                };
                if let Some(latest) = runs.iter().filter(|r| r.same(run)).max_by_key(|r| r.order) {
                    if latest.order > run.order {
                        if !latest.complete() {
                            gap = Some("later_run_unresolved")
                        } else if latest.receipt["exit_code"] != expected_exit(check) {
                            gap = Some("later_run_failed")
                        }
                    }
                }
            }
            if let Some(gap) = gap {
                c["outcome"] = json!(if matches!(
                    gap,
                    "nonzero_exit" | "unexpected_exit" | "later_run_failed"
                ) {
                    "failed"
                } else {
                    "unverified"
                });
                c["claimed_outcome"] = json!("passed");
                c["evidence_gap"] = json!(gap);
                c["evidence_strength"] = json!(if c["outcome"] == "unverified" {
                    "none"
                } else {
                    assess(&c, runs, digest, false).strength
                });
                if c["outcome"] == "unverified" {
                    let guidance = (gap == "trivial_command")
                        .then(|| {
                            let run = &runs[a.run?];
                            let argv: Vec<String> =
                                serde_json::from_value(run.receipt["argv"].clone()).ok()?;
                            compound_checks_diagnostic(&argv)
                        })
                        .flatten();
                    c["blocker"] = json!(match guidance {
                        Some(guidance) =>
                            format!("Runtime kept this passed claim unverified: {gap}; {guidance}."),
                        None => format!("Runtime kept this passed claim unverified: {gap}."),
                    });
                }
            }
        } else if check["outcome"] == "failed" && a.strength == "verified" {
            let run = &runs[a.run.unwrap()];
            if let Some(latest) = run
                .latest_rerun(runs)
                .filter(|r| r.complete() && r.unique_reference(runs))
            {
                // A cited verified pass of the rerun already matched its own stated
                // exit status (0 unless it states expected_exit_code); the runtime
                // itself closes a failure only with an exit-0 rerun.
                let passing = latest.receipt["exit_code"] == 0;
                let cited: Vec<_> = checks
                    .iter()
                    .zip(&assessments)
                    .filter(|(c, a)| {
                        c["outcome"] == "passed"
                            && c["tool_call_ref"] == latest.reference()
                            && a.strength == "verified"
                    })
                    .collect();
                // A later run with no recorded identity (killed or lost, no receipt) cannot
                // be known to differ from the command; it blocks closure only when no
                // recorded passing rerun observed the exact submitted checkout.
                let unknown_later = !latest.exact(digest)
                    && runs
                        .iter()
                        .any(|r| r.order > run.order && !r.identity() && !r.never_launched());
                if cited.len() == 1 && !unknown_later {
                    c["closed_by"] = json!(latest.reference());
                } else if passing
                    && cited.is_empty()
                    && !checks
                        .iter()
                        .any(|x| x["tool_call_ref"] == latest.reference())
                    && !unknown_later
                {
                    if latest.is_unproved_inline_shell() {
                        let binding = if latest.exact(digest) {
                            Some(json!({"kind":"checkout"}))
                        } else {
                            latest.work_set.clone()
                        };
                        if let Some(binding) = binding {
                            // Only the exit of the same invocation is known. Keep
                            // the original failure; never certify a check or mark it flaky.
                            c["closed_by"] = json!(latest.reference());
                            c["closed_as"] = json!("runtime_observed_inline_rerun");
                            c["rerun_binding"] = binding;
                        }
                    } else if latest.exact(digest)
                        && serde_json::from_value::<Vec<String>>(latest.receipt["argv"].clone())
                            .is_ok_and(|a| !trivial_command(&a))
                    {
                        // The identical nontrivial command later passed on the
                        // submitted checkout, without creating a passed check.
                        c["closed_by"] = json!(latest.reference());
                        c["closed_as"] = json!("runtime_observed_rerun");
                        c["flaky"] = json!(true);
                    }
                }
            }
        }
        out.push(c);
    }
    for (index, assessment) in assessments.iter().enumerate() {
        if out[index]["outcome"] == "failed" && assessment.strength == "verified" {
            if let Some(target) = assessment
                .run
                .and_then(|idx| workflow_query::superseding_status(&runs[idx], runs, &out))
            {
                out[index]["superseded_by"] = json!(target);
                out[index]["current_outcome"] = json!("superseded");
            }
        }
    }
    for (index, check) in checks.iter().enumerate() {
        let a = &assessments[index];
        if check["probe_withdrawn"]
            .as_str()
            .is_some_and(|s| !s.trim().is_empty())
            && check["outcome"] == "failed"
            && a.strength == "verified"
            && a.run.is_some_and(|idx| {
                let r = &runs[idx];
                r.receipt["required_plan_check"] != true
                    && r.receipt["runtime_verification"].is_null()
                    && r.receipt["verified_output_body"] == true
                    && serde_json::from_value::<Vec<String>>(r.receipt["argv"].clone()).is_ok_and(
                        |argv| {
                            probe_correction::standalone_withdrawal(
                                &argv,
                                r.receipt["output"].as_str().unwrap_or(""),
                                r.receipt["exit_code"].as_i64().unwrap_or(0),
                            )
                        },
                    )
            })
            && out[index]["closed_by"].is_null()
        {
            out[index]["retracted_by"] = json!("probe_withdrawn");
            out[index]["current_outcome"] = json!("retracted");
        }
        // A replacement is a single, explicit intent.  Do not silently ignore
        // a second correction/retraction intent when the same check carries it.
        // The reviewer must see one unambiguous proposal, while the original
        // failure remains intact until that review decides equivalence.
        if let Some(proposal) = check.get("replacement_proposal") {
            let has_other_intent = ["invocation_error", "command_correction"]
                .iter()
                .any(|field| check.get(*field).is_some_and(Value::is_object))
                || check["probe_withdrawn"]
                    .as_str()
                    .is_some_and(|s| !s.trim().is_empty());
            if has_other_intent {
                return Err(CoreError::Refused("invalid_replacement_proposal"));
            }
            let criterion = proposal["criterion"]
                .as_str()
                .filter(|s| !s.trim().is_empty());
            let corrected_ref = proposal["corrected_by"]
                .as_str()
                .filter(|s| !s.trim().is_empty());
            let reason = proposal["reason"].as_str().filter(|s| !s.trim().is_empty());
            let Some((corrected_index, corrected)) = corrected_ref.and_then(|reference| {
                checks.iter().enumerate().find(|(_, candidate)| {
                    candidate["outcome"] == "passed" && candidate["tool_call_ref"] == reference
                })
            }) else {
                return Err(CoreError::Refused("invalid_replacement_proposal"));
            };
            if criterion.is_none()
                || reason.is_none()
                || check["outcome"] != "failed"
                || a.strength != "verified"
                || assessments[corrected_index].strength != "verified"
            {
                return Err(CoreError::Refused("invalid_replacement_proposal"));
            }
            let Some(corrected_run_index) = assessments[corrected_index].run else {
                return Err(CoreError::Refused("invalid_replacement_proposal"));
            };
            let corrected_run = runs
                .get(corrected_run_index)
                .ok_or(CoreError::Refused("invalid_replacement_proposal"))?;
            let failed_run = runs
                .get(
                    a.run
                        .ok_or(CoreError::Refused("invalid_replacement_proposal"))?,
                )
                .ok_or(CoreError::Refused("invalid_replacement_proposal"))?;
            if !failed_run.verified_failure()
                || !corrected_run.complete()
                || corrected_run.receipt["exit_code"] != 0
                || corrected_run.reference() != corrected["tool_call_ref"]
                || corrected_run.order <= failed_run.order
                || runs
                    .iter()
                    .filter(|run| run.reference() == corrected_run.reference())
                    .count()
                    != 1
            {
                return Err(CoreError::Refused("invalid_replacement_proposal"));
            }
            out[index]["replacement_review"] = json!({
                "status":"pending",
                "criterion":criterion.unwrap(),
                "failed_receipt":check["tool_call_ref"],
                "corrected_receipt":corrected_run.reference(),
                "reason":reason.unwrap()
            });
            continue;
        }
        for (field, derived, code) in [
            (
                "invocation_error",
                "retracted_by",
                "invalid_check_retraction",
            ),
            (
                "command_correction",
                "superseded_by",
                "invalid_check_supersession",
            ),
        ] {
            let Some(request) = check.get(field) else {
                continue;
            };
            let target = checks
                .iter()
                .enumerate()
                .filter(|(_, c)| {
                    c["outcome"] == "passed"
                        && c["name"] == check["name"]
                        && c["tool_call_ref"] == request["corrected_by"]
                })
                .collect::<Vec<_>>();
            let uses = checks
                .iter()
                .flat_map(|c| ["invocation_error", "command_correction"].map(move |f| &c[f]))
                .filter(|r| r.is_object() && r["corrected_by"] == request["corrected_by"])
                .count();
            let eligible = || -> Option<(&str, Option<usize>)> {
                if check["outcome"] != "failed"
                    || a.strength != "verified"
                    || target.len() != 1
                    || uses != 1
                    || request["reason"]
                        .as_str()
                        .is_none_or(|s| s.trim().is_empty())
                {
                    return None;
                }
                let (t, _) = target[0];
                if assessments[t].strength != "verified" || out[t]["outcome"] != "passed" {
                    return None;
                }
                let bad = &runs[a.run?];
                let good = &runs[assessments[t].run?];
                if bad.order >= good.order
                    || bad.operation != good.operation
                    || bad.receipt["cwd"] != good.receipt["cwd"]
                    || bad.receipt["profile"] != good.receipt["profile"]
                    || !bad.receipt["runtime_verification"].is_null()
                    || !good.receipt["runtime_verification"].is_null()
                    || runs.iter().any(|r| {
                        r.order > bad.order
                            && ((!r.identity() && !r.never_launched())
                                || (r.same(bad) && (!r.complete() || r.receipt["exit_code"] != 0)))
                    })
                {
                    return None;
                }
                let argv =
                    serde_json::from_value::<Vec<String>>(bad.receipt["argv"].clone()).ok()?;
                let corrected =
                    serde_json::from_value::<Vec<String>>(good.receipt["argv"].clone()).ok()?;
                let output = bad.receipt["output"].as_str()?;
                if bad.receipt["byte_count"].as_u64() != Some(output.len() as u64) {
                    return None;
                }
                let observed_fixture = reviewer
                    && field == "invocation_error"
                    && [bad, good].iter().all(|r| {
                        r.receipt["verified_output_body"] == true
                            && r.receipt["probe_checkout_unchanged"] == true
                            && r.exact(digest)
                    })
                    && bad.receipt["exit_code"] == 1
                    && !runs.iter().any(|r| {
                        r.order > bad.order && r.same(bad) || r.order > good.order && r.same(good)
                    })
                    && probe_correction::fixture_observation(
                        &argv,
                        &corrected,
                        output,
                        good.receipt["output"].as_str()?,
                    );
                if bad.receipt["required_plan_check"] == true
                    || good.receipt["required_plan_check"] == true
                {
                    return None;
                }
                if !observed_fixture
                    && !probe_correction::eligible(
                        &argv,
                        &corrected,
                        output,
                        bad.receipt["exit_code"].as_i64()?,
                        field == "command_correction",
                    )
                {
                    return None;
                }
                Some((good.reference(), observed_fixture.then_some(t)))
            };
            let (reference, diagnostic) = eligible().ok_or(CoreError::Refused(code))?;
            if let Some(t) = diagnostic {
                out[t]["diagnostic_for"] = check["tool_call_ref"].clone();
                out[t]["outcome"] = json!("unverified");
                out[t]["evidence_strength"] = json!("none");
                out[t]["blocker"] = json!(
                    "The repeated diagnostic observed the same output. Its revised expectation needs independent contract or fixture evidence."
                );
                out[t].as_object_mut().unwrap().remove("revision_binding");
            }
            for key in ["closed_by", "retracted_by", "superseded_by"] {
                out[index].as_object_mut().unwrap().remove(key);
            }
            out[index][derived] = json!(reference);
            out[index]["current_outcome"] = json!(if field == "command_correction" {
                "superseded"
            } else {
                "retracted"
            });
        }
    }
    Ok(out)
}

/// How a worker states a check whose success is a nonzero exit, or leaves a
/// command that is not a check uncited, instead of giving up.
const EXPECTED_EXIT_HINT: &str = "If a nonzero exit is this check's asserted success (pgrep or a search that must find nothing exits 1), cite the same receipt as passed with expected_exit_code set to that status; the runtime verifies it against the receipt. A diagnostic or observation command that is not a check of the assignment need not be cited: describe it in the report";
fn program(run: &Run) -> String {
    run.receipt["argv"][0]
        .as_str()
        .map(|p| p.rsplit('/').next().unwrap_or(p).chars().take(40).collect())
        .unwrap_or_else(|| "command".into())
}
fn gap_hint(gap: &str) -> &'static str {
    match gap {
        "revision_mismatch" => {
            "it observed neither the submitted checkout nor an unchanged work set (this assignment's scope and written files changed during or after the run, or the run has no work-set record): cite a run bound to the current revision. Reconcile external effects before repeating it. If repeating is unsafe, retain the failure with its blocker"
        }
        "call_incomplete" => {
            "it has no complete result or its retained output is not intact: inspect it with command_status. Retain the failure if its effects cannot be reconciled"
        }
        "trivial_command" => {
            "a read, search or no-op cannot verify or close this check; run the real check directly for separate evidence, and retain the original failure if it cannot be closed"
        }
        "later_run_failed" => "a later run of the same command failed",
        "later_run_unresolved" => {
            "a later run of the same command has no result yet: inspect it with command_status"
        }
        _ => "it is not a verified pass",
    }
}
/// What keeps each open failed check of an evaluated result open, as bounded items
/// for a refusal: the check's name, its `tool_call_ref`, the gap and what closes it.
/// Names a program and receipt references only, never argv text or output.
pub fn open_items(evaluated: &[Value], runs: &[Run]) -> Vec<String> {
    let name = |c: &Value| -> String {
        c["name"]
            .as_str()
            .unwrap_or("check")
            .chars()
            .take(80)
            .collect()
    };
    let mut items = Vec::new();
    for check in evaluated {
        if !matches!(check["outcome"].as_str(), Some("failed" | "unverified")) || resolved(check) {
            continue;
        }
        // An unverified check that never claimed a pass is a disclosed gap with its
        // blocker, not an open failure; the caller lists it with its own reason.
        if check["outcome"] == "unverified" && check["claimed_outcome"] != "passed" {
            continue;
        }
        let reference = check["tool_call_ref"].as_str().unwrap_or("");
        let label = format!("{} [{}]", name(check), reference);
        if check["claimed_outcome"] == "passed" {
            if check["evidence_gap"] == "revision_mismatch" {
                let scope = check["scope"]
                    .as_array()
                    .map(|paths| {
                        paths
                            .iter()
                            .filter_map(Value::as_str)
                            .collect::<Vec<_>>()
                            .join(", ")
                    })
                    .filter(|paths| !paths.is_empty())
                    .or_else(|| {
                        runs.iter()
                            .find(|r| r.reference() == reference)
                            .and_then(|r| r.work_set.as_ref())
                            .and_then(|binding| binding["work_set"].as_array())
                            .map(|paths| {
                                paths
                                    .iter()
                                    .filter_map(Value::as_str)
                                    .collect::<Vec<_>>()
                                    .join(", ")
                            })
                            .filter(|paths| !paths.is_empty())
                    })
                    .or_else(|| {
                        // A retained observation that no longer binds is stale, not
                        // missing: say which, so the worker investigates the right thing.
                        runs.iter()
                            .find(|r| r.reference() == reference)
                            .and_then(|r| r.receipt.get("work_set_observation"))
                            .and_then(|o| {
                                let paths = o["scope"]
                                    .as_array()?
                                    .iter()
                                    .filter_map(Value::as_str)
                                    .collect::<Vec<_>>()
                                    .join(", ");
                                (!paths.is_empty()).then(|| {
                                    if o["stable"] == true {
                                        format!("{paths} (recorded and stable during the run, but stale now: files in it, or files this assignment wrote outside it, changed after the run)")
                                    } else {
                                        format!("{paths} (recorded, but its files changed while the command ran)")
                                    }
                                })
                            })
                    })
                    .unwrap_or_else(|| {
                        "no work-set scope was recorded for this receipt".to_owned()
                    });
                items.push(format!(
                    "{label}: revision_mismatch: the receipt does not bind to the current checkout or work set. Observed scope: {scope}. Do not rerun the same command merely to obtain a new receipt; retain this check as unverified unless a safe, newly scoped run is authorized."
                ));
                continue;
            }
            if check["evidence_gap"] == "later_run_failed" {
                items.push(format!("{label}: later_run_failed: a later run of the same command failed; repair and rerun only after confirming safety and no unknown external effects, then cite the latest passing run; otherwise retain the failure with a blocker"));
                continue;
            }
            if check["evidence_gap"] == "unexpected_exit" {
                let observed = runs
                    .iter()
                    .find(|r| r.reference() == reference)
                    .map_or_else(
                        || "another status".to_owned(),
                        |r| format!("exit {}", r.receipt["exit_code"]),
                    );
                items.push(format!("{label}: unexpected_exit: the cited run ended with {observed}, not the stated expected_exit_code {}; the check's assertion did not hold. Repair and rerun only after confirming safety and no unknown external effects, then cite the run that ends with the expected status; otherwise retain the failure with a blocker", expected_exit(check)));
                continue;
            }
            // Other evidence gaps do not establish the cited run's exit status.
            if check["evidence_gap"] != "nonzero_exit" {
                continue;
            }
            if runs
                .iter()
                .any(|r| r.reference() == reference && r.is_unproved_inline_shell())
            {
                items.push(format!("{label}: nonzero_exit: cite the original failing inline shell as failed, not passed. Re-run it unchanged only after reconciling its receipt and confirming it is safe with no unknown external effects; otherwise retain the failure and submit assignment_outcome failed with a concrete blocker. Describe any exit-0 rerun in the report rather than citing it as passed."));
                continue;
            }
            items.push(format!("{label}: nonzero_exit: the cited run exited nonzero; repair and rerun only after confirming safety and no unknown external effects, then cite the passing run; otherwise retain the failure with a blocker. {EXPECTED_EXIT_HINT}"));
            continue;
        }
        if check["evidence_strength"] != "verified" {
            let gap = check["evidence_gap"]
                .as_str()
                .unwrap_or("unverified_failure");
            let signalled = runs
                .iter()
                .find(|r| r.reference() == reference)
                .filter(|r| gap == "call_incomplete" && r.ended_without_exit());
            if let Some(run) = signalled {
                let how = match run.receipt["signal"].as_i64() {
                    Some(signal) => format!("was killed by signal {signal}"),
                    None => "ended without an exit status".to_owned(),
                };
                items.push(format!("{label}: call_incomplete: the cited run {how}, so it is not a verified failure (and never a pass). If this command is a check of the assignment, rerun it only after reconciling its effects and safety and cite that receipt. If it is not a check (a teardown, shutdown or diagnostic step that ended after the checks you cite ran), do not cite it as failed: cite it as unverified with a blocker that names the residual risk, or leave it uncited and describe it in the report"));
                continue;
            }
            if gap == "technical_environment_failure" {
                items.push(format!("{label}: technical_environment_failure: git check-ignore reported that this checkout is not a Git repository; retain the original failure, do not repeat this inapplicable command, and submit any replacement as a separate check with the reason for the replacement and its own receipt"));
            } else {
                items.push(format!("{label}: {gap}: the failed check cites no verified failing run of this attempt; cite the failing command_run receipt, or rerun only after reconciling its effects and safety. If those remain unknown, retain the failure and submit assignment_outcome failed with a concrete blocker"));
            }
            continue;
        }
        let Some(failed) = runs.iter().find(|r| r.reference() == reference) else {
            continue;
        };
        let Some(latest) = failed.latest_rerun(runs) else {
            let original = if failed.operation == "outside_command" {
                "the original outside_command receipt"
            } else {
                "command_status for the original receipt"
            };
            let citation = if failed.is_unproved_inline_shell() {
                "cite only the failed check and describe the exit-zero rerun in the report; use a separate direct command to verify the check"
            } else {
                "cite the passing run under the same name"
            };
            items.push(format!("{label}: no_passing_rerun: no later run of the same {} argv, cwd and profile; use {original} to recover the argv and cwd. Re-run it unchanged only after reconciling its receipt and confirming the command has no unknown external effects and is safe to repeat; otherwise retain the original failed receipt and submit assignment_outcome failed with a concrete blocker. {citation}. {EXPECTED_EXIT_HINT}", program(failed)));
            continue;
        };
        let rerun = latest.reference();
        if !latest.complete() {
            items.push(format!("{label}: later_run_unresolved: the latest rerun [{rerun}] has no complete result; inspect it with command_status, or rerun only after confirming the command is safe and has no unknown external effects; otherwise retain the failure and submit assignment_outcome failed with a concrete blocker"));
            continue;
        }
        if latest.receipt["exit_code"] != 0 {
            items.push(format!("{label}: later_run_failed: the latest rerun [{rerun}] failed too; reconcile its receipt, then repair and rerun only if safe and free of unknown external effects; otherwise retain the failure and submit assignment_outcome failed with a concrete blocker"));
            continue;
        }
        if !latest.unique_reference(runs) {
            items.push(format!("{label}: rerun_ambiguous_ref: the latest rerun has no unique receipt; reconcile the command receipts before any repeat, and if safety or effects remain unknown retain the failure and submit assignment_outcome failed with a concrete blocker"));
            continue;
        }
        if latest.is_unproved_inline_shell() {
            if evaluated.iter().any(|c| c["tool_call_ref"] == rerun) {
                items.push(format!("{label}: rerun_trivial_command: [{rerun}] cannot verify a pass; submit only the failed check for this command and describe the rerun in the report. The runtime can close its history if the rerun binds to the submitted checkout or unchanged work set. Run the real check directly for a verified pass."));
            } else if latest.work_set.is_some() {
                items.push(format!("{label}: later_run_unrecorded: [{rerun}] binds only to its work set and a later command has unknown identity. Cite the original failure. A new run can close it only if repeating the command is safe, authorized and bound to the entire submitted checkout. Otherwise report the blocker."));
            } else {
                items.push(format!("{label}: inline_rerun_unbound: [{rerun}] cannot close the failure. Re-run the same command after your last edit only after confirming complete output, stable scope and no unknown external effects; submit the failed check without citing the rerun as passed. If safety is not established, retain the failure and submit assignment_outcome failed with a concrete blocker."));
            }
            continue;
        }
        let cited: Vec<&Value> = evaluated
            .iter()
            .filter(|c| c["tool_call_ref"] == rerun && c["claimed_outcome"] != "failed")
            .collect();
        match cited.as_slice() {
            [] if serde_json::from_value::<Vec<String>>(latest.receipt["argv"].clone())
                .is_ok_and(|a| trivial_command(&a)) =>
            {
                items.push(format!("{label}: rerun_trivial_command: [{rerun}] cannot verify or close this check. Retain the failure; only perform another run after reconciling effects and safety, and name a concrete blocker in assignment_outcome failed if no eligible rerun is possible."));
            }
            [] => items.push(format!("{label}: rerun_not_cited: the latest rerun [{rerun}] passed; cite it as a passed check named \"{}\"", name(check))),
            [c] if c["outcome"] != "passed" => {
                let gap = c["evidence_gap"].as_str().unwrap_or("unverified");
                items.push(format!("{label}: rerun_{gap}: the passing rerun [{rerun}] does not verify: {}", gap_hint(gap)));
            }
            _ => items.push(format!("{label}: later_run_unrecorded: a later command run of this attempt has no recorded identity; reconcile its effects before any repeat. If safety remains unknown, retain the failure and submit assignment_outcome failed with a concrete blocker")),
        }
    }
    items
}
pub fn resolved(check: &Value) -> bool {
    check["outcome"] == "failed"
        && [
            "closed_by",
            "retracted_by",
            "superseded_by",
            "attributed_to",
        ]
        .iter()
        .any(|k| check[*k].is_string())
}

/// Project-relative file paths a command's output names (`dir/file.ext`, with an
/// optional `:line:col` suffix). Absolute paths, parent traversals and dependency
/// directories are never project files and are not named.
fn named_paths(output: &str) -> Vec<String> {
    let mut found = std::collections::BTreeSet::new();
    for token in output.split(|c: char| c.is_whitespace() || "\"'()[]<>,;=`|{}".contains(c)) {
        let mut path = token.trim_start_matches("./");
        while let Some((head, tail)) = path.rsplit_once(':') {
            if tail.is_empty() || tail.bytes().all(|b| b.is_ascii_digit()) {
                path = head;
            } else {
                break;
            }
        }
        let name = path.rsplit('/').next().unwrap_or("");
        let ext = name.rsplit_once('.').map(|(_, e)| e).unwrap_or("");
        if path.len() < 3
            || path.len() > 200
            || path.starts_with('/')
            || !path.contains('/')
            || path
                .split('/')
                .any(|p| p.is_empty() || p == ".." || p == "node_modules" || p.starts_with('.'))
            || ext.is_empty()
            || ext.len() > 6
            || !ext.bytes().all(|b| b.is_ascii_alphanumeric())
        {
            continue;
        }
        found.insert(path.to_owned());
        if found.len() >= 64 {
            break;
        }
    }
    found.into_iter().collect()
}
/// The first other assignment (or task) whose own tools wrote `path`.
fn other_writer(
    db: &Connection,
    task: &str,
    assignment: &str,
    path: &str,
) -> CoreResult<Option<(String, String)>> {
    Ok(db
        .query_row(
            "SELECT e.task_id, c.assignment_id FROM runtime_events e
             JOIN trusted_channels c ON c.task_id=e.task_id
               AND c.channel_id=json_extract(e.payload_json,'$.channel_id')
             WHERE e.type IN ('NATIVE_PROJECT_WRITTEN','NATIVE_PROJECT_CHANGED')
               AND json_extract(e.payload_json,'$.path')=?1
               AND NOT (e.task_id=?2 AND c.assignment_id=?3) LIMIT 1",
            (path, task, assignment),
            |r| {
                Ok((
                    r.get(0)?,
                    r.get::<_, Option<String>>(1)?.unwrap_or_default(),
                ))
            },
        )
        .optional()?)
}
/// An objective or a published page can quote private IDs verbatim. Keep
/// that text intact and describe the scope separately, without probing IDs.
pub fn command_citation_guidance(text: &str) -> Option<&'static str> {
    let cites_output = text.split("lo_").skip(1).any(|tail| {
        let id = tail.strip_prefix("s_").unwrap_or(tail);
        id.as_bytes()
            .get(..12)
            .is_some_and(|p| p.iter().all(u8::is_ascii_hexdigit))
    });
    (cites_output || text.contains("large_output_id") || text.contains("native-command:"))
        .then_some("Quoted command references and private output IDs grant no access. Use read_report for the recorded summary. Only use command_status or command_wait for this channel's commands and read_large_output for explicitly authorized output. Do not probe historical IDs or replay commands to obtain handles.")
}

/// Project retained evidence for a new worker without changing the saved
/// receipt used by ownership checks and verification.
pub(crate) fn historical_commands(mut receipts: Value) -> Value {
    if let Some(items) = receipts.as_array_mut() {
        for item in items {
            if let Some(fields) = item.as_object_mut() {
                if let Some(reference) = fields.remove("tool_call_ref") {
                    fields.insert("historical_command_ref".into(), reference);
                    fields.insert("command_reference_available".into(), json!(false));
                    fields.remove("request_key");
                    if let Some(outcome) = fields.get_mut("outcome").and_then(Value::as_object_mut)
                    {
                        outcome.remove("tool_call_ref");
                    }
                }
            }
        }
    }
    receipts
}

/// The eligibility rule for a command receipt an earlier attempt produced (a
/// dependency continuation's `command_receipts`, a restart checkpoint's
/// `completed_commands`, or a reference remembered from a resumed session).
pub const EARLIER_ATTEMPT_RECEIPT_RULE: &str = "Earlier receipts are historical. Do not probe them with command_status or command_wait or replay commands to obtain handles. Inspect the retained summary, read_report or explicitly authorized read_large_output pages. result_submit verifies a check only with a receipt from a command this attempt ran. A prior receipt leaves the claim unverified (foreign_attempt). If a fresh check is required and safe, run it once in this attempt and cite the fresh receipt";

/// A cited reference this attempt cannot resolve (`tool_call_ref_unknown`) that is
/// a command receipt of another attempt of the same task becomes `foreign_attempt`,
/// with the eligibility rule in its blocker. Nothing is bound or verified: the
/// check keeps the outcome `evaluate` gave it, and receipts of other tasks are
/// never consulted.
pub fn classify_earlier_attempt_refs(
    db: &Connection,
    task: &str,
    channel: &str,
    checks: &mut [Value],
) -> CoreResult<()> {
    for check in checks.iter_mut() {
        if check["evidence_gap"] != "tool_call_ref_unknown" {
            continue;
        }
        let Some(reference) = check["tool_call_ref"].as_str().map(str::to_owned) else {
            continue;
        };
        let earlier: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM runtime_requests r
               JOIN trusted_channels c ON c.channel_id=r.actor AND c.task_id=r.task_id
              WHERE r.task_id=?1 AND r.operation IN ('command_run','outside_command')
                AND r.actor!=?2
                AND c.attempt_id IS NOT (SELECT attempt_id FROM trusted_channels WHERE channel_id=?2)
                AND coalesce(json_extract(r.result_json,'$.tool_call_ref'),
                    json_extract(r.result_json,'$.reply.structuredContent.tool_call_ref'))=?3)",
            (task, channel, &reference),
            |r| r.get(0),
        )?;
        if !earlier {
            continue;
        }
        check["evidence_gap"] = json!("foreign_attempt");
        if check["outcome"] == "unverified" && check["claimed_outcome"] == "passed" {
            check["blocker"] = json!(format!(
                "Runtime kept this passed claim unverified: foreign_attempt; {EARLIER_ATTEMPT_RECEIPT_RULE}."
            ));
        }
    }
    Ok(())
}

/// The runtime attributes a verified failed check that no passing rerun closed:
/// when its own recorded output names project files, every one of them was written
/// by another assignment or task and none lies in this assignment's work set (its
/// scope and its own writes), the failure belongs to that other work. The check
/// stays a failed run in the record (never a pass), carries `attributed_to` and
/// the `foreign_failure` evidence, and no longer blocks this assignment's result or
/// completion. Evidence the runtime cannot establish (no recorded work set, output
/// not retained inline and complete, a named file nobody else wrote) attributes
/// nothing: the check stays open. Never taken from a model argument.
pub fn attribute_foreign(
    db: &Connection,
    task: &str,
    assignment: &str,
    checks: &mut [Value],
    runs: &[Run],
) -> CoreResult<()> {
    for check in checks.iter_mut() {
        if check["outcome"] != "failed"
            || check["evidence_strength"] != "verified"
            || check["claimed_outcome"] == "passed"
            || resolved(check)
        {
            continue;
        }
        let Some(reference) = check["tool_call_ref"].as_str().map(str::to_owned) else {
            continue;
        };
        let Some(run) = runs.iter().find(|r| r.reference() == reference) else {
            continue;
        };
        let Some(output) = run.receipt["output"]
            .as_str()
            .filter(|o| run.receipt["byte_count"].as_u64() == Some(o.len() as u64))
        else {
            continue;
        };
        if !run.verified_failure() {
            continue;
        }
        let paths = named_paths(output);
        let Some(record) = work_set_record(db, task, &reference)? else {
            continue;
        };
        let mut own: Vec<String> = record["work_set"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|v| v.as_str().map(str::to_owned))
            .collect();
        own.extend(written_paths(db, task, assignment, None)?);
        let mut writers = Vec::new();
        let mut foreign = !paths.is_empty();
        for path in &paths {
            let other = if in_work_set(path, &own) {
                None
            } else {
                other_writer(db, task, assignment, path)?
            };
            match other {
                Some((t, a)) => writers.push(json!({"path":path,"task":t,"assignment":a})),
                None => {
                    foreign = false;
                    break;
                }
            }
        }
        if foreign {
            check["attributed_to"] = json!("other_work");
            check["foreign_failure"] = json!({"basis":"runtime_attribution",
                "named_paths":paths,"written_by_others":writers,
                "note":"Every project file the failing run's output names was written by other work and none belongs to this assignment; the check is a failed run recorded as foreign, not a pass of this assignment's own check."});
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    const DIGEST: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    fn run(reference: &str, order: i64, code: i64, argv: Value, output: &str) -> Run {
        Run {
            operation: "command_run".into(),
            order,
            output_verified: true,
            work_set: None,
            receipt: json!({"tool_call_ref":reference,"argv":argv,"cwd":"/fixture","profile":"development",
                "complete":true,"exit_code":code,"failure":null,"revision_digest":DIGEST,
                "output":output,"byte_count":output.len()}),
        }
    }
    fn check(outcome: &str, reference: &str) -> Value {
        json!({"name":"check","outcome":outcome,"tool_call_ref":reference})
    }
    fn python(source: &str) -> Value {
        json!(["python3", "-B", "-c", source])
    }
    fn evaluate_pair(checks: &[Value], runs: &[Run]) -> CoreResult<Vec<Value>> {
        evaluate(checks, runs, Some(DIGEST))
    }
    #[test]
    fn only_a_bound_terminal_workflow_status_supersedes_an_optional_field_error() {
        use sha2::{Digest, Sha256};
        let prefix = "1234567";
        let sha = format!("{prefix}{}", "a".repeat(33));
        let url = "https://github.com/acme/mobile/actions/runs/42";
        let push = run(
            "push",
            1,
            0,
            json!(["git", "push", "origin", "dev"]),
            "To github.com:acme/mobile.git\n   4433221..1234567  dev -> dev\n",
        );
        let dispatch = run(
            "dispatch",
            2,
            0,
            json!(["gh", "workflow", "run", "ios.yml", "--ref", "dev"]),
            url,
        );
        let invalid = "databaseId,headSha,headBranch,runNumber,status,conclusion,url";
        let valid = invalid.replace("runNumber", "number");
        let query = |fields: &str| json!(["gh", "run", "view", "42", "--json", fields]);
        let bad = run(
            "bad",
            3,
            1,
            query(invalid),
            "Unknown JSON field: \"runNumber\"\nAvailable fields:\n  number\n",
        );
        let metadata = json!({"databaseId":42,"headSha":sha,"headBranch":"dev","number":49,
            "status":"in_progress","conclusion":"","url":url});
        let first = run("first", 4, 0, query(&valid), &metadata.to_string());
        let mut final_status = metadata;
        final_status["status"] = json!("completed");
        final_status["conclusion"] = json!("success");
        let good = run("good", 5, 0, query(&valid), &final_status.to_string());
        let checks = [check("failed", "bad"), check("passed", "good")];
        for case in [
            "ok",
            "repeated_error",
            "repo",
            "run",
            "sha",
            "push",
            "status",
            "conclusion",
            "cwd",
            "truncated",
            "mandatory",
            "runtime",
            "digest",
            "unverified_dispatch",
            "no_anchor",
            "side_effect",
            "wrong_fields",
        ] {
            let mut runs = vec![
                push.clone(),
                dispatch.clone(),
                bad.clone(),
                first.clone(),
                good.clone(),
            ];
            let mut output = final_status.clone();
            match case {
                "ok" => {}
                "repeated_error" => {
                    let mut second = bad.clone();
                    second.order = 6;
                    second.receipt["tool_call_ref"] = json!("bad2");
                    runs.push(second);
                    runs[4].order = 7;
                }
                "repo" => output["url"] = json!("https://github.com/other/mobile/actions/runs/42"),
                "run" => output["databaseId"] = json!(43),
                "sha" => output["headSha"] = json!(format!("{prefix}{}", "b".repeat(33))),
                "push" => {
                    runs[0].receipt["output"] =
                        json!("To github.com:acme/mobile.git\n   0abcdef..7654321  dev -> dev\n")
                }
                "status" => output["status"] = json!("in_progress"),
                "conclusion" => output["conclusion"] = json!("failure"),
                "cwd" => runs[4].receipt["cwd"] = json!("/other"),
                "truncated" => runs[3].receipt["output_truncated"] = json!(true),
                "mandatory" => runs[2].receipt["required_plan_check"] = json!(true),
                "runtime" => runs[2].receipt["runtime_verification"] = json!(true),
                "digest" => runs[4].receipt["revision_digest"] = Value::Null,
                "unverified_dispatch" => runs[1].output_verified = false,
                "no_anchor" => runs[3].receipt["argv"] = json!(["gh", "version"]),
                "side_effect" => {
                    runs[2].receipt["argv"] =
                        json!(["gh", "workflow", "run", "ios.yml", "--ref", "dev"])
                }
                "wrong_fields" => runs[4].receipt["argv"][5] = json!("number,url"),
                _ => unreachable!(),
            }
            runs[4].receipt["output"] = json!(output.to_string());
            for r in &mut runs {
                let body = r.receipt["output"].as_str().unwrap();
                let hash = format!("{:x}", Sha256::digest(body.as_bytes()));
                r.receipt["byte_count"] = json!(body.len());
                r.bind_output_body(&hash);
            }
            let relevant = relevant_references(&checks, &runs);
            for r in &mut runs {
                r.output_verified &= relevant.contains(r.reference());
            }
            let evaluated = evaluate_pair(&checks, &runs).unwrap();
            assert_eq!(evaluated[0]["outcome"], "failed", "{case}");
            assert_eq!(
                evaluated[0]["superseded_by"] == "good",
                matches!(case, "ok" | "repeated_error"),
                "{case}"
            );
        }
    }

    #[test]
    fn unrelated_output_is_not_hashed_but_matching_uncited_history_is() {
        let runs = vec![
            run("bad", 1, 1, json!(["cargo", "test"]), ""),
            run("rerun", 2, 0, json!(["cargo", "test"]), ""),
            run("unrelated", 3, 0, json!(["cargo", "build"]), ""),
        ];
        assert_eq!(
            relevant_references(&[check("failed", "bad")], &runs),
            ["bad".to_string(), "rerun".to_string()].into()
        );
    }
    // Ported from test_check_history / test_check_closure_fixes cross-operation cases.
    #[test]
    fn exact_latest_rerun_table() {
        for case in [
            "exact",
            "outside",
            "outside_reverse",
            "argv",
            "cwd",
            "profile",
            "name",
            "earlier",
            "uncited_failure",
            "unresolved",
            "unrecorded",
            "uncited_success",
            "duplicate",
            "missing_ref",
            "never_launched_between",
            "never_launched_same_after",
            "settled_unknown_between",
        ] {
            let bad = run("bad", 1, 1, json!(["cargo", "test"]), "failed");
            // What `settle_unrecorded_tx` leaves for a call whose payload never left
            // sandbox preparation: argv only, no cwd or profile, no exit.
            let unreleased = |reference: &str, order: i64, outcome: &str, failure: &str| Run {
                operation: "command_run".into(),
                order,
                output_verified: false,
                work_set: None,
                receipt: json!({"tool_call_ref":reference,"argv":["cargo","test"],"complete":false,
                    "settled":true,"exit_code":null,"failure":failure,"outcome":outcome,
                    "launched":if outcome == "not_started" {json!(false)} else {Value::Null},
                    "settlement_evidence":"payload_never_released"}),
            };
            let mut good = run("good", 2, 0, json!(["cargo", "test"]), "passed");
            let mut runs = vec![bad, good.clone()];
            let mut checks = vec![check("failed", "bad"), check("passed", "good")];
            match case {
                "outside" => runs[1].operation = "outside_command".into(),
                "outside_reverse" => runs[0].operation = "outside_command".into(),
                "argv" => runs[1].receipt["argv"] = json!(["cargo", "test", "other"]),
                "cwd" => runs[1].receipt["cwd"] = json!("/other"),
                "profile" => runs[1].receipt["profile"] = json!("guarded"),
                "name" => checks[1]["name"] = json!("other"),
                "earlier" => runs[1].order = 0,
                "uncited_failure" => {
                    good.order = 3;
                    good.receipt["tool_call_ref"] = json!("late");
                    good.receipt["exit_code"] = json!(1);
                    runs.push(good);
                }
                "unresolved" => {
                    good.order = 3;
                    good.receipt["tool_call_ref"] = json!("late");
                    good.receipt["complete"] = json!(false);
                    runs.push(good);
                }
                "unrecorded" => {
                    good.order = 3;
                    good.receipt["tool_call_ref"] = json!("late");
                    good.receipt["argv"] = Value::Null;
                    runs.push(good);
                }
                "uncited_success" => {
                    good.order = 3;
                    good.receipt["tool_call_ref"] = json!("new");
                    runs.push(good);
                }
                "duplicate" => checks.push(check("passed", "good")),
                "missing_ref" => checks[1]["tool_call_ref"] = json!("unknown"),
                // Observed: sandbox preparation timed out for a rerun, then the exact
                // rerun passed. The never-released call must not keep the failure open.
                "never_launched_between" => {
                    runs[1].order = 3;
                    runs.push(unreleased(
                        "unreleased",
                        2,
                        "not_started",
                        "command_not_started",
                    ));
                }
                // Even with a full identity, a never-launched later call is not a later run.
                "never_launched_same_after" => {
                    let mut late = unreleased("late", 3, "not_started", "command_not_started");
                    late.receipt["cwd"] = json!("/fixture");
                    late.receipt["profile"] = json!("development");
                    runs.push(late);
                }
                // A call that may have started with an unknown outcome still blocks.
                "settled_unknown_between" => {
                    runs[1].order = 3;
                    runs.push(unreleased(
                        "unknown",
                        2,
                        "unknown",
                        "spawn_or_capture_failed",
                    ));
                }
                _ => (),
            }
            let result = evaluate_pair(&checks, &runs).unwrap();
            assert_eq!(result[0]["outcome"], "failed", "{case}");
            assert_eq!(
                result[0]["closed_by"] == "good",
                matches!(
                    case,
                    "exact"
                        | "outside"
                        | "outside_reverse"
                        | "duplicate"
                        | "never_launched_between"
                        | "never_launched_same_after"
                        | "missing_ref"
                        | "name"
                        | "unrecorded"
                        | "settled_unknown_between"
                ),
                "{case}"
            );
            if case == "never_launched_same_after" {
                assert_eq!(result[1]["outcome"], "passed", "{case}");
                assert!(result[1]["evidence_gap"].is_null(), "{case}");
            }
            assert_eq!(result[0]["evidence_strength"], "verified", "{case}");
            if case == "uncited_failure" {
                assert_eq!(result[1]["outcome"], "failed");
            }
            if case == "unresolved" {
                assert_eq!(result[1]["outcome"], "unverified");
            }
        }
    }
    #[test]
    fn evidence_strength_and_kept_claims_table() {
        for (case, outcome, strength, gap) in [
            ("valid", "passed", "verified", None),
            ("trivial", "unverified", "none", Some("trivial_command")),
            (
                "unknown",
                "unverified",
                "none",
                Some("tool_call_ref_unknown"),
            ),
            (
                "missing",
                "unverified",
                "none",
                Some("tool_call_ref_missing"),
            ),
            ("incomplete", "unverified", "none", Some("call_incomplete")),
            ("truncated", "unverified", "none", Some("call_incomplete")),
            ("digest", "unverified", "none", Some("revision_mismatch")),
            ("nonzero", "failed", "verified", Some("nonzero_exit")),
            ("not_run", "not_run", "none", None),
            ("unverified", "unverified", "none", None),
        ] {
            let mut runs = vec![run("one", 1, 0, json!(["cargo", "test"]), "ok")];
            let mut c = check("passed", "one");
            match case {
                "trivial" => runs[0].receipt["argv"] = json!(["env", "A=1", "ls"]),
                "unknown" => c["tool_call_ref"] = json!("foreign"),
                "missing" => c
                    .as_object_mut()
                    .unwrap()
                    .remove("tool_call_ref")
                    .map(|_| ())
                    .unwrap(),
                "incomplete" => runs[0].receipt["complete"] = json!(false),
                "truncated" => runs[0].output_verified = false,
                "digest" => runs[0].receipt["revision_digest"] = Value::Null,
                "nonzero" => runs[0].receipt["exit_code"] = json!(1),
                "not_run" | "unverified" => {
                    c["outcome"] = json!(case);
                    c["blocker"] = json!("policy");
                }
                _ => (),
            }
            let out = evaluate_pair(&[c], &runs).unwrap();
            assert_eq!(out[0]["outcome"], outcome, "{case}");
            assert_eq!(out[0]["evidence_strength"], strength, "{case}");
            assert_eq!(out[0]["evidence_gap"], json!(gap), "{case}");
        }
    }
    #[test]
    fn probe_withdrawn_retains_verified_failed_history() {
        for (case, eligible) in [
            ("verified", true),
            ("unknown", false),
            ("incomplete", false),
            ("zero_exit", false),
            ("empty", false),
            ("project_test", false),
            ("mandatory", false),
        ] {
            let mut runs = vec![run(
                "one",
                1,
                22,
                json!(["curl", "--fail", "https://invalid.test"]),
                "curl: (22) The requested URL returned error: 404",
            )];
            let mut c = check("failed", "one");
            runs[0].receipt["verified_output_body"] = json!(true);
            c["probe_withdrawn"] = json!("Expected exploratory 404");
            match case {
                "project_test" => runs[0].receipt["argv"] = json!(["npm", "test"]),
                "mandatory" => runs[0].receipt["required_plan_check"] = json!(true),
                "unknown" => runs.clear(),
                "incomplete" => runs[0].output_verified = false,
                "zero_exit" => runs[0].receipt["exit_code"] = json!(0),
                "empty" => c["probe_withdrawn"] = json!(" "),
                _ => (),
            }
            let out = evaluate_pair(&[c], &runs).unwrap();
            assert_eq!(out[0]["outcome"], "failed");
            assert_eq!(
                out[0]["retracted_by"] == "probe_withdrawn",
                eligible,
                "{case}"
            );
        }
    }
    const BAD: &str = "import re; re.search('(', 'subject')";
    const GOOD: &str = "import re; re.search('subject', 'subject')";
    const ERROR: &str =
        "Traceback:\n  File \"<string>\", line 1\nre.error: missing ), unterminated subpattern\n";
    #[test]
    fn reviewer_fixture_correction_preserves_history_without_verifying_the_new_expectation() {
        let assertion = "    assert value == (('a', 1) if label else ('b', 2))";
        let source = format!(
            "import subprocess\nfor label in [1, 0]:\n    child = subprocess.run(['fixture-cli'], check=True)\n    value = child.returncode\n    print(label, value)\n{assertion}"
        );
        let corrected = source.replace("('b', 2)", "('c', 3)");
        let observed = "first a 1\nsecond c 3\n";
        let error = format!(
            "Traceback (most recent call last):\n  File \"<string>\", line 6, in <module>\n{assertion}\nAssertionError\n{observed}"
        );
        for case in [
            "valid",
            "mandatory",
            "changed_output",
            "changed_project",
            "missing_output",
            "execution",
            "changed_command",
        ] {
            let mut runs = vec![
                run("bad", 1, 1, python(&source), &error),
                run("good", 2, 0, python(&corrected), observed),
                run("mandatory", 3, 0, json!(["npm", "test"]), "pass"),
            ];
            for r in &mut runs {
                r.receipt["verified_output_body"] = json!(true);
                r.receipt["probe_checkout_unchanged"] = json!(true);
            }
            match case {
                "mandatory" => runs[0].receipt["required_plan_check"] = json!(true),
                "changed_output" => runs[1].receipt["output"] = json!("other"),
                "changed_project" => runs[1].receipt["probe_checkout_unchanged"] = json!(false),
                "missing_output" => runs[1].receipt["verified_output_body"] = json!(false),
                "changed_command" => {
                    runs[1].receipt["argv"] =
                        python(&corrected.replace("fixture-cli", "another-cli"))
                }
                _ => (),
            }
            let mut checks = vec![
                check("failed", "bad"),
                check("passed", "good"),
                check("passed", "mandatory"),
            ];
            checks[2]["name"] = json!("project contract");
            checks[0]["invocation_error"] =
                json!({"corrected_by":"good","reason":"Exploratory expectation was unsupported"});
            let result = evaluate_with_review(&checks, &runs, Some(DIGEST), case != "execution");
            if case == "valid" {
                let out = result.unwrap();
                assert_eq!(out[0]["outcome"], "failed");
                assert_eq!(out[0]["retracted_by"], "good");
                assert_eq!(out[1]["outcome"], "unverified");
                assert_eq!(out[2]["evidence_strength"], "verified");
                let restored = reevaluate_recorded(&out, &runs, Some(DIGEST), true).unwrap();
                assert_eq!(restored[1]["diagnostic_for"], "bad");
                runs[1].output_verified = false;
                assert!(reevaluate_recorded(&out, &runs, Some(DIGEST), true).is_err());
            } else {
                assert_eq!(
                    result.unwrap_err().code(),
                    "invalid_check_retraction",
                    "{case}"
                );
            }
        }
    }

    #[test]
    fn supported_correction_shapes_table() {
        for (bad, good, output) in [
            (BAD, GOOD, ERROR),
            (
                "assert (",
                "assert True",
                "SyntaxError: '(' was never closed\n",
            ),
            (
                "items=['a', 'b']; assert len(items)==3",
                "items=['a', 'b']; assert len(items)==2",
                "File \"<string>\"\nAssertionError\n",
            ),
            (
                "items=[2, 1]; assert sorted(items)==[2, 1]; assert sum(items)==3",
                "items=[2, 1]; assert sorted(items)==[1, 2]; assert sum(items)==3",
                "File \"<string>\"\nAssertionError\n",
            ),
        ] {
            for (field, derived, current) in [
                ("invocation_error", "retracted_by", "retracted"),
                ("command_correction", "superseded_by", "superseded"),
            ] {
                let runs = vec![
                    run("bad", 1, 1, python(bad), output),
                    run("good", 2, 0, python(good), ""),
                ];
                let mut checks = vec![check("failed", "bad"), check("passed", "good")];
                checks[0][field] = json!({"reason":"my invocation mistake","corrected_by":"good"});
                let out = evaluate_pair(&checks, &runs).unwrap();
                assert_eq!(out[0]["outcome"], "failed", "{bad}");
                assert_eq!(out[0][derived], "good");
                assert_eq!(out[0]["current_outcome"], current);
                assert_eq!(out[0]["evidence_strength"], "verified");
                assert!(out[0]["closed_by"].is_null());
                // Derived links never authorize a later lost or changed observation.
                let mut lost = runs.clone();
                lost[1].output_verified = false;
                assert!(evaluate_pair(&out, &lost).is_err());
            }
        }
    }

    #[test]
    fn replacement_proposal_keeps_failed_receipt_pending_independent_review() {
        let failed_argv = python("assert False");
        let corrected_argv = python("assert True");
        let runs = vec![
            run("a1-old", 1, 1, failed_argv, "AssertionError\n"),
            run(
                "a1-old-retry",
                2,
                1,
                python("assert False"),
                "AssertionError\n",
            ),
            run("a1-corrected", 3, 0, corrected_argv, ""),
        ];
        let mut failed = check("failed", "a1-old");
        failed["replacement_proposal"] = json!({
            "criterion":"A1",
            "corrected_by":"a1-corrected",
            "reason":"The corrected driver uses a cursor-from-end strategy; independent review must decide whether it tests the same A1 criterion."
        });
        let mut second = check("failed", "a1-old-retry");
        second["name"] = json!("A1 prototype driver retry");
        second["replacement_proposal"] = json!({
            "criterion":"A1",
            "corrected_by":"a1-corrected",
            "reason":"The same corrected receipt is proposed for the second original A1 attempt; review both failures explicitly."
        });
        let mut a2 = check("failed", "a2-failed");
        a2["name"] = json!("A2 independent check");
        let runs = {
            let mut runs = runs;
            runs.push(run(
                "a2-failed",
                4,
                1,
                python("assert False"),
                "AssertionError\n",
            ));
            runs
        };
        let corrected = check("passed", "a1-corrected");
        let out = evaluate_pair(&[failed, second, corrected, a2], &runs).unwrap();
        assert_eq!(out[0]["outcome"], "failed");
        assert_eq!(out[0]["replacement_review"]["status"], "pending");
        assert!(out[0]["superseded_by"].is_null());
        assert_eq!(out[1]["outcome"], "failed");
        assert!(out[1]["superseded_by"].is_null());
        assert_eq!(out[2]["outcome"], "passed");
        assert_eq!(out[3]["outcome"], "failed");
        assert!(out[3]["replacement_review"].is_null());

        let mut forged = out[0].clone();
        forged["replacement_proposal"]["corrected_by"] = json!("missing-receipt");
        assert!(matches!(
            evaluate_pair(&[forged, out[1].clone(), out[2].clone(), out[3].clone()], &runs),
            Err(error) if error.code() == "invalid_replacement_proposal"
        ));
    }

    #[test]
    fn replacement_proposal_rejects_mixed_correction_intents() {
        let runs = vec![
            run("a1-old", 1, 1, python("assert False"), "AssertionError\n"),
            run("a1-corrected", 2, 0, python("assert True"), ""),
        ];
        let mut failed = check("failed", "a1-old");
        failed["replacement_proposal"] = json!({
            "criterion":"A1",
            "corrected_by":"a1-corrected",
            "reason":"Ask an independent reviewer to compare the corrected driver."
        });
        failed["command_correction"] = json!({
            "corrected_by":"a1-corrected",
            "reason":"Also treat this as a command correction."
        });
        let corrected = check("passed", "a1-corrected");
        assert!(matches!(
            evaluate_pair(&[failed, corrected], &runs),
            Err(error) if error.code() == "invalid_replacement_proposal"
        ));
    }
    #[test]
    fn unsafe_corrections_table() {
        for case in [
            "foreign",
            "claimed",
            "earlier",
            "duplicate",
            "missing",
            "different_name",
            "incomplete",
            "truncated",
            "lost_bad_body",
            "lost_good_body",
            "later_failure",
            "later_unresolved",
            "different_profile",
            "different_operation",
            "runtime_verification",
            "empty_reason",
            "real_failure",
            "changed_assertion",
            "test_runner",
            "bad_expectation",
            "unrecorded",
        ] {
            let mut runs = vec![
                run("bad", 1, 1, python(BAD), ERROR),
                run("good", 2, 0, python(GOOD), ""),
            ];
            let mut checks = vec![check("failed", "bad"), check("passed", "good")];
            checks[0]["invocation_error"] = json!({"corrected_by":"good","reason":"mistake"});
            match case {
                "foreign" => runs.remove(1).output_verified = false,
                "claimed" => checks[1]["tool_call_ref"] = json!("unknown"),
                "earlier" => runs[1].order = 0,
                "duplicate" => checks.push(checks[1].clone()),
                "missing" => {
                    checks.pop();
                }
                "different_name" => checks[1]["name"] = json!("other"),
                "incomplete" => runs[1].receipt["complete"] = json!(false),
                "truncated" | "lost_good_body" => runs[1].output_verified = false,
                "lost_bad_body" => runs[0].output_verified = false,
                "different_profile" => runs[1].receipt["profile"] = json!("other"),
                "different_operation" => runs[1].operation = "outside_command".into(),
                "runtime_verification" => {
                    runs[0].receipt["runtime_verification"] = json!({"command_ref":"v"})
                }
                "empty_reason" => checks[0]["invocation_error"]["reason"] = json!(" "),
                "real_failure" => runs[0].receipt["argv"] = json!(["cargo", "test"]),
                "changed_assertion" => {
                    runs[0].receipt["argv"] = python("import re; re.search('x','x'); assert False");
                    runs[1].receipt["argv"] = python("import re; re.search('x','x'); assert True");
                }
                "test_runner" => {
                    runs[0].receipt["argv"] =
                        python("import unittest; import re; re.search('(','x')");
                    runs[1].receipt["argv"] =
                        python("import unittest; import re; re.search('x','x')");
                }
                "bad_expectation" => {
                    runs[0].receipt["argv"] = python("items=[1,2]; assert len(items)==3");
                    runs[1].receipt["argv"] = python("items=[1,2,3]; assert len(items)==3");
                    runs[0].receipt["output"] = json!("File \"<string>\"\nAssertionError\n");
                }
                "later_failure" | "later_unresolved" | "unrecorded" => {
                    let mut late = runs[0].clone();
                    late.order = 3;
                    late.receipt["tool_call_ref"] = json!("late");
                    if case == "later_unresolved" {
                        late.receipt["complete"] = json!(false);
                    }
                    if case == "unrecorded" {
                        late.receipt["argv"] = Value::Null;
                    }
                    runs.push(late);
                }
                _ => (),
            }
            assert_eq!(
                evaluate_pair(&checks, &runs).unwrap_err().code(),
                "invalid_check_retraction",
                "{case}"
            );
        }
    }
    #[test]
    fn argparse_supersession_is_only_a_startup_error() {
        for (output, code, allowed) in [
            (
                "usage: check.py [-h] action\ncheck.py: error: unrecognized arguments: --check\n",
                2,
                true,
            ),
            (
                "usage: check.py [-h] action\ncheck.py: error: the following arguments are required: action\n",
                2,
                true,
            ),
            (
                "project test failed\nusage: check.py\ncheck.py: error: unrecognized arguments: --check\n",
                2,
                false,
            ),
            (
                "usage: check.py\ncheck.py: error: unrecognized arguments: --check\n",
                1,
                false,
            ),
        ] {
            let runs = vec![
                run(
                    "bad",
                    1,
                    code,
                    json!(["python3", "-B", "check.py", "--check"]),
                    output,
                ),
                run(
                    "good",
                    2,
                    0,
                    json!(["python3", "-B", "check.py", "check"]),
                    "",
                ),
            ];
            let mut checks = vec![check("failed", "bad"), check("passed", "good")];
            checks[0]["command_correction"] =
                json!({"corrected_by":"good","reason":"argument typo"});
            let out = evaluate_pair(&checks, &runs);
            assert_eq!(out.is_ok(), allowed, "{output}");
        }
    }

    /// Owner store 2026-11-19 (cortex store, one attempt): the exact rerun of a failed
    /// rendered-layout check passed three times while another task wrote Rust files
    /// elsewhere in the shared checkout; no run kept a checkout digest, the failure
    /// could never close and the attempt was replanned. A run whose own work set was
    /// unchanged across the run and at submission now verifies, bound to that set.
    #[test]
    fn a_work_set_binding_verifies_a_pass_and_closes_its_failure() {
        let binding =
            json!({"kind":"work_set","work_set":["packages/ui/**"],"digest":"b".repeat(64)});
        let bad = run("bad", 1, 1, json!(["npm", "test"]), "failed");
        let mut good = run("good", 2, 0, json!(["npm", "test"]), "passed");
        // The checkout changed during the run: no checkout digest.
        good.receipt["revision_digest"] = Value::Null;
        let checks = vec![check("failed", "bad"), check("passed", "good")];
        let unbound = evaluate_pair(&checks, &[bad.clone(), good.clone()]).unwrap();
        assert_eq!(unbound[1]["evidence_gap"], "revision_mismatch");
        assert!(unbound[0]["closed_by"].is_null());
        good.work_set = Some(binding.clone());
        let out = evaluate_pair(&checks, &[bad, good]).unwrap();
        assert_eq!(out[1]["outcome"], "passed");
        assert_eq!(out[1]["evidence_strength"], "verified");
        assert_eq!(out[1]["revision_binding"], binding);
        assert_eq!(out[0]["closed_by"], "good");
        // An exact checkout match is reported as such; a model cannot supply either.
        let mut claimed = check("passed", "one");
        claimed["revision_binding"] = binding.clone();
        let exact = evaluate_pair(
            &[claimed.clone()],
            &[run("one", 1, 0, json!(["cargo", "test"]), "")],
        )
        .unwrap();
        assert_eq!(exact[0]["revision_binding"], json!({"kind":"checkout"}));
        let mut stale = run("one", 1, 0, json!(["cargo", "test"]), "");
        stale.receipt["revision_digest"] = json!("c".repeat(64));
        let out = evaluate_pair(&[claimed], &[stale]).unwrap();
        assert_eq!(out[0]["evidence_gap"], "revision_mismatch");
        assert!(out[0]["revision_binding"].is_null());
    }
    /// `open_failed_check` named nothing (an empty `missing`), and its hint always
    /// said to rerun the same command, also when the passing rerun had already run
    /// and only its revision binding was missing.
    #[test]
    fn open_items_name_the_check_its_receipt_and_the_actual_gap() {
        let bad = run("bad", 1, 1, json!(["npm", "test"]), "failed");
        let mut good = run("good", 2, 0, json!(["npm", "test"]), "passed");
        let items = |checks: &[Value], runs: &[Run]| {
            open_items(&evaluate_pair(checks, runs).unwrap(), runs)
        };
        let failed = check("failed", "bad");
        assert!(items(&[failed.clone()], &[bad.clone()])[0]
            .starts_with("check [bad]: no_passing_rerun: no later run of the same npm argv"));
        // An uncited exact rerun the runtime observed closes the failure itself (flaky);
        // one that did not observe the submitted checkout still has to be cited.
        assert!(items(&[failed.clone()], &[bad.clone(), good.clone()]).is_empty());
        let mut inexact = good.clone();
        inexact.receipt["revision_digest"] = json!("b".repeat(64));
        assert!(items(&[failed.clone()], &[bad.clone(), inexact])[0]
            .starts_with("check [bad]: rerun_not_cited: the latest rerun [good] passed"));
        let mut other = check("passed", "good");
        other["name"] = json!("other");
        // The exact passing rerun closes the failure whatever name cites it.
        assert!(items(&[failed.clone(), other], &[bad.clone(), good.clone()]).is_empty());
        good.receipt["revision_digest"] = Value::Null;
        let mismatch = items(
            &[failed.clone(), check("passed", "good")],
            &[bad.clone(), good.clone()],
        );
        assert!(mismatch[0].starts_with("check [bad]: rerun_revision_mismatch: the passing rerun [good] does not verify: it observed neither"), "{mismatch:?}");
        assert!(!mismatch[0].contains("no later run"));
        let mut stale_claim = check("passed", "good");
        stale_claim["name"] = json!("stale scope");
        let mut scoped = good.clone();
        scoped.receipt["revision_digest"] = json!("b".repeat(64));
        stale_claim["scope"] = json!(["packages/ui/**", "src/app.ts"]);
        let scoped_items = items(&[stale_claim], &[scoped]);
        assert!(
            scoped_items[0].contains("Observed scope: packages/ui/**, src/app.ts"),
            "{scoped_items:?}"
        );
        assert!(
            scoped_items[0].contains("Do not rerun the same command"),
            "{scoped_items:?}"
        );
        // A retained work-set observation that no longer binds is stale (or changed
        // while the command ran), never reported as missing; absent evidence stays missing.
        let mut observed = good.clone();
        observed.receipt["revision_digest"] = json!("b".repeat(64));
        let none = items(&[check("passed", "good")], &[observed.clone()]);
        assert!(
            none[0].contains("no work-set scope was recorded"),
            "{none:?}"
        );
        observed.receipt["work_set_observation"] =
            json!({"scope":["packages/ui/**"],"stable":true});
        let stale = items(&[check("passed", "good")], &[observed.clone()]);
        assert!(
            stale[0].contains("packages/ui/** (recorded and stable during the run, but stale now"),
            "{stale:?}"
        );
        assert!(
            !stale[0].contains("no work-set scope was recorded"),
            "{stale:?}"
        );
        observed.receipt["work_set_observation"] =
            json!({"scope":["packages/ui/**"],"stable":false});
        let moving = items(&[check("passed", "good")], &[observed]);
        assert!(
            moving[0].contains("changed while the command ran"),
            "{moving:?}"
        );
        let mut late = run("late", 3, 1, json!(["npm", "test"]), "again");
        late.receipt["tool_call_ref"] = json!("late");
        assert!(
            items(&[failed.clone()], &[bad.clone(), good.clone(), late])[0]
                .contains("later_run_failed: the latest rerun [late] failed too")
        );
        // A missing receipt proves no exit status.
        assert!(items(&[check("passed", "missing")], &[]).is_empty());
        // A passed claim of a nonzero run is an open failure with its own item.
        assert!(items(&[check("passed", "bad")], &[bad.clone()])[0]
            .starts_with("check [bad]: nonzero_exit:"));
        // A closed failure names nothing.
        let ok = run("ok", 2, 0, json!(["npm", "test"]), "passed");
        assert!(items(&[failed, check("passed", "ok")], &[bad, ok]).is_empty());
    }
    #[test]
    fn worker_rerun_and_diagnostic_exit_keep_distinct_evidence() {
        let argv = json!([
            "bash",
            "-c",
            "umask 022; export PATH=\"$HOME/bin:$PATH\"; exec npm --prefix packages/workspace-ui run test"
        ]);
        let failed = run("failed", 1, 1, argv.clone(), "failed");
        let passed = run("passed", 2, 0, argv, "");
        let result = evaluate_pair(
            &[check("failed", "failed"), check("passed", "passed")],
            &[failed, passed],
        )
        .unwrap();
        assert_eq!(result[0]["closed_by"], "passed");
        assert_eq!(result[1]["evidence_strength"], "verified");

        for argv in [
            json!(["git", "diff", "--no-index", "--check", "/dev/null", "file"]),
            json!(["git", "grep", "needle"]),
            json!(["diff", "one", "two"]),
        ] {
            let diagnostic = run("diagnostic", 1, 1, argv, "");
            assert!(diagnostic.diagnostic_result());
            assert!(!diagnostic.verified_failure());
            assert!(!diagnostic.presented_failure());
        }
        for (argv, code) in [
            (json!(["git", "grep", "-q", "needle"]), 1),
            (
                json!(["git", "diff", "--no-index", "--check", "/dev/null", "file"]),
                3,
            ),
            (json!(["diff", "one", "two"]), 2),
        ] {
            assert!(run("failure", 1, code, argv, "").presented_failure());
        }
    }
    /// A check may state the exit status that is its success; the runtime verifies
    /// it against the receipt, and any other status (a signal included) is not a pass.
    #[test]
    fn a_stated_expected_exit_is_verified_against_the_receipt() {
        let pgrep = || json!(["pgrep", "-a", "-f", "qemu-system"]);
        let expecting = |outcome: &str, reference: &str, code: Value| {
            let mut c = check(outcome, reference);
            c["expected_exit_code"] = code;
            c
        };
        let success = run("success", 1, 0, json!(["cargo", "test"]), "");
        let claim = expecting("passed", "success", json!(0));
        let stated = evaluate_pair(&[claim.clone()], &[success.clone()]).unwrap();
        assert_eq!(stated[0], {
            let mut plain =
                evaluate_pair(&[check("passed", "success")], &[success.clone()]).unwrap();
            plain[0]["expected_exit_code"] = json!(0);
            plain.remove(0)
        });
        assert_eq!(stated[0]["outcome"], "passed");
        assert_eq!(stated[0]["evidence_strength"], "verified");
        let missing = evaluate_pair(&[claim.clone()], &[]).unwrap();
        assert_eq!(missing[0]["outcome"], "unverified");
        assert_eq!(missing[0]["evidence_gap"], "tool_call_ref_unknown");
        let mut unverified = success.clone();
        unverified.output_verified = false;
        let result = evaluate_pair(&[claim.clone()], &[unverified]).unwrap();
        assert_eq!(result[0]["outcome"], "unverified");
        assert_eq!(result[0]["evidence_gap"], "call_incomplete");
        let mut failure = success.clone();
        failure.receipt["exit_code"] = json!(101);
        let result = evaluate_pair(&[claim.clone()], &[failure.clone()]).unwrap();
        assert_eq!(result[0]["outcome"], "failed");
        assert_eq!(result[0]["evidence_gap"], "nonzero_exit");
        failure.receipt["tool_call_ref"] = json!("rerun");
        failure.order = 2;
        let result = evaluate_pair(&[claim], &[success, failure]).unwrap();
        assert_eq!(result[0]["outcome"], "failed");
        assert_eq!(result[0]["evidence_gap"], "later_run_failed");

        // No process left: exit 1 is the asserted outcome.
        let none_left = run("none-left", 1, 1, pgrep(), "");
        let plain = evaluate_pair(&[check("passed", "none-left")], &[none_left.clone()]).unwrap();
        assert_eq!(plain[0]["outcome"], "failed");
        assert_eq!(plain[0]["evidence_gap"], "nonzero_exit");
        assert!(open_items(&plain, &[none_left.clone()])[0].contains("expected_exit_code"));
        let stated = evaluate_pair(
            &[expecting("passed", "none-left", json!(1))],
            &[none_left.clone()],
        )
        .unwrap();
        assert_eq!(stated[0]["outcome"], "passed");
        assert_eq!(stated[0]["evidence_strength"], "verified");
        assert_eq!(stated[0]["revision_binding"]["kind"], "checkout");
        assert_eq!(stated[0]["expected_exit_code"], 1);

        // A process remained (exit 0) or pgrep itself failed (exit 2): the assertion
        // did not hold and the claimed pass is kept as failed.
        for (code, gap) in [(0, "unexpected_exit"), (2, "unexpected_exit")] {
            let observed = run("observed", 1, code, pgrep(), "");
            let result = evaluate_pair(
                &[expecting("passed", "observed", json!(1))],
                &[observed.clone()],
            )
            .unwrap();
            assert_eq!(result[0]["outcome"], "failed", "{code}");
            assert_eq!(result[0]["evidence_gap"], gap);
            assert_eq!(result[0]["evidence_strength"], "verified");
            assert!(!resolved(&result[0]));
            assert!(open_items(&result, &[observed])[0].contains("unexpected_exit"));
        }
        // A later run of the same command with another status still fails the pass.
        let later = run("later", 2, 0, pgrep(), "");
        let result = evaluate_pair(
            &[expecting("passed", "none-left", json!(1))],
            &[none_left.clone(), later],
        )
        .unwrap();
        assert_eq!(result[0]["outcome"], "failed");
        assert_eq!(result[0]["evidence_gap"], "later_run_failed");

        // A signal is never the stated status.
        let mut killed = run("killed", 1, 0, pgrep(), "");
        killed.receipt["complete"] = json!(false);
        killed.receipt["exit_code"] = Value::Null;
        killed.receipt["signal"] = json!(11);
        killed.receipt["failure"] = json!("process_signalled");
        killed.receipt["settled"] = json!(true);
        let result = evaluate_pair(&[expecting("passed", "killed", json!(1))], &[killed]).unwrap();
        assert_eq!(result[0]["outcome"], "unverified");
        assert_eq!(result[0]["evidence_gap"], "call_incomplete");

        // A printing search that must find nothing asserts by its status 1.
        let search = run("search", 1, 1, json!(["grep", "-rn", "TODO", "src"]), "");
        let result = evaluate_pair(&[expecting("passed", "search", json!(1))], &[search]).unwrap();
        assert_eq!(result[0]["outcome"], "passed");
        assert_eq!(result[0]["evidence_strength"], "verified");

        // An ordinary failing test stays an open failure, and an expectation outside
        // 0..=255 is refused.
        let test = run("test", 1, 101, json!(["cargo", "test"]), "");
        let result = evaluate_pair(&[check("failed", "test")], &[test.clone()]).unwrap();
        assert_eq!(result[0]["outcome"], "failed");
        assert!(!resolved(&result[0]));
        for bad in [
            json!(-1),
            json!(256),
            json!("0"),
            json!(0.0),
            json!(true),
            Value::Null,
        ] {
            assert_eq!(
                evaluate_pair(&[expecting("passed", "test", bad)], &[test.clone()])
                    .unwrap_err()
                    .code(),
                "invalid_native_result"
            );
        }
        // A failed claim that states an expectation the receipt met is not a failure.
        let result = evaluate_pair(
            &[expecting("failed", "none-left", json!(1))],
            &[none_left.clone()],
        )
        .unwrap();
        assert_eq!(result[0]["evidence_gap"], "expected_exit");
        // An earlier failed citation of the same pgrep closes once a later exact
        // rerun is cited as a verified pass of the stated status.
        let rerun = run("rerun", 2, 1, pgrep(), "");
        let result = evaluate_pair(
            &[
                check("failed", "none-left"),
                expecting("passed", "rerun", json!(1)),
            ],
            &[none_left, rerun],
        )
        .unwrap();
        assert_eq!(result[0]["closed_by"], "rerun");
        assert_eq!(result[1]["outcome"], "passed");
    }
    /// A run killed by a signal and cited as failed is not a verified failure; the
    /// refusal says how to report a teardown that is not a check instead of giving up.
    #[test]
    fn a_signalled_run_cited_as_failed_names_the_residual_risk_route() {
        let mut killed = run(
            "teardown",
            1,
            0,
            json!(["timeout", "2700", "emulator", "-avd", "fixture"]),
            "",
        );
        killed.receipt["complete"] = json!(false);
        killed.receipt["exit_code"] = Value::Null;
        killed.receipt["signal"] = json!(11);
        killed.receipt["failure"] = json!("process_signalled");
        killed.receipt["settled"] = json!(true);
        killed.receipt["launched"] = json!(true);
        assert!(killed.ended_without_exit() && !killed.verified_failure());
        let result = evaluate_pair(&[check("failed", "teardown")], &[killed.clone()]).unwrap();
        assert_eq!(result[0]["evidence_gap"], "call_incomplete");
        let items = open_items(&result, &[killed.clone()]);
        assert_eq!(items.len(), 1);
        assert!(
            items[0].contains("signal 11") && items[0].contains("cite it as unverified"),
            "{items:?}"
        );
        // Cited as unverified with its blocker, it is a disclosed gap, not an open item.
        let mut unverified = check("unverified", "teardown");
        unverified["blocker"] = json!("The emulator crashed with signal 11 while shutting down.");
        let result = evaluate_pair(&[unverified], &[killed.clone()]).unwrap();
        assert!(open_items(&result, &[killed]).is_empty());
    }
    #[test]
    fn opaque_shell_failure_guidance_allows_blocker_without_mandatory_rerun() {
        let run = run(
            "live-recheck",
            1,
            1,
            json!(["bash", "-c", "./arbitrary-live-script.sh"]),
            "script returned a nonzero result; external state is unknown\n",
        );
        let checks = evaluate_pair(&[check("failed", "live-recheck")], &[run.clone()]).unwrap();
        let items = open_items(&checks, &[run]);
        assert_eq!(checks[0]["outcome"], "failed");
        assert_eq!(items.len(), 1);
        assert!(items[0].contains("unknown external effects"));
        assert!(items[0].contains("assignment_outcome failed"));
    }
    #[test]
    fn non_git_check_ignore_is_retained_as_environment_gap_not_repeatable_failure() {
        let run = run(
            "check-ignore",
            1,
            128,
            json!(["git", "check-ignore", "--stdin"]),
            "fatal: not a git repository (or any of the parent directories): .git\n",
        );
        assert!(run.technical_failure());
        assert!(!run.verified_failure());
        assert!(!run.presented_failure());

        let evaluated = evaluate_pair(&[check("failed", "check-ignore")], &[run.clone()]).unwrap();
        // A mandatory owner check remains a failed/unverified check in the
        // projection; the technical gap must never be downgraded to a pass or
        // silently removed from the acceptance gate.
        assert_eq!(evaluated[0]["outcome"], "failed");
        assert_eq!(evaluated[0]["claimed_outcome"], Value::Null);
        assert_eq!(evaluated[0]["evidence_strength"], "weak");
        assert_eq!(
            evaluated[0]["evidence_gap"],
            "technical_environment_failure"
        );
        let items = open_items(&evaluated, std::slice::from_ref(&run));
        assert_eq!(items.len(), 1);
        assert!(items[0].contains("do not repeat this inapplicable command"));
        assert!(items[0].contains("separate check"));

        // A different command is not allowed to erase the environment failure
        // through command_correction; it must be reported as a separate check.
        let mut original = check("failed", "check-ignore");
        original["command_correction"] =
            json!({"corrected_by":"replacement","reason":"no Git repository"});
        let replacement = check("passed", "replacement");
        assert!(matches!(
            evaluate_pair(&[original, replacement], &[run]),
            Err(error) if error.code() == "invalid_check_supersession"
        ));
    }

    #[test]
    fn other_check_ignore_failures_remain_real_failures() {
        let malformed = run(
            "check-ignore",
            1,
            128,
            json!(["git", "check-ignore", "--bad-option"]),
            "error: unknown option `--bad-option'\n",
        );
        assert!(!malformed.technical_failure());
        assert!(malformed.verified_failure());
        assert!(malformed.presented_failure());

        let not_ignored = run(
            "not-ignored",
            2,
            1,
            json!(["git", "check-ignore", "path.txt"]),
            "",
        );
        assert!(!not_ignored.technical_failure());
        assert!(not_ignored.verified_failure());
    }
    /// Owner stores (60 `open_failed_check`, 44 `failed_check_repair_required`): an
    /// identical rerun the runtime observed passing on the exact checkout makes the
    /// earlier failure flaky: closed by that observed run and marked, with no passed
    /// check created and a model-supplied marker discarded.
    /// A failed check closes against the exact passing rerun by argv, cwd and checkout
    /// regardless of the passed check's name; a later run with no recorded identity (killed,
    /// no receipt) does not block that closure, but without an exact rerun it still does.
    #[test]
    fn exact_rerun_closes_regardless_of_name_and_unrecorded_later_runs() {
        let bad = run("bad", 1, 1, json!(["cargo", "test"]), "failed");
        let good = run("good", 2, 0, json!(["cargo", "test"]), "passed");
        let mut lost = run("lost", 3, 0, json!(["cargo", "test"]), "");
        lost.receipt = json!({"tool_call_ref":"lost","complete":false});
        let mut other = check("passed", "good");
        other["name"] = json!("renamed");
        let runs = vec![bad.clone(), good.clone(), lost.clone()];
        let out = evaluate_pair(&[check("failed", "bad"), other.clone()], &runs).unwrap();
        assert_eq!(out[0]["closed_by"], "good");
        assert_eq!(out[0]["outcome"], "failed", "never turned into a pass");
        let out = evaluate_pair(&[check("failed", "bad")], &runs).unwrap();
        assert_eq!(out[0]["closed_as"], "runtime_observed_rerun");
        // Without an exact passing rerun the unknown later run keeps the failure open.
        let mut inexact = good.clone();
        inexact.receipt["revision_digest"] = json!("b".repeat(64));
        let runs = vec![bad.clone(), inexact, lost];
        assert!(!resolved(
            &evaluate_pair(&[check("failed", "bad"), other], &runs).unwrap()[0]
        ));
        // No rerun at all: the failure stays failed and open.
        assert!(!resolved(
            &evaluate_pair(&[check("failed", "bad")], &[bad]).unwrap()[0]
        ));
    }
    #[test]
    fn an_uncited_observed_passing_rerun_closes_the_failure_as_flaky() {
        let runs = vec![
            run("bad", 1, 1, json!(["cargo", "test"]), "failed"),
            run("good", 2, 0, json!(["cargo", "test"]), "passed"),
        ];
        let mut failed = check("failed", "bad");
        failed["attributed_to"] = json!("other_work");
        failed["flaky"] = json!(false);
        let out = evaluate_pair(&[failed], &runs).unwrap();
        assert_eq!(out[0]["outcome"], "failed", "never turned into a pass");
        assert_eq!(out[0]["closed_by"], "good");
        assert_eq!(out[0]["closed_as"], "runtime_observed_rerun");
        assert_eq!(out[0]["flaky"], true);
        assert!(out[0]["attributed_to"].is_null());
        assert!(resolved(&out[0]));
        assert_eq!(out.len(), 1, "no passed check is synthesized");
        // A trivial command is no verification.
        let runs = vec![
            run("bad", 1, 1, json!(["true"]), "failed"),
            run("good", 2, 0, json!(["true"]), "passed"),
        ];
        assert!(!resolved(
            &evaluate_pair(&[check("failed", "bad")], &runs).unwrap()[0]
        ));
    }
    /// Two checks chained in one inline shell run (a type check and a test run joined
    /// by `&&`) leave a passed claim unverified, and its blocker names both checks and
    /// shows the split instead of the bare `trivial_command` gap. Split runs, each
    /// cited on its own check, verify.
    #[test]
    fn a_compound_shell_receipt_names_its_checks_and_the_split() {
        let compound = run(
            "both",
            1,
            0,
            json!(["bash", "-c", "npx tsc --noEmit && npx vitest run"]),
            "passed",
        );
        let out = evaluate_pair(&[check("passed", "both")], &[compound]).unwrap();
        assert_eq!(out[0]["outcome"], "unverified");
        assert_eq!(out[0]["evidence_gap"], "trivial_command");
        let blocker = out[0]["blocker"].as_str().unwrap();
        assert!(blocker.contains("trivial_command"), "{blocker}");
        assert!(
            blocker.contains("[\"npx\",\"tsc\",\"--noEmit\"]"),
            "{blocker}"
        );
        assert!(
            blocker.contains("[\"npx\",\"vitest\",\"run\"]"),
            "{blocker}"
        );
        assert!(blocker.contains("inspect the original output"), "{blocker}");
        for script in [
            "for x in a b; do cargo test; done",
            "f() { cargo test; }; f",
            "if cargo check; then cargo test; fi",
            "cargo check | cargo test",
            "cargo check || cargo test",
            "cargo check && cargo test '$HOME'",
            "cargo check && cargo test $HOME",
            "cargo check && true",
        ] {
            let run = run("opaque", 1, 0, json!(["sh", "-c", script]), "passed");
            let out = evaluate_pair(&[check("passed", "opaque")], &[run]).unwrap();
            assert_eq!(out[0]["outcome"], "unverified", "{script}");
            let blocker = out[0]["blocker"].as_str().unwrap();
            assert!(
                blocker.contains("inspect the original output") && blocker.contains("opaque"),
                "{script}: {blocker}"
            );
            assert!(!blocker.contains("[\""), "{script}: {blocker}");
        }
        // A single trivial command keeps the bare gap text.
        let echo = run("e", 1, 0, json!(["echo", "ok"]), "passed");
        let out = evaluate_pair(&[check("passed", "e")], &[echo]).unwrap();
        assert_eq!(
            out[0]["blocker"],
            "Runtime kept this passed claim unverified: trivial_command."
        );
        // Split runs verify each check on its own receipt.
        let runs = vec![
            run("tsc", 1, 0, json!(["npx", "tsc", "--noEmit"]), "passed"),
            run("vitest", 2, 0, json!(["npx", "vitest", "run"]), "passed"),
        ];
        let out =
            evaluate_pair(&[check("passed", "tsc"), check("passed", "vitest")], &runs).unwrap();
        assert!(out
            .iter()
            .all(|c| c["outcome"] == "passed" && c["evidence_strength"] == "verified"));
    }
    #[test]
    fn inline_shell_rerun_closes_failed_history_but_never_proves_a_pass() {
        let argv = json!(["bash", "-lc", "node scripts/check.mjs > check.log"]);
        let failed = run("bad", 1, 1, argv.clone(), "failed");
        let rerun = run("good", 2, 0, argv, "passed");
        let failed_check = check("failed", "bad");
        let runs = [failed.clone(), rerun.clone()];

        let without_rerun = evaluate_pair(&[failed_check.clone()], &runs[..1]).unwrap();
        assert!(open_items(&without_rerun, &runs[..1])[0].contains("cite only the failed check"));
        let out = evaluate_pair(&[failed_check.clone()], &runs).unwrap();
        assert_eq!(out[0]["closed_by"], "good");
        assert_eq!(out[0]["outcome"], "failed");
        assert_eq!(out.len(), 1);
        let unrelated = evaluate_pair(&[check("passed", "good")], &runs).unwrap();
        assert_eq!(unrelated[0]["outcome"], "unverified");
        assert_eq!(unrelated[0]["evidence_gap"], "trivial_command");

        let cited = evaluate_pair(&[failed_check.clone(), check("passed", "good")], &runs).unwrap();
        assert!(!resolved(&cited[0]));
        assert!(open_items(&cited, &runs)[0].contains("submit only the failed check"));

        for change in [
            "cwd",
            "profile",
            "checkout",
            "stale",
            "output",
            "duplicate",
            "later",
        ] {
            let mut candidates = runs.to_vec();
            match change {
                "cwd" => candidates[1].receipt["cwd"] = json!("/elsewhere"),
                "profile" => candidates[1].receipt["profile"] = json!("guarded"),
                "checkout" => candidates[1].receipt["checkout"] = json!({"different":true}),
                "stale" => candidates[1].receipt["revision_digest"] = json!("b".repeat(64)),
                "output" => candidates[1].output_verified = false,
                "duplicate" => candidates.push(rerun.clone()),
                "later" => {
                    let mut later = failed.clone();
                    later.order = 3;
                    later.receipt["tool_call_ref"] = json!("later");
                    candidates.push(later);
                }
                _ => unreachable!(),
            }
            let out = evaluate_pair(&[failed_check.clone()], &candidates).unwrap();
            assert!(!resolved(&out[0]), "{change}");
        }
    }

    #[test]
    fn named_paths_are_project_relative_files_only() {
        let out = "FAIL src/a/b.test.tsx:12:3\n  at /usr/lib/x.js:1\n--> crates/x/src/y.rs:9:1\nnode_modules/z/q.js foo.bar ../up/f.rs";
        assert_eq!(
            named_paths(out),
            vec![
                "crates/x/src/y.rs".to_owned(),
                "src/a/b.test.tsx".to_owned()
            ]
        );
    }
    /// A verified failed run whose output names only files other work wrote, none in
    /// the assignment's own set, is attributed to that work; any file of its own, a
    /// file nobody else wrote, or an unknown work set leaves the check open.
    #[test]
    fn a_failure_in_files_only_other_work_wrote_is_attributed_not_a_blocker() {
        let (root, store) = store();
        let runs = vec![run(
            "bad",
            1,
            1,
            json!(["npm", "test"]),
            "FAIL ui/demand-reads.test.tsx:3:1",
        )];
        let attribute = |db: &Connection, runs: &[Run]| {
            let mut out = evaluate_pair(&[check("failed", "bad")], runs).unwrap();
            attribute_foreign(db, "t", "a", &mut out, runs).unwrap();
            out
        };
        store
            .write(|db| {
                for (channel, assignment) in [("own", "a"), ("sibling", "b")] {
                    db.execute("INSERT INTO trusted_channels(channel_id,secret_hash,task_id,principal_thread_id,role,assignment_id,attempt_id,owner_epoch,issued_at)
                        VALUES (?,'fixture','t','thread','worker',?,'x',1,'now')", (channel, assignment))?;
                }
                let write = |channel: &str, path: &str| {
                    super::super::event_tx(db, "t", "NATIVE_PROJECT_WRITTEN", json!({"channel_id":channel,"path":path,"sha256":"0"}))
                };
                super::super::event_tx(db, "t", "NATIVE_COMMAND_STARTED", json!({"ref":"bad"}))?;
                // No recorded work set: nothing is established.
                assert!(attribute(db, &runs)[0]["attributed_to"].is_null());
                let scope = vec!["packages/mine/**".to_owned()];
                let set = work_set_tx(db, "t", Some("a"), &scope)?.unwrap();
                record_work_set_tx(db, "t", "bad", "a", &set, &"d".repeat(64), &"d".repeat(64))?;
                // A named file nobody wrote is not foreign work.
                assert!(attribute(db, &runs)[0]["attributed_to"].is_null());
                write("sibling", "ui/demand-reads.test.tsx")?;
                let out = attribute(db, &runs);
                assert_eq!(out[0]["attributed_to"], "other_work");
                assert_eq!(out[0]["outcome"], "failed", "still a failed run, never a pass");
                assert_eq!(out[0]["foreign_failure"]["written_by_others"][0]["assignment"], "b");
                assert!(resolved(&out[0]));
                // The same file also written by this assignment is its own failure.
                write("own", "ui/demand-reads.test.tsx")?;
                assert!(attribute(db, &runs)[0]["attributed_to"].is_null());
                Ok(())
            })
            .unwrap();
        drop(store);
        std::fs::remove_dir_all(root).unwrap();
    }
    fn store() -> (std::path::PathBuf, crate::Store) {
        let root = std::env::temp_dir().join(format!("work-set-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&root).unwrap();
        let store = crate::Store::open(
            crate::ProjectKey::new(&root, crate::StoreChannel::Dev).unwrap(),
            crate::OpenMode::Initialize,
        )
        .unwrap();
        crate::lifecycle::TaskMachine::new(&store)
            .create("t", "work set", "owner")
            .unwrap();
        (root, store)
    }
    #[test]
    fn work_sets_are_scope_and_own_writes_and_bind_only_a_stable_record() {
        let (root, store) = store();
        store
            .write(|db| {
                for (channel, assignment) in [("own", "a"), ("sibling", "b")] {
                    db.execute("INSERT INTO trusted_channels(channel_id,secret_hash,task_id,principal_thread_id,role,assignment_id,attempt_id,owner_epoch,issued_at)
                        VALUES (?,'fixture','t','thread','worker',?,'x',1,'now')", (channel, assignment))?;
                }
                let write = |channel: &str, path: &str| {
                    super::super::event_tx(db, "t", "NATIVE_PROJECT_WRITTEN", json!({"channel_id":channel,"path":path,"sha256":"0"}))
                };
                write("own", "docs/notes.md")?;
                write("sibling", "crates/other.rs")?;
                let scope = vec!["packages/ui/**".to_owned(), "./packages/domain".to_owned()];
                assert_eq!(
                    work_set_tx(db, "t", Some("a"), &scope)?,
                    Some(vec!["docs/notes.md".into(), "packages/domain".into(), "packages/ui/**".into()])
                );
                // The whole project, or no assignment, leaves no narrower set.
                for whole in [".", "**", "*.md", "/abs", "../up"] {
                    assert_eq!(work_set_tx(db, "t", Some("a"), &[whole.to_owned()])?, None, "{whole}");
                }
                assert_eq!(work_set_tx(db, "t", None, &scope)?, None);
                let set = work_set_tx(db, "t", Some("a"), &scope)?.unwrap();
                let started = super::super::event_tx(db, "t", "NATIVE_COMMAND_STARTED", json!({"ref":"r1"}))?;
                super::super::event_tx(db, "t", "NATIVE_COMMAND_STARTED", json!({"ref":"r2"}))?;
                record_work_set_tx(db, "t", "r1", "a", &set, &"d".repeat(64), &"d".repeat(64))?;
                record_work_set_tx(db, "t", "r2", "a", &set, &"d".repeat(64), &"e".repeat(64))?;
                // A record is written once; an unknown command has none.
                record_work_set_tx(db, "t", "r1", "a", &set, &"f".repeat(64), &"f".repeat(64))?;
                record_work_set_tx(db, "t", "unknown", "a", &set, &"d".repeat(64), &"d".repeat(64))?;
                let stable = work_set_record(db, "t", "r1")?.expect("stable record");
                assert_eq!(stable["end_digest"], "d".repeat(64));
                assert_eq!(stable["started_event"], started);
                assert!(work_set_record(db, "t", "r2")?.is_none(), "changed during the run");
                assert!(work_set_record(db, "t", "unknown")?.is_none());
                // A sibling's write elsewhere does not count; this assignment's does.
                assert!(!wrote_outside_after(db, "t", "a", started, &set)?);
                write("own", "packages/ui/src/a.ts")?;
                assert!(!wrote_outside_after(db, "t", "a", started, &set)?);
                write("own", "crates/late.rs")?;
                assert!(wrote_outside_after(db, "t", "a", started, &set)?);
                // Completion re-establishes only the recorded binding of that record.
                let binding = work_set_binding(&stable);
                let mut runs = vec![run("r1", 1, 0, json!(["npm", "test"]), "")];
                let mut recorded = check("passed", "r1");
                recorded["evidence_strength"] = json!("verified");
                recorded["revision_binding"] = json!({"kind":"work_set","work_set":["**"],"digest":"d".repeat(64)});
                accept_recorded_bindings(db, "t", &[recorded.clone()], &mut runs)?;
                assert!(runs[0].work_set.is_none(), "a forged binding");
                recorded["revision_binding"] = binding.clone();
                accept_recorded_bindings(db, "t", &[recorded], &mut runs)?;
                assert_eq!(runs[0].work_set, Some(binding));
                Ok(())
            })
            .unwrap();
        drop(store);
        std::fs::remove_dir_all(root).unwrap();
    }
}

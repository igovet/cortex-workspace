//! Inline native worker publication. Runs only on the owned StoreExecutor lane;
//! no SQLite transaction spans filesystem publication. A durable payload binding
//! precedes publication; the final event, node result and receipt commit together.
use cortex_core::{
    channels::{self, Credential, Identity},
    lifecycle::{
        self,
        completion::{self, EvidenceSnapshot},
        waits,
    },
    store::documents::{Publication, Published, Publisher},
    CoreError, CoreResult, Store,
};
use serde_json::{json, Value};

mod review_carry;

fn text<'a>(v: &'a Value, field: &str) -> CoreResult<&'a str> {
    v[field]
        .as_str()
        .ok_or(CoreError::Refused("invalid_native_result"))
}
/// Project only data retained in a failed result, in both owner worker readers.
pub(super) fn add_failed_result_fields(result: &mut Value, recorded: &Value) {
    if recorded["assignment_outcome"] != "failed" {
        return;
    }
    result["outcome"] = json!("failed");
    if recorded["objective_status"] == "partial" {
        result["objectiveStatus"] = json!("partial");
        let remaining: Vec<_> = recorded["remaining"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .filter(|text| !text.trim().is_empty())
            .take(16)
            .map(|text| text.chars().take(500).collect::<String>())
            .collect();
        if !remaining.is_empty() {
            result["remaining"] = json!(remaining);
        }
    }
    if let Some(detail) = recorded["blocker"]["detail"]
        .as_str()
        .filter(|text| !text.trim().is_empty())
    {
        result["blockerDetail"] = json!(detail.chars().take(1000).collect::<String>());
    }
}
#[cfg(test)]
fn validate_result(
    store: &Store,
    c: &Credential,
    i: &Identity,
    args: &Value,
    evidence: &EvidenceSnapshot,
) -> CoreResult<Vec<Value>> {
    let mut evidence = copy_evidence(evidence);
    validate_result_with(
        store,
        c,
        i,
        args,
        &mut evidence,
        Some(&Relief::default()),
        false,
    )
}
/// What the runtime relaxes for a submission after the same correctable refusal
/// repeated [`SAME_REFUSAL_LIMIT`] times in one attempt (see [`relieve`]): it never
/// turns a failed or unverified check into a pass, only records what stays open.
#[derive(Default)]
struct Relief {
    /// Unread required predecessor reports are disclosed as an `unverified` limit
    /// instead of refused.
    disclose_predecessors: bool,
    /// Digest of the verified execution gaps named on both refusals.
    execution_gaps: Option<String>,
    /// Runtime limits (`outcome: unverified`, `source: runtime`) recorded with the result.
    limits: Vec<Value>,
    /// Permit one bounded runtime fallback while retaining the original review
    /// findings verbatim.
    allow_review_findings_scope: bool,
}
fn validate_result_with(
    store: &Store,
    c: &Credential,
    i: &Identity,
    args: &Value,
    evidence: &mut EvidenceSnapshot,
    submission: Option<&Relief>,
    unstable_review: bool,
) -> CoreResult<Vec<Value>> {
    // A preview reads earlier submissions but cannot create evidence for a later one.
    let preview = Relief::default();
    let relief = submission.unwrap_or(&preview);
    if i.role != "worker" || !matches!(i.stage.as_deref(), Some("execution" | "review")) {
        return Err(CoreError::Refused("worker_required"));
    }
    let report = text(args, "report")?;
    if report.trim().is_empty() {
        return Err(CoreError::Refused("native_inline_report_required"));
    }
    if report.contains("Cortex draft ID:") {
        return Err(CoreError::Refused("inline_report_contains_draft_marker"));
    }
    // Only a report template's own guidance comment is left-over guidance; any other
    // HTML comment (quoted markup under review, for example) is ordinary content.
    if cortex_core::assignment_brief::guidance_remaining(report) {
        return Err(CoreError::Refused("draft_guidance_remaining"));
    }
    if text(args, "summary")?.trim().is_empty() {
        return Err(CoreError::Refused("native_summary_required"));
    }
    let title = title(args)?;
    if title.trim().is_empty() || title.chars().count() > 200 {
        return Err(CoreError::Refused("invalid_publication"));
    }
    // This marker is runtime-owned metadata. A model cannot claim that its
    // own submission reached the conservative fallback path.
    if args
        .get("review_scope_fallback")
        .is_some_and(|value| !value.is_null())
    {
        return Err(CoreError::Refused("invalid_arguments"));
    }
    if unstable_review {
        // The runtime has already matched a blocker-only handoff to an exact
        // unstable review. Its report makes no file coverage or check claims.
        return Ok(Vec::new());
    }
    // Keep malformed review routing local to the reviewer. The finding is
    // refused before any report publication, so the same authenticated review
    // session can correct its node or file references without a new review
    // assignment. Cross-cutting findings are allowed to span node scopes, but
    // still require a valid plan node and safe relative paths.
    if i.stage.as_deref() == Some("review")
        && args["verdict"].as_str().is_some_and(|verdict| {
            ["REQUEST_CHANGES", "BLOCK", "INCOMPLETE"]
                .iter()
                .any(|allowed| verdict.eq_ignore_ascii_case(allowed))
        })
    {
        let assignment = i
            .assignment
            .as_deref()
            .ok_or(CoreError::Refused("worker_required"))?;
        let findings = args["findings"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default();
        let request_changes = args["verdict"]
            .as_str()
            .is_some_and(|v| v.eq_ignore_ascii_case("REQUEST_CHANGES"));
        let errors = store.read(|db| {
            cortex_core::lifecycle::review::finding_scope_errors(
                db,
                &i.task,
                assignment,
                findings,
                request_changes,
            )
        })?;
        if errors.sprint_findings_required {
            return Err(CoreError::Refused("sprint_review_findings_required"));
        }
        if !errors.references.is_empty() {
            refusal_details(
                &c.channel_id,
                "review_findings_reference",
                errors.references,
            );
            return Err(CoreError::Refused("review_findings_reference"));
        }
        if !relief.allow_review_findings_scope && !errors.files.is_empty() {
            // Keep the refused repair findings with the refusal record so the correction
            // retry cannot silently drop one of them (see `review_carry`).
            if submission.is_some() {
                review_carry::stash(&c.channel_id, findings);
            }
            refusal_details(&c.channel_id, "review_findings_scope", errors.files);
            return Err(CoreError::Refused("review_findings_scope"));
        }
    }
    use cortex_core::lifecycle::worker_checks;
    let submitted = args["checks"]
        .as_array()
        .ok_or(CoreError::Refused("invalid_native_result"))?;
    let (mut runs, mut rejected) =
        store.read(|db| worker_checks::load_runs_with_checkout_gaps(db, &i.task, &c.channel_id))?;
    let logical = store.key().checkout_root();
    if store.read(|db| Ok(crate::native_project::identity_root(db, i)? != logical))? {
        let checkout = crate::native_project::checkout_binding(store, i)?
            .ok_or(CoreError::Refused("worktree_binding_invalid"))?;
        runs.retain(|run| {
            let matches = run.receipt.get("checkout") == Some(&checkout)
                && run.receipt["cwd"]
                    .as_str()
                    .map(std::path::Path::new)
                    .is_some_and(|cwd| {
                        checkout["root"]
                            .as_str()
                            .is_some_and(|root| cwd.starts_with(root))
                            && !cwd
                                .components()
                                .any(|part| part == std::path::Component::ParentDir)
                    });
            if !matches {
                if let Some(reference) = run.receipt["tool_call_ref"].as_str() {
                    *rejected.entry(reference.to_owned()).or_default() += 1;
                }
            }
            matches
        });
    }
    // A failed run that an earlier submission of this attempt cited and this one omits is
    // carried over by the runtime as a failed check (closed by an exact passing rerun when
    // one exists); it never refuses the submission.
    let presented: Vec<(String, Option<String>)> = store.read(|db| {
        Ok(db
            .prepare(
                "SELECT json_extract(payload_json,'$.ref'),json_extract(payload_json,'$.name')
         FROM runtime_events WHERE task_id=? AND type='CHECK_FAILURE_PRESENTED'
         AND json_extract(payload_json,'$.attempt')=? ORDER BY id",
            )?
            .query_map((&i.task, &i.attempt), |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<Result<Vec<_>, _>>()?)
    })?;
    let mut all: Vec<Value> = submitted.to_vec();
    let first_carried = all.len();
    for (r, name) in &presented {
        let Some(run) = runs.iter().find(|run| run.receipt["tool_call_ref"] == *r) else {
            continue;
        };
        // A receipt that is not a verified failure (for example a run killed by a
        // signal) may also be cited again as unverified or not_run with its blocker.
        let cited = submitted.iter().any(|c| {
            c["tool_call_ref"] == *r
                && (matches!(c["outcome"].as_str(), Some("passed" | "failed"))
                    || (!run.verified_failure()
                        && matches!(c["outcome"].as_str(), Some("unverified" | "not_run"))))
        });
        if cited
            || all[first_carried..]
                .iter()
                .any(|c| c["tool_call_ref"] == *r)
        {
            continue;
        }
        let program = run.receipt["argv"][0].as_str().unwrap_or("command");
        let program: String = program
            .rsplit('/')
            .next()
            .unwrap_or(program)
            .chars()
            .take(40)
            .collect();
        let name = name
            .clone()
            .unwrap_or_else(|| format!("{program} (carried from an earlier submission)"));
        all.push(json!({"name": name,
            "outcome": "failed", "tool_call_ref": r}));
    }
    let relevant = worker_checks::relevant_references(&all, &runs);
    for run in &mut runs {
        if !run.receipt["tool_call_ref"]
            .as_str()
            .is_some_and(|r| relevant.contains(r))
        {
            continue;
        }
        if let Some(id) = run.receipt["large_output_id"].as_str() {
            let output = crate::native_commands::verify_output(store, i, c, id);
            if let Ok(output) = output {
                let v = &output["structuredContent"];
                run.output_verified = v["integrity_verified"] == true
                    && v["truncated"] == false
                    && v["byte_count"] == run.receipt["byte_count"]
                    && v["exit_status"]["exit_code"] == run.receipt["exit_code"]
                    && v["failure"] == run.receipt["failure"];
                if run.output_verified {
                    if let Some(digest) = v["source_ref"].as_str() {
                        evidence.artifacts.insert(id.to_owned(), digest.to_owned());
                        run.bind_output_body(digest);
                    }
                }
            }
        }
    }
    // A cited pass or an eligible closure-only rerun may instead bind to its own
    // work set: compare it with the stable observations retained across the run.
    let inline_reruns = worker_checks::inline_rerun_references(&all, &runs);
    let partial_checkout = evidence.incomplete || evidence.cap_reached || evidence.metadata_only;
    let checkout_digest = if partial_checkout {
        None
    } else {
        evidence.project_digest.as_deref()
    };
    let mut digests = std::collections::BTreeMap::new();
    for run in &mut runs {
        let reference = run.receipt["tool_call_ref"].as_str().unwrap_or("");
        let cited = submitted
            .iter()
            .any(|c| c["outcome"] == "passed" && c["tool_call_ref"] == reference);
        let exact = run.receipt["revision_digest"]
            .as_str()
            .is_some_and(|d| d.len() == 64 && Some(d) == checkout_digest);
        if !(cited || inline_reruns.contains(reference)) || exact || reference.is_empty() {
            continue;
        }
        if let Some(assignment) = i.assignment.as_deref() {
            run.work_set = crate::native_work_set::binding_at_submission(
                store,
                &i.task,
                assignment,
                reference,
                &mut digests,
            )?
            .filter(|binding| {
                binding.get("checkout") == run.receipt.get("checkout")
                    && (binding.get("checkout").is_none() || binding["cwd"] == run.receipt["cwd"])
            });
            // Diagnostics only: a retained observation that no longer binds is stale,
            // not missing. It never verifies the check.
            if run.work_set.is_none() {
                if let Some(observation) =
                    store.read(|db| worker_checks::work_set_observation(db, &i.task, reference))?
                {
                    run.receipt["work_set_observation"] = observation;
                }
            }
        }
    }
    // Retain only this attempt's observed failures/pending receipts, including
    // citations whose explicit correction will subsequently be refused.
    let presented_now: Vec<_> = submitted
        .iter()
        .filter(|c| matches!(c["outcome"].as_str(), Some("passed" | "failed")))
        .filter_map(|c| {
            Some((
                c["tool_call_ref"].as_str()?,
                c["name"].as_str().unwrap_or("check"),
            ))
        })
        .filter(|(reference, _)| {
            let matched: Vec<_> = runs
                .iter()
                .filter(|r| r.receipt["tool_call_ref"] == *reference)
                .collect();
            matched.len() == 1 && matched[0].presented_failure()
        })
        .collect();
    if submission.is_some() && !presented_now.is_empty() {
        store.write(|db| {
            channels::authenticate(db, &c.channel_id, c.secret(), true)?;
            for (reference, name) in &presented_now {
                let exists: bool = db.query_row(
                    "SELECT EXISTS(SELECT 1 FROM runtime_events WHERE task_id=? AND type='CHECK_FAILURE_PRESENTED'
                     AND json_extract(payload_json,'$.attempt')=? AND json_extract(payload_json,'$.ref')=?)",
                    (&i.task, &i.attempt, reference), |r| r.get(0),
                )?;
                if !exists {
                    lifecycle::event_tx(db, &i.task, "CHECK_FAILURE_PRESENTED",
                        json!({"attempt":i.attempt,"ref":reference,"name":check_text(name, 200)}))?;
                }
            }
            Ok(())
        })?;
    }
    // Complete diagnostic observations stay in the command history. A
    // diagnostic citation never becomes a verified pass or an open check.
    let diagnostics: std::collections::BTreeSet<_> = runs
        .iter()
        .filter(|run| run.diagnostic_result())
        .filter_map(|run| run.receipt["tool_call_ref"].as_str())
        .filter(|reference| {
            runs.iter()
                .filter(|run| run.receipt["tool_call_ref"] == *reference)
                .take(2)
                .count()
                == 1
        })
        .collect();
    let mut index = 0;
    all.retain_mut(|c| {
        let carried = index >= first_carried;
        index += 1;
        // A pass that states the nonzero exit it asserts (`expected_exit_code`, for
        // example a search that must find nothing) is a check, not a diagnostic.
        if matches!(c["outcome"].as_str(), Some("passed" | "failed"))
            && !(c["outcome"] == "passed" && worker_checks::expected_exit(c) != 0)
            && c["tool_call_ref"].as_str().is_some_and(|r| diagnostics.contains(r)) {
            return false;
        }
        if carried && !runs.iter().any(|run| run.receipt["tool_call_ref"] == c["tool_call_ref"] && run.verified_failure()) {
            c["outcome"] = json!("unverified");
            c["blocker"] = json!("The earlier submission cited this check without a retained, verified failing receipt.");
        }
        true
    });
    let checked_failure = args["assignment_outcome"] == "failed"
        && lifecycle::review::valid_blocker(&args["blocker"]["kind"])
        && args["blocker"]["detail"]
            .as_str()
            .is_some_and(|detail| !detail.trim().is_empty());
    let mut checks = match worker_checks::evaluate_with_review(
        &all,
        &runs,
        checkout_digest,
        i.stage.as_deref() == Some("review"),
    ) {
        Ok(checks) => checks,
        Err(error)
            if matches!(
                error.code(),
                "invalid_check_retraction"
                    | "invalid_check_supersession"
                    | "invalid_replacement_proposal"
            ) =>
        {
            // Assess the original observations without the requested correction.
            // A failure report can retain these facts without granting that correction.
            for check in &mut all {
                if let Some(fields) = check.as_object_mut() {
                    fields.remove("invocation_error");
                    fields.remove("command_correction");
                    fields.remove("replacement_proposal");
                }
            }
            let checks = worker_checks::evaluate_with_review(
                &all,
                &runs,
                checkout_digest,
                i.stage.as_deref() == Some("review"),
            )?;
            if !checked_failure || error.code() == "invalid_replacement_proposal" {
                refusal_details(
                    &c.channel_id,
                    error.code(),
                    unresolved_check_items(&checks, &runs),
                );
                return Err(error);
            }
            checks
        }
        Err(error) => return Err(error),
    };
    // Report why a same-attempt receipt disappeared without admitting its result.
    for check in &mut checks {
        if check["evidence_gap"] != "tool_call_ref_unknown" {
            continue;
        }
        let Some(count) = check["tool_call_ref"]
            .as_str()
            .and_then(|r| rejected.get(r))
        else {
            continue;
        };
        let (gap, reason) = if *count == 1 {
            ("checkout_mismatch", CHECKOUT_MISMATCH)
        } else {
            ("ambiguous_ref", "Several receipts have that reference.")
        };
        check["evidence_gap"] = json!(gap);
        if check["claimed_outcome"] == "passed" && check["outcome"] == "unverified" {
            check["blocker"] = json!(format!(
                "Runtime kept this passed claim unverified: {gap}. {reason}"
            ));
        }
    }
    // Partial or failed whole-checkout observation cannot certify any check.
    // Each claimed pass must instead have independently verified scope evidence.
    if partial_checkout && !checked_failure {
        let claimed = submitted
            .iter()
            .filter(|check| check["outcome"] == "passed")
            .count();
        let verified = checks
            .iter()
            .filter(|check| {
                check["outcome"] == "passed"
                    && check["evidence_strength"] == "verified"
                    && check["revision_binding"]["kind"] == "work_set"
            })
            .count();
        if claimed != verified {
            refusal_details(
                &c.channel_id,
                "project_revision_unavailable",
                unresolved_check_items(&checks, &runs),
            );
            return Err(CoreError::Refused("project_revision_unavailable"));
        }
    }
    if let Some(assignment) = i.assignment.as_deref() {
        store.read(|db| {
            worker_checks::attribute_foreign(db, &i.task, assignment, &mut checks, &runs)
        })?;
    }
    // An earlier attempt's receipt is named as such, with its eligibility rule,
    // instead of reading as an unknown reference.
    store.read(|db| {
        worker_checks::classify_earlier_attempt_refs(db, &i.task, &c.channel_id, &mut checks)
    })?;
    validate_replacement_proposals(
        &checks,
        submitted,
        &runs,
        checkout_digest,
        evidence,
        &c.channel_id,
    )?;
    // A reviewer that does not approve (REQUEST_CHANGES, BLOCK or INCOMPLETE) may cite
    // an open failed check as evidence for its verdict; only APPROVE cannot.
    let review_requests_changes = i.stage.as_deref() == Some("review")
        && args["verdict"].as_str().is_some_and(|v| {
            ["REQUEST_CHANGES", "BLOCK", "INCOMPLETE"]
                .iter()
                .any(|x| v.eq_ignore_ascii_case(x))
        });
    for check in &checks {
        let replacement_pending = check["replacement_review"]["status"] == "pending";
        if check["outcome"] == "failed"
            && !worker_checks::resolved(check)
            && !replacement_pending
            && args["assignment_outcome"] != "failed"
            && !review_requests_changes
        {
            refusal_details(
                &c.channel_id,
                "open_failed_check",
                unresolved_check_items(&checks, &runs),
            );
            return Err(CoreError::Refused("open_failed_check"));
        }
        if matches!(check["outcome"].as_str(), Some("not_run" | "unverified"))
            && check["blocker"]
                .as_str()
                .is_none_or(|s| s.trim().is_empty())
        {
            refusal_details(
                &c.channel_id,
                "check_blocker_required",
                unresolved_check_items(&checks, &runs),
            );
            return Err(CoreError::Refused("check_blocker_required"));
        }
    }
    // A worker finishes its own assignment. A part it can still do, or a failure
    // without a named dead end, is refused with exactly what is outstanding; the
    // channel stays open and the same session continues.
    if let Some((code, missing)) = outstanding_with(store, c, i, args, relief)? {
        if matches!(
            code,
            "assignment_blocker_required" | "objective_partial_blocker_required"
        ) {
            let mut details = unresolved_check_items(&checks, &runs);
            details.extend(missing);
            refusal_details(&c.channel_id, code, details);
        }
        return Err(CoreError::Refused(code));
    }
    Ok(checks)
}

/// A worker may carry a verified corrected receipt only as a proposal. It is
/// admitted to the result so the mandatory independent review can decide the
/// criterion; it never changes the failed check's outcome here.
fn validate_replacement_proposals(
    checks: &[Value],
    submitted: &[Value],
    runs: &[lifecycle::worker_checks::Run],
    checkout_digest: Option<&str>,
    evidence: &EvidenceSnapshot,
    channel: &str,
) -> CoreResult<()> {
    for check in checks {
        let Some(proposal) = check.get("replacement_proposal") else {
            continue;
        };
        let valid_text = |field: &str| {
            proposal[field]
                .as_str()
                .is_some_and(|value| !value.trim().is_empty())
        };
        if check["outcome"] != "failed"
            || check["evidence_strength"] != "verified"
            || !valid_text("criterion")
            || !valid_text("corrected_by")
            || !valid_text("reason")
        {
            return Err(CoreError::Refused("invalid_replacement_proposal"));
        }
        let corrected_by = proposal["corrected_by"].as_str().unwrap();
        let targets: Vec<_> = checks
            .iter()
            .filter(|candidate| {
                candidate["tool_call_ref"] == corrected_by
                    && candidate["outcome"] == "passed"
                    && candidate["evidence_strength"] == "verified"
                    && candidate["revision_binding"]["kind"] == "checkout"
                    && checkout_digest.is_some_and(|digest| candidate["revision_digest"] == digest)
            })
            .collect();
        let Some(target) = targets.first() else {
            if let Some(index) = submitted.iter().position(|item| {
                item["tool_call_ref"] == check["tool_call_ref"]
                    && item.get("replacement_proposal").is_some()
            }) {
                if checks.iter().any(|candidate| {
                    candidate["tool_call_ref"] == corrected_by
                        && candidate["outcome"] == "passed"
                        && candidate["evidence_strength"] == "verified"
                        && candidate["revision_binding"]["kind"] == "work_set"
                }) {
                    let code = "replacement_checkout_binding_required";
                    refusal_details(
                        channel,
                        code,
                        vec![format!("checks[{index}].replacement_proposal.corrected_by")],
                    );
                    return Err(CoreError::Refused(code));
                }
            }
            return Err(CoreError::Refused("invalid_replacement_proposal"));
        };
        if targets.len() != 1 || target["tool_call_ref"] == check["tool_call_ref"] {
            return Err(CoreError::Refused("invalid_replacement_proposal"));
        }
        let Some(run) = runs
            .iter()
            .find(|run| run.receipt["tool_call_ref"] == corrected_by)
        else {
            return Err(CoreError::Refused("invalid_replacement_proposal"));
        };
        if run.receipt["complete"] != true
            || run.receipt["exit_code"] != 0
            || !run.receipt["failure"].is_null()
        {
            return Err(CoreError::Refused("invalid_replacement_proposal"));
        }
        let output_id = run.receipt["large_output_id"]
            .as_str()
            .ok_or(CoreError::Refused("invalid_replacement_proposal"))?;
        if !evidence.artifacts.contains_key(output_id) {
            return Err(CoreError::Refused("invalid_replacement_proposal"));
        }
        if check["replacement_review"]["status"] != "pending"
            || check["replacement_review"]["criterion"] != proposal["criterion"]
            || check["replacement_review"]["corrected_receipt"] != corrected_by
        {
            return Err(CoreError::Refused("invalid_replacement_proposal"));
        }
    }
    Ok(())
}

/// A reviewer's report is not complete merely because its result mentions it.
/// Required predecessor reports bind to the review's current assignment and
/// attempt. The runtime verifies the exact immutable edition and credits only
/// a linked chain from its beginning. Review results may disclose a valid
/// blocker for an unreadable predecessor.
pub(super) fn predecessor_reading(
    store: &Store,
    c: &Credential,
    i: &Identity,
    args: &Value,
) -> CoreResult<(Vec<Value>, Vec<Value>)> {
    let Some(assignment) = i.assignment.as_deref() else {
        return Ok((Vec::new(), Vec::new()));
    };
    let blocked = lifecycle::review::blocked_items(args);
    let publisher = Publisher::new(store);
    store.read(|db| {
        let reports = cortex_core::assignment_brief::review_reports_for_assignment(
            db, &i.task, assignment,
        )?;
        let mut unreadable: Vec<Value> = reports["unavailable"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|r| r["report_id"].as_str())
            .filter(|id| !blocked.contains(*id))
            .map(|id| json!({"report_id":id,"reason":"unavailable"}))
            .collect();
        let mut unread = Vec::new();
        for report in reports["required"].as_array().into_iter().flatten() {
            let Some(id) = report["report_id"].as_str() else {
                continue;
            };
            if blocked.contains(id) {
                continue;
            }
            let sha = report["sha256"].as_str().unwrap_or_default();
            match publisher.verify_immutable_report_on(db, &i.task, id, sha) {
                Ok(total) => {
                    let coverage = cortex_core::required_reports::read_coverage(
                        db, &i.task, assignment, &c.channel_id, &i.attempt, report, Some(total as u64),
                    )?;
                    if !coverage.complete {
                        unread.push(json!({
                            "report_id":id,"sha256":sha,"next_cursor":coverage.next_cursor,
                            "start_character":coverage.missing.first().map_or(0, |range| range.start),
                            "total_characters":total,
                        }));
                    }
                }
                Err(error) if error.code() == "busy" => unread.push(json!({"report_id":id,"reason":"busy"})),
                Err(error) => unreadable.push(json!({"report_id":id,"reason":error.code()})),
            }
        }
        Ok((unread, unreadable))
    })
}
/// What this submission leaves undone that the worker can still do: the refusal
/// code with the exact outstanding items, checked before anything is published.
/// The same rule binds the recorded result (`completion::outstanding_tx`).
pub(super) fn outstanding(
    store: &Store,
    c: &Credential,
    i: &Identity,
    args: &Value,
) -> CoreResult<Option<(&'static str, Vec<String>)>> {
    outstanding_with(store, c, i, args, &Relief::default())
}

fn outstanding_with(
    store: &Store,
    c: &Credential,
    i: &Identity,
    args: &Value,
    relief: &Relief,
) -> CoreResult<Option<(&'static str, Vec<String>)>> {
    // Without an assignment binding nothing can be recorded anyway; the failure
    // blocker rule still applies to the arguments alone.
    let assignment = i.assignment.as_deref().unwrap_or("");
    let stage = i.stage.as_deref().unwrap_or("execution");
    if stage == "execution" {
        let missing = store.read(|db| required_reports_unread(store, db, c, i, relief))?;
        if !missing.is_empty() {
            return Ok(Some(("required_reports_unread", missing)));
        }
    }
    if let Some(found) =
        store.read(|db| completion::outstanding_tx(db, &i.task, assignment, stage, args))?
    {
        return Ok(Some(found));
    }
    // A missing capability needs an observed failure of this attempt; without one the
    // worker keeps its session and continues (bounded, `capability_claim`).
    if stage == "execution" && !assignment.is_empty() {
        let refused = tool_refused(&c.channel_id);
        if store.read(|db| {
            lifecycle::capability_claim::refuse_tx(
                db, &i.task, &i.attempt, assignment, args, refused,
            )
        })? {
            return Ok(Some((
                lifecycle::capability_claim::UNOBSERVED_CODE,
                Vec::new(),
            )));
        }
    }
    if stage == "review" {
        let (unread, _) = predecessor_reading(store, c, i, args)?;
        if !unread.is_empty() && !relief.disclose_predecessors {
            let ids = unread
                .iter()
                .filter_map(|item| item["report_id"].as_str().map(str::to_owned))
                .collect();
            return Ok(Some(("review_predecessor_reports_required", ids)));
        }
    }
    Ok(None)
}

fn required_reports_unread(
    store: &Store,
    db: &rusqlite::Connection,
    c: &Credential,
    i: &Identity,
    relief: &Relief,
) -> CoreResult<Vec<String>> {
    let gaps = required_report_preflight(store, db, &c.channel_id, i)?;
    if relief.execution_gaps.is_some() && relief.execution_gaps == coverage_digest(&gaps)? {
        return Ok(Vec::new());
    }
    Ok(gaps
        .into_iter()
        .filter_map(|item| item["detail"].as_str().map(str::to_owned))
        .collect())
}

// Only complete, comparable coverage observations qualify. Verification failures,
// invalid sections and truncated lists never grant a disclosure.
fn coverage_digest(gaps: &[Value]) -> CoreResult<Option<String>> {
    if gaps.is_empty()
        || gaps.len() > 32
        || gaps
            .iter()
            .any(|g| g.get("reason").is_some() || g["more_ranges"] != 0)
    {
        return Ok(None);
    }
    Ok(Some(crate::native_project::digest(&serde_json::to_vec(
        gaps,
    )?)))
}

pub(super) fn required_report_preflight(
    store: &Store,
    db: &rusqlite::Connection,
    channel: &str,
    i: &Identity,
) -> CoreResult<Vec<Value>> {
    let Some(assignment) = i.assignment.as_deref() else {
        return Ok(Vec::new());
    };
    let required = cortex_core::required_reports::for_assignment(db, &i.task, assignment)?;
    let publisher = Publisher::new(store);
    let mut missing = Vec::new();
    for report in required {
        let (id, sha) = (report["report_id"].as_str(), report["sha256"].as_str());
        let verified = match (id, sha) {
            (Some(id), Some(sha)) if report["available"] == true => {
                publisher.verify_immutable_report_on(db, &i.task, id, sha)
            }
            _ => Err(CoreError::Refused("required_report_unavailable")),
        };
        let name = id
            .or_else(|| report["from_node"].as_str())
            .unwrap_or("report");
        match verified {
            Ok(total) => {
                let coverage = cortex_core::required_reports::read_coverage(
                    db,
                    &i.task,
                    assignment,
                    channel,
                    &i.attempt,
                    &report,
                    Some(total as u64),
                )?;
                if !coverage.complete {
                    let invalid_section = report["section"]["end"]
                        .as_u64()
                        .is_some_and(|end| end > total as u64);
                    let detail = if invalid_section {
                        format!("required section extends beyond report length {total}")
                    } else if report.get("section").is_none() && !coverage.digest {
                        let start = coverage.missing.first().map_or(0, |range| range.start);
                        format!("whole report: cursor continuation required from character {start}; resume with next_cursor from the last linked page, or restart at character 0 and follow each next_cursor")
                    } else if coverage.missing.is_empty() {
                        "no complete section coverage".to_owned()
                    } else {
                        let ranges = coverage
                            .missing
                            .iter()
                            .take(8)
                            .map(|range| format!("{}..{}", range.start, range.end))
                            .collect::<Vec<_>>()
                            .join(", ");
                        let suffix = if coverage.missing.len() > 8 {
                            ", …"
                        } else {
                            ""
                        };
                        format!("unread characters {ranges}{suffix}")
                    };
                    let mut gap = json!({
                        "report_id": id, "sha256": sha,
                        "next_cursor": coverage.next_cursor,
                        "missing_characters": coverage.missing.iter().take(8)
                            .map(|range| json!({"start":range.start,"end":range.end}))
                            .collect::<Vec<_>>(),
                        "more_ranges": coverage.missing.len().saturating_sub(8),
                        "digest_essential": coverage.digest,
                        "section": report["section"],
                        "detail": format!("{name} ({detail})"),
                    });
                    if invalid_section {
                        gap["reason"] = json!("invalid_report_section");
                    }
                    missing.push(gap);
                }
            }
            Err(error) => missing.push(json!({
                "report_id": id,"from_node": report["from_node"],"sha256": sha,
                "reason": error.code(), "detail": format!("{name} ({})", error.code()),
            })),
        }
    }
    Ok(missing)
}
/// The items of an open or omitted failed check, computed by `validate_result` from
/// the evaluation it refused (the checkout and work-set observations it used are not
/// repeatable afterwards), by channel. Taken once by `refusal_missing` in the same
/// serial publication step.
static REFUSAL_DETAILS: std::sync::Mutex<
    std::collections::BTreeMap<String, (&'static str, Vec<String>)>,
> = std::sync::Mutex::new(std::collections::BTreeMap::new());
const REFUSAL_ITEM_LIMIT: usize = 32;
/// Channels on which a tool call other than `result_submit` was refused or failed
/// in this service process: an observed failure for `capability_claim`.
static TOOL_REFUSALS: std::sync::Mutex<std::collections::BTreeSet<String>> =
    std::sync::Mutex::new(std::collections::BTreeSet::new());
/// Bound on [`TOOL_REFUSALS`]; beyond it the oldest knowledge is dropped (the store's
/// own observations still apply).
const TOOL_REFUSAL_CHANNELS: usize = 4096;
/// Note that a tool call on `channel` was refused or failed.
pub(crate) fn note_tool_refusal(channel: &str) {
    if let Ok(mut set) = TOOL_REFUSALS.lock() {
        if set.len() >= TOOL_REFUSAL_CHANNELS && !set.contains(channel) {
            set.clear();
        }
        set.insert(channel.to_owned());
    }
}
fn tool_refused(channel: &str) -> bool {
    TOOL_REFUSALS.lock().is_ok_and(|set| set.contains(channel))
}
fn check_text(text: &str, limit: usize) -> String {
    text.chars()
        .take(limit)
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}
fn bounded_check_items(mut items: Vec<String>) -> Vec<String> {
    if items.len() > REFUSAL_ITEM_LIMIT {
        let omitted = items.len() - (REFUSAL_ITEM_LIMIT - 1);
        items.truncate(REFUSAL_ITEM_LIMIT - 1);
        items.push(format!("Omitted {omitted} additional unresolved items."));
    }
    items
        .into_iter()
        .map(|item| check_text(&item, 640))
        .collect()
}
const CHECKOUT_MISMATCH: &str = "The runtime could not match this receipt to the assigned checkout. Check its working directory and reconcile any effects first. If a fresh check is safe and needed, omit cwd to use the assigned checkout and cite the new receipt. Otherwise report the check as unverified.";

fn unresolved_check_items(checks: &[Value], runs: &[lifecycle::worker_checks::Run]) -> Vec<String> {
    let mut items = lifecycle::worker_checks::open_items(checks, runs);
    for check in checks {
        if !matches!(check["outcome"].as_str(), Some("unverified" | "not_run")) {
            continue;
        }
        let label = check_text(check["name"].as_str().unwrap_or("check"), 80);
        let reference = check_text(check["tool_call_ref"].as_str().unwrap_or("no receipt"), 160);
        let reason: String = match (check["outcome"].as_str(), check["evidence_gap"].as_str()) {
            (Some("not_run"), _) => "the check was not run",
            (_, Some("revision_mismatch")) => {
                "the receipt does not bind to the current checkout or work set"
            }
            (_, Some("call_incomplete" | "later_run_unresolved")) => {
                "this or a later matching command has no complete result; inspect its status"
            }
            (_, Some("trivial_command")) => {
                // Name the unsupported program word when that is the cause, so a
                // home-relative runner is not mistaken for a command that cannot verify.
                let argv: Option<Vec<String>> = runs
                    .iter()
                    .find(|r| r.receipt["tool_call_ref"] == check["tool_call_ref"])
                    .and_then(|r| {
                        Some(
                            r.receipt["argv"]
                                .as_array()?
                                .iter()
                                .filter_map(|v| v.as_str().map(str::to_owned))
                                .collect(),
                        )
                    });
                // A shell's original argv is needed to distinguish a literal
                // independent sequence from opaque control flow.
                if let Some(guidance) = argv
                    .as_deref()
                    .and_then(lifecycle::completion::compound_checks_diagnostic)
                {
                    items.push(format!(
                        "{label} [{reference}]: {}",
                        check_text(&guidance, 600)
                    ));
                    continue;
                }
                let detail = argv
                    .as_deref()
                    .and_then(lifecycle::completion::unsupported_program_word);
                match detail {
                    Some(detail) => {
                        items.push(format!(
                            "{label} [{reference}]: the cited command ran, but it cannot establish a verification pass: {}",
                            check_text(&detail, 400)
                        ));
                        continue;
                    }
                    None => "the cited command cannot establish a verification pass",
                }
            }
            (
                _,
                Some(
                    "tool_call_ref_missing"
                    | "tool_call_ref_unknown"
                    | "ambiguous_ref"
                    | "ref_already_cited",
                ),
            ) => "the cited receipt is missing, ambiguous, duplicated or outside this attempt",
            (_, Some("checkout_mismatch")) => CHECKOUT_MISMATCH,
            (_, Some("foreign_attempt")) => {
                items.push(format!(
                    "{label} [{reference}]: an earlier attempt's receipt. {}.",
                    lifecycle::worker_checks::EARLIER_ATTEMPT_RECEIPT_RULE
                ));
                continue;
            }
            _ => "the retained evidence does not verify the check",
        }
        .to_owned();
        // A gap recorded with its blocker is disclosed with the result; say so, so the
        // worker does not mistake it for what refused this submission. A passed claim the
        // runtime kept unverified carries a runtime-written blocker: that check is what
        // refuses the result, so it is never described as a disclosed gap.
        let disclosed = if check["claimed_outcome"] != "passed"
            && check["blocker"]
                .as_str()
                .is_some_and(|blocker| !blocker.trim().is_empty())
        {
            " (recorded with its blocker as a disclosed gap; it does not by itself refuse the result)"
        } else {
            ""
        };
        items.push(format!("{label} [{reference}]: {reason}{disclosed}"));
    }
    items
}
/// A reply that accepts (or would accept) a result names each claimed pass the
/// runtime records as unverified, with why, so the downgrade is never silent.
fn note_unverified_claims(reply: &mut Value, checks: &[Value]) {
    let downgraded: Vec<Value> = checks
        .iter()
        .filter(|c| c["claimed_outcome"] == "passed" && c["outcome"] == "unverified")
        .cloned()
        .collect();
    if downgraded.is_empty() {
        return;
    }
    reply["unverified_claims"] = json!(bounded_check_items(unresolved_check_items(
        &downgraded,
        &[]
    )));
}
fn names_check_items(code: &str) -> bool {
    FAILED_CHECK_CODES.contains(&code)
        || matches!(
            code,
            "project_revision_unavailable"
                | "check_blocker_required"
                | "assignment_blocker_required"
                | "objective_partial_blocker_required"
                | "command_not_settled"
                | "review_findings_scope"
                | "review_findings_reference"
        )
}
fn pending_commands(
    db: &rusqlite::Connection,
    task: &str,
    channel: &str,
    superseded_commands: &[String],
) -> CoreResult<Vec<Option<String>>> {
    let mut statement = db.prepare(
        "SELECT CASE WHEN json_type(result_json,'$.handle.reference')='text'
             THEN json_extract(result_json,'$.handle.reference') END FROM runtime_requests
         WHERE task_id=? AND actor=? AND operation='command_run'
         AND json_type(result_json,'$.handle')='object'
         AND json_extract(result_json,'$.settled') IS NOT 1
         AND (json_type(result_json,'$.handle.reference') IS NOT 'text'
            OR json_extract(result_json,'$.handle.reference') IS NOT json_extract(result_json,'$.tool_call_ref')
            OR json_extract(result_json,'$.handle.reference') NOT IN (SELECT value FROM json_each(?)))
         ORDER BY request_key LIMIT ?",
    )?;
    let rows = statement.query_map(
        (
            task,
            channel,
            serde_json::to_string(superseded_commands)?,
            (REFUSAL_ITEM_LIMIT + 1) as i64,
        ),
        |row| row.get(0),
    )?;
    Ok(rows.collect::<Result<Vec<_>, _>>()?)
}
fn refusal_details(channel: &str, code: &'static str, items: Vec<String>) {
    if let Ok(mut details) = REFUSAL_DETAILS.lock() {
        details.insert(channel.to_owned(), (code, bounded_check_items(items)));
    }
}
/// The items a refusal names in its `missing` field, recomputed from the refused
/// arguments: report sections, or what the worker has still to do.
pub(super) fn refusal_missing(
    store: &Store,
    c: &Credential,
    i: &Identity,
    args: &Value,
    code: &str,
) -> Option<Vec<String>> {
    if code == cortex_core::assignment_brief::SECTIONS_MISSING {
        return Some(missing_sections(store, i, args));
    }
    let detail = REFUSAL_DETAILS
        .lock()
        .ok()
        .and_then(|mut d| d.remove(&c.channel_id));
    if let Some((_, items)) =
        detail.filter(|(refused, items)| *refused == code && !items.is_empty())
    {
        return Some(items);
    }
    if code == "review_project_revision_changed" {
        let assignment = i.assignment.as_deref()?;
        return store
            .read(|db| {
                let rebinds: i64 = db.query_row(
                    "SELECT count(*) FROM runtime_events WHERE task_id=? AND type='REVIEW_STARTED'
                 AND json_extract(payload_json,'$.assignment_ref')=?
                 AND json_extract(payload_json,'$.rebind') IS NOT NULL",
                    (&i.task, assignment),
                    |r| r.get(0),
                )?;
                if rebinds != 1 {
                    return Ok(None);
                }
                let items: Vec<_> =
                    completion::review_coverage_missing_tx(db, &i.task, assignment, args)?
                        .into_iter()
                        .filter_map(|m| {
                            Some(format!(
                                "{} ({})",
                                m["path"].as_str()?,
                                m["reason"].as_str()?
                            ))
                        })
                        .collect();
                Ok((!items.is_empty()).then_some(items))
            })
            .ok()
            .flatten();
    }
    match outstanding(store, c, i, args) {
        Ok(Some((found, items))) if found == code && !items.is_empty() => Some(items),
        _ => None,
    }
}
#[cfg(test)]
mod evidence_tests {
    use super::*;
    use cortex_core::{
        lifecycle::{FoundationGuards, TaskMachine},
        OpenMode, ProjectKey, StoreChannel, TaskState,
    };
    use std::os::unix::fs::PermissionsExt;
    /// Owner store 2026-11-17: two `result_submit` calls failed with a bare Forbidden
    /// and nothing retained why. A content refusal now goes back to the worker with its
    /// code, and every refusal is retained by code alone, bound to the attempt.
    #[test]
    fn a_refused_result_is_retained_by_code_and_explained_to_the_worker() {
        let root = std::env::temp_dir().join(format!(
            "native-refusal-{}",
            crate::native_effects::identity().unwrap()
        ));
        std::fs::create_dir(&root).unwrap();
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
        let store = Store::open(
            ProjectKey::new(&root, StoreChannel::Dev).unwrap(),
            OpenMode::Initialize,
        )
        .unwrap();
        let owner = TaskMachine::new(&store)
            .create("t", "checks", "owner")
            .unwrap();
        TaskMachine::new(&store)
            .transition(
                "t",
                &owner,
                "planning",
                TaskState::Planning,
                None,
                &FoundationGuards,
            )
            .unwrap();
        let c = store
            .write(|db| channels::issue_tx(db, "t", &owner, channels::Principal::Coordinator))
            .unwrap();
        let i = Identity {
            read_only: false,
            task: "t".into(),
            attempt: "xa_fixture".into(),
            principal: "fixture".into(),
            epoch: 1,
            role: "worker".into(),
            profile: Some("worker-debugger".into()),
            stage: Some("execution".into()),
            assignment: Some("a".into()),
            session: None,
        };
        for code in ["open_failed_check", "omitted_failed_check"] {
            record_refusal(&store, &c, &i, code, None, &[]).unwrap();
        }
        let rows: Vec<String> = store
            .read(|db| {
                Ok(db.prepare("SELECT payload_json FROM runtime_events WHERE type='WORKER_RESULT_REFUSED' ORDER BY id")?
                    .query_map([], |r| r.get(0))?
                    .collect::<Result<Vec<_>, _>>()?)
            })
            .unwrap();
        assert_eq!(rows.len(), 2);
        let first: Value = serde_json::from_str(&rows[0]).unwrap();
        assert_eq!(
            first,
            json!({"channel_id":c.channel_id,"attempt":"xa_fixture","assignment_ref":"a","code":"open_failed_check"})
        );
        assert!(correctable("open_failed_check") && correctable("invalid_arguments"));
        assert!(!correctable("channel_identity_changed") && !correctable("worker_required"));
        let reply = refusal_reply_with("open_failed_check", None);
        assert_eq!(reply["isError"], true);
        assert_eq!(reply["structuredContent"]["code"], "open_failed_check");
        assert_eq!(reply["structuredContent"]["field"], "checks");
        assert_eq!(reply["structuredContent"]["recorded"], false);
        assert!(reply["structuredContent"]["message"]
            .as_str()
            .unwrap()
            .contains("The listed checks are open"));
        assert!(reply["structuredContent"]["hint"]
            .as_str()
            .unwrap()
            .contains("unknown external effects"));
        let reply = refusal_reply_with(
            "project_revision_unavailable",
            Some(vec![
                "tests [native-command:check]: the receipt does not bind to scope ui/".into(),
            ]),
        );
        let hint = reply["structuredContent"]["hint"].as_str().unwrap();
        assert!(hint.contains("do not rerun the same command"), "{hint}");
        assert!(hint.contains("exact project-relative scope"), "{hint}");
        assert_eq!(
            reply["structuredContent"]["missing"][0],
            "tests [native-command:check]: the receipt does not bind to scope ui/"
        );
        // A structural refusal names exactly the missing headings and is correctable.
        let reply = refusal_reply_with("report_sections_missing", Some(vec!["## Changes".into()]));
        assert_eq!(reply["structuredContent"]["missing"], json!(["## Changes"]));
        assert_eq!(reply["structuredContent"]["field"], "report");
        for code in [
            "report_sections_missing",
            "draft_guidance_remaining",
            "review_resubmit_required",
            "review_project_revision_changed",
            "review_project_revision_unstable",
            "review_predecessor_reports_required",
            "review_coverage_unfinished",
            "review_file_coverage_required",
            "review_block_findings_required",
            "review_not_covered_required",
            "replacement_review_pending",
            "replacement_review_rejected",
            "replacement_decision_duplicate",
            "replacement_decision_reviewer_required",
            "replacement_decision_not_bound",
            "invalid_replacement_decision",
            "assignment_blocker_required",
        ] {
            assert!(correctable(code), "{code}");
            assert!(
                !refusal_reply_with(code, None)["structuredContent"]["hint"]
                    .as_str()
                    .unwrap()
                    .is_empty(),
                "{code}"
            );
        }
        drop(store);
        std::fs::remove_dir_all(root).unwrap();
    }
    /// Owner stores 2026-11-19: reviewers were refused until they had read every
    /// report of every earlier round. After three replans and six fix rounds a review
    /// requires only its round (the last fix and the review that asked for it); a
    /// reviewer that read those is accepted, and a required report nobody can read is
    /// a retained dead end, never a refusal that cannot be cleared.
    #[test]
    fn review_reading_requires_the_current_round_and_never_loops_on_unreadable_reports() {
        let root = std::env::temp_dir().join(format!(
            "native-review-reading-{}",
            crate::native_effects::identity().unwrap()
        ));
        std::fs::create_dir(&root).unwrap();
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
        let store = Store::open(
            ProjectKey::new(&root, StoreChannel::Dev).unwrap(),
            OpenMode::Initialize,
        )
        .unwrap();
        let owner = TaskMachine::new(&store)
            .create("t", "review", "owner")
            .unwrap();
        TaskMachine::new(&store)
            .transition(
                "t",
                &owner,
                "planning",
                TaskState::Planning,
                None,
                &FoundationGuards,
            )
            .unwrap();
        let publisher = Publisher::new(&store);
        let publish = |key: &str| -> String {
            let d = publisher
                .create_draft("t", "worker", "general", key)
                .unwrap();
            publisher
                .write_draft(
                    "t",
                    "worker",
                    &d.draft_id,
                    &format!(
                        "Cortex draft ID: `{}`\n\n# Round\n\n{}\n",
                        d.draft_id,
                        "x".repeat(5000)
                    ),
                )
                .unwrap();
            publisher
                .publish(
                    "t",
                    "worker",
                    &d.draft_id,
                    key,
                    Publication {
                        title: "Round",
                        summary: "Round report",
                        author: "worker",
                        source_revision: 0,
                        artifacts: json!([]),
                    },
                )
                .unwrap()
                .report_id
        };
        // Revisions 1 to 4 (three replans) with 2, 2, 0 and 2 fix rounds; only the
        // current round's two reports are real publications.
        let live = [publish("review-2"), publish("fix-2")];
        let mut counter = 0u32;
        store
            .write(|db| {
                for (revision, rounds) in [(1i64, 2), (2, 2), (3, 0), (4, 2)] {
                    let mut ids: Vec<String> = Vec::new();
                    let mut add = |id: &str, stage: &str, deps: &[String], done: bool| -> CoreResult<()> {
                        counter += 1;
                        let report = match (revision, id) {
                            (4, "_review_2") => live[0].clone(),
                            (4, "_fix_2_work") => live[1].clone(),
                            _ => format!("r_{counter:012x}"),
                        };
                        let assignment = if revision == 4 && !done { "rv".to_owned() } else { format!("a{counter}") };
                        let result = done.then(|| json!({"report_ref":report}).to_string());
                        db.execute("INSERT INTO runtime_nodes VALUES ('t',?,?,'worker-backend-dev','o',?,'[\"src\"]',?,?,?,?)",
                            (revision, id, json!(deps).to_string(), stage, if done {"completed"} else {"running"}, assignment, result))?;
                        Ok(())
                    };
                    for id in ["work", "scan"] {
                        add(id, "execution", &[], true)?;
                        ids.push(id.into());
                    }
                    for k in 1..=rounds {
                        let review = format!("_review_{k}");
                        add(&review, "review", &ids.clone(), true)?;
                        ids.push(review.clone());
                        let fix = format!("_fix_{k}_work");
                        add(&fix, "execution", &[review], true)?;
                        ids.push(fix);
                    }
                    add(&format!("_review_{}", rounds + 1), "review", &ids.clone(), revision < 4)?;
                }
                db.execute("UPDATE runtime_tasks SET revision=4,state='REVIEWING' WHERE task_id='t'", [])?;
                Ok(())
            })
            .unwrap();
        let c = store
            .write(|db| {
                let credential = channels::issue_tx(
                    db,
                    "t",
                    &owner,
                    channels::Principal::Worker { assignment: "rv" },
                )?;
                channels::bind_session_tx(db, &credential, "engine")?;
                Ok(credential)
            })
            .unwrap();
        let i = store
            .read(|db| channels::authenticate(db, &c.channel_id, c.secret(), true))
            .unwrap();
        let args = json!({"verdict":"APPROVE","findings":[],"summary":"ok"});
        assert_eq!(
            outstanding(&store, &c, &i, &args).unwrap(),
            Some(("review_predecessor_reports_required", live.to_vec())),
            "only the current round is required"
        );
        let read = |args: Value| {
            crate::native_documents::execute(&store, &c, &i, "read_report", &args).unwrap()
        };
        let head = read(json!({"report_id":live[0],"limit":4000}));
        let tail = read(json!({"report_id":live[0],"start":4000}));
        assert!(tail["next_cursor"].is_null());
        let next = read(json!({"report_id":live[1],"limit":4000}));
        read(json!({"cursor":next["next_cursor"]}));
        assert_eq!(
            outstanding(&store, &c, &i, &args).unwrap(),
            Some(("review_predecessor_reports_required", vec![live[0].clone()]))
        );
        let (unread, _) = predecessor_reading(&store, &c, &i, &args).unwrap();
        assert_eq!(unread[0]["next_cursor"], head["next_cursor"]);
        assert_eq!(unread[0]["start_character"], 4000);
        read(json!({"cursor":head["next_cursor"]}));
        assert_eq!(
            outstanding(&store, &c, &i, &args).unwrap(),
            None,
            "read reviewer accepted"
        );
        assert!(predecessor_reading(&store, &c, &i, &args)
            .unwrap()
            .1
            .is_empty());
        // The fix's report becomes unreadable: an edition whose file is gone, and the
        // review before it names a report that was never published.
        store
            .write(|db| {
                db.execute("INSERT INTO reports(id,task_id,kind,filename,created_at) VALUES ('r_eeeeeeeeeeee','t','report','r_eeeeeeeeeeee.md','0')", [])?;
                db.execute("INSERT INTO editions(report_id,title,summary,author,updated_at,digest,size_bytes) VALUES ('r_eeeeeeeeeeee','Gone','S','x','0','d',10)", [])?;
                db.execute("UPDATE runtime_nodes SET result_json=? WHERE task_id='t' AND revision=4 AND node_id='_fix_2_work'",
                    [json!({"report_ref":"r_eeeeeeeeeeee"}).to_string()])?;
                db.execute("UPDATE runtime_nodes SET result_json=? WHERE task_id='t' AND revision=4 AND node_id='_review_2'",
                    [json!({"report_ref":"r_dddddddddddd"}).to_string()])?;
                Ok(())
            })
            .unwrap();
        for _ in 0..3 {
            assert_eq!(
                outstanding(&store, &c, &i, &args).unwrap(),
                None,
                "no refusal loop"
            );
        }
        let (missing, unreadable) = predecessor_reading(&store, &c, &i, &args).unwrap();
        assert!(missing.is_empty());
        let ids: Vec<&str> = unreadable
            .iter()
            .map(|u| u["report_id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, ["r_dddddddddddd", "r_eeeeeeeeeeee"]);
        assert_eq!(unreadable[0]["reason"], "unavailable");
        assert!(unreadable[1]["reason"]
            .as_str()
            .is_some_and(|r| !r.is_empty() && r != "busy"));
        drop(store);
        std::fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn first_refusal_then_honest_failure_records_original_evidence() {
        let root = std::env::temp_dir().join(format!(
            "native-first-refusal-{}",
            crate::native_effects::identity().unwrap()
        ));
        std::fs::create_dir(&root).unwrap();
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
        let store = Store::open(
            ProjectKey::new(&root, StoreChannel::Dev).unwrap(),
            OpenMode::Initialize,
        )
        .unwrap();
        let owner = TaskMachine::new(&store)
            .create("t", "checks", "owner")
            .unwrap();
        let c = store.write(|db| {
            db.execute("UPDATE runtime_tasks SET state='EXECUTING',revision=1 WHERE task_id='t'", [])?;
            db.execute("INSERT INTO runtime_nodes (task_id,revision,node_id,role,objective,dependencies_json,scope_json,stage,status,assignment_ref)
                VALUES ('t',1,'test','worker-backend-dev','test','[]','[]','execution','running','a')", [])?;
            channels::issue_tx(db, "t", &owner, channels::Principal::Worker { assignment: "a" })
        }).unwrap();
        store
            .write(|db| channels::bind_session_tx(db, &c, "fixture-session"))
            .unwrap();
        let i = store
            .read(|db| channels::authenticate(db, &c.channel_id, c.secret(), true))
            .unwrap();

        let dir = store.key().directory().join("t").join(".native-output");
        cortex_core::store::locks::private_directory(dir.parent().unwrap(), true).unwrap();
        cortex_core::store::locks::private_directory(&dir, true).unwrap();
        let mut output =
            cortex_core::store::locks::open_private(&dir.join("lo_failed.bin"), true, false)
                .unwrap();
        use std::io::Write;
        output.write_all(b"private output").unwrap();
        output.sync_all().unwrap();
        let digest = crate::native_project::digest(b"private output");
        let reference = "native-command:failed";
        let receipt = json!({"tool_call_ref":reference,"argv":["cargo","test","private-arg"],
            "cwd":root,"profile":"development","complete":true,"settled":true,"exit_code":1,
            "failure":null,"large_output_id":"lo_failed","byte_count":14});
        store.write(|db| {
            db.execute("INSERT INTO large_outputs VALUES ('lo_failed','t',?,'terminal',?,'lo_failed.bin',14,0,1,NULL,NULL,'fixture')",
                (&c.channel_id,&digest))?;
            db.execute("INSERT INTO runtime_requests VALUES ('t','run',?,'command_run','bound',?)",
                (&c.channel_id,receipt.to_string()))?;
            Ok(())
        }).unwrap();
        let mut report = String::from("# Checks\n");
        let skeleton = cortex_core::assignment_brief::skeleton("worker-backend-dev", "execution");
        for section in skeleton["sections"].as_array().unwrap() {
            report.push_str(&format!(
                "\n{}\n\nRecorded fixture check.\n",
                section["heading"].as_str().unwrap()
            ));
        }
        let mut args = json!({"request_key":"submit","report":report,"summary":"One check is open.",
            "checks":[{"name":"tests","outcome":"failed","tool_call_ref":reference}]});
        // A check_only call reports exactly what the real submission would refuse and
        // records nothing: no refusal event, no result, the attempt stays running.
        let recorded = |store: &Store| -> (i64, i64, String) {
            store
                .read(|db| {
                    Ok((
                        db.query_row(
                            "SELECT count(*) FROM runtime_events WHERE type='WORKER_RESULT_REFUSED'",
                            [],
                            |r| r.get(0),
                        )?,
                        db.query_row(
                            "SELECT count(*) FROM task_events WHERE event_type='worker_result'",
                            [],
                            |r| r.get(0),
                        )?,
                        db.query_row(
                            "SELECT status FROM runtime_nodes WHERE assignment_ref='a'",
                            [],
                            |r| r.get(0),
                        )?,
                    ))
                })
                .unwrap()
        };
        let checked = check_only(
            &store,
            &c,
            &i,
            &args,
            EvidenceSnapshot::default(),
            &[],
            false,
        )
        .unwrap();
        assert_eq!(checked["check_only"], true, "{checked}");
        assert_eq!(checked["submitted"], false);
        assert_eq!(checked["would_accept"], false);
        assert_eq!(checked["code"], "open_failed_check");
        assert!(
            checked["missing"].to_string().contains(reference),
            "{checked}"
        );
        assert_eq!(recorded(&store), (0, 0, "running".to_owned()));
        let error = submit(&store, &c, &i, &args, EvidenceSnapshot::default(), &[]).unwrap_err();
        assert_eq!(error.code(), "open_failed_check");
        let items = refusal_missing(&store, &c, &i, &args, error.code()).unwrap();
        record_refusal(&store, &c, &i, error.code(), Some(&items), &[]).unwrap();
        let first = refusal_reply_with(error.code(), Some(items));
        let rendered = first.to_string();
        assert!(
            rendered.contains(reference) && rendered.contains("no_passing_rerun"),
            "{first}"
        );
        assert!(!rendered.contains("private-arg") && !rendered.contains("private output"));

        args["assignment_outcome"] = json!("failed");
        args["objective_status"] = json!("partial");
        args["remaining"] = json!(["Verify the write exactly once"]);
        args["blocker"] =
            json!({"kind":"owner_decision","detail":"A rerun may repeat an external write."});
        args["checks"] = json!([]);
        // The honest failure passes the check and still records nothing.
        let before = recorded(&store);
        let checked = check_only(
            &store,
            &c,
            &i,
            &args,
            EvidenceSnapshot::default(),
            &[],
            false,
        )
        .unwrap();
        assert_eq!(checked["would_accept"], true, "{checked}");
        assert_eq!(checked["submitted"], false);
        assert!(checked["not_checked"]
            .as_array()
            .is_some_and(|n| !n.is_empty()));
        assert_eq!(recorded(&store), before);
        let receipt = submit(&store, &c, &i, &args, EvidenceSnapshot::default(), &[]).unwrap();
        assert_eq!(receipt["outcome"], "recorded");
        assert_eq!(receipt["certified"], false);
        let (status, result) = store
            .read(|db| {
                Ok(db.query_row(
                    "SELECT status,result_json FROM runtime_nodes WHERE assignment_ref='a'",
                    [],
                    |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
                )?)
            })
            .unwrap();
        assert_eq!(status, "failed");
        let result: Value = serde_json::from_str(&result).unwrap();
        assert_eq!(result["report_ref"], receipt["report_ref"]);
        assert_eq!(result["checks"][0]["outcome"], "failed");
        assert_eq!(result["checks"][0]["tool_call_ref"], reference);
        assert_eq!(result["remaining"], args["remaining"]);
        assert_eq!(result["blocker"], args["blocker"]);
        drop(store);
        std::fs::remove_dir_all(root).unwrap();
    }
    /// Owner store 2026-12-11 (emulator boot node): the worker booted an emulator,
    /// verified it, shut it down and confirmed with `pgrep` (exit 1: no process left)
    /// that nothing remained; the emulator itself was killed by signal 11 while shutting
    /// down. Success was refused twice with `open_failed_check` and the worker gave up.
    /// A check now states its asserted nonzero exit, the runtime verifies it against the
    /// receipt, and a teardown that is not a check stays a disclosed residual risk. A
    /// cited check whose receipt contradicts its stated expectation is still refused.
    #[test]
    fn teardown_crash_and_expected_no_match_no_longer_force_a_give_up() {
        let root = std::env::temp_dir().join(format!(
            "native-teardown-{}",
            crate::native_effects::identity().unwrap()
        ));
        std::fs::create_dir(&root).unwrap();
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
        let store = Store::open(
            ProjectKey::new(&root, StoreChannel::Dev).unwrap(),
            OpenMode::Initialize,
        )
        .unwrap();
        let owner = TaskMachine::new(&store)
            .create("t", "checks", "owner")
            .unwrap();
        let c = store.write(|db| {
            db.execute("UPDATE runtime_tasks SET state='EXECUTING',revision=1 WHERE task_id='t'", [])?;
            db.execute("INSERT INTO runtime_nodes (task_id,revision,node_id,role,objective,dependencies_json,scope_json,stage,status,assignment_ref)
                VALUES ('t',1,'emu','worker-mobile-dev','Boot the emulator and shut it down','[]','[]','execution','running','a')", [])?;
            channels::issue_tx(db, "t", &owner, channels::Principal::Worker { assignment: "a" })
        }).unwrap();
        store
            .write(|db| channels::bind_session_tx(db, &c, "fixture-session"))
            .unwrap();
        let i = store
            .read(|db| channels::authenticate(db, &c.channel_id, c.secret(), true))
            .unwrap();
        let digest = "b".repeat(64);
        let evidence = || EvidenceSnapshot {
            project_digest: Some(digest.clone()),
            ..Default::default()
        };
        let dir = store.key().directory().join("t").join(".native-output");
        cortex_core::store::locks::private_directory(dir.parent().unwrap(), true).unwrap();
        cortex_core::store::locks::private_directory(&dir, true).unwrap();
        // One retained command per row, inserted in launch order.
        let add = |key: &str, argv: Value, exit: Option<i64>, body: &[u8]| {
            use std::io::Write;
            let id = format!("lo_{key}");
            let mut file = cortex_core::store::locks::open_private(
                &dir.join(format!("{id}.bin")),
                true,
                false,
            )
            .unwrap();
            file.write_all(body).unwrap();
            file.sync_all().unwrap();
            let hash = crate::native_project::digest(body);
            let reference = format!("native-command:{key}");
            let mut receipt = json!({"tool_call_ref":reference,"argv":argv,"cwd":root,
                "profile":"development","complete":true,"settled":true,"launched":true,
                "exit_code":exit,"signal":null,"failure":null,"revision_digest":digest,
                "large_output_id":id,"byte_count":body.len()});
            let (signal, failure) = if exit.is_none() {
                receipt["complete"] = json!(false);
                receipt["signal"] = json!(11);
                receipt["failure"] = json!("process_signalled");
                (Some("11"), Some("process_signalled"))
            } else {
                (None, None)
            };
            store.write(|db| {
                db.execute("INSERT INTO large_outputs VALUES (?,'t',?,'terminal',?,?,?,0,?,?,?,'fixture')",
                    rusqlite::params![id, c.channel_id, hash, format!("{id}.bin"), body.len() as i64, exit, signal, failure])?;
                db.execute("INSERT INTO runtime_requests VALUES ('t',?,?,'command_run','bound',?)",
                    (key, &c.channel_id, receipt.to_string()))?;
                Ok(())
            }).unwrap();
            reference
        };
        let emulator = add(
            "emulator",
            json!([
                "timeout",
                "--kill-after=5",
                "2700",
                "emulator",
                "-avd",
                "fixture",
                "-no-window"
            ]),
            None,
            b"emulator: shutting down\n",
        );
        let boot = add(
            "boot",
            json!([
                "adb",
                "-s",
                "emulator-5558",
                "shell",
                "getprop",
                "sys.boot_completed"
            ]),
            Some(0),
            b"1\n",
        );
        let pgrep = add(
            "pgrep",
            json!(["pgrep", "-a", "-f", "qemu-system"]),
            Some(1),
            b"",
        );
        let mut report = String::from("# Emulator\n");
        let skeleton = cortex_core::assignment_brief::skeleton("worker-mobile-dev", "execution");
        for section in skeleton["sections"].as_array().unwrap() {
            report.push_str(&format!(
                "\n{}\n\nThe emulator booted and was shut down.\n",
                section["heading"].as_str().unwrap()
            ));
        }
        let submission = |key: &str, checks: Value| {
            json!({"request_key":key,"report":report,"summary":"The emulator booted and was shut down.",
                "checks":checks})
        };
        let refused = |args: &Value| -> Vec<String> {
            let error = submit(&store, &c, &i, args, evidence(), &[]).unwrap_err();
            assert_eq!(error.code(), "open_failed_check", "{args}");
            let items = refusal_missing(&store, &c, &i, args, error.code()).unwrap();
            record_refusal(&store, &c, &i, error.code(), Some(&items), &[]).unwrap();
            items
        };

        // The live first submission: the teardown cited as failed, the expected
        // no-match pgrep cited as an ordinary pass. Still refused, but the refusal
        // now names the route that finishes the work instead of only giving up.
        let first = refused(&submission(
            "first",
            json!([
                {"name":"Boot property","outcome":"passed","tool_call_ref":boot},
                {"name":"Teardown diagnostic","outcome":"failed","tool_call_ref":emulator},
                {"name":"QEMU cleanup","outcome":"passed","tool_call_ref":pgrep}
            ]),
        ));
        let rendered = first.join("\n");
        assert!(
            rendered.contains("signal 11") && rendered.contains("cite it as unverified"),
            "{rendered}"
        );
        assert!(
            rendered.contains("nonzero_exit") && rendered.contains("expected_exit_code"),
            "{rendered}"
        );
        // The live second submission: the teardown relabelled unverified, the pgrep
        // cited as failed. A cited failed check is still a failed check.
        let second = refused(&submission(
            "second",
            json!([
                {"name":"Boot property","outcome":"passed","tool_call_ref":boot},
                {"name":"Teardown diagnostic","outcome":"unverified","tool_call_ref":emulator,
                 "blocker":"The emulator was killed by signal 11 while shutting down."},
                {"name":"QEMU cleanup","outcome":"failed","tool_call_ref":pgrep}
            ]),
        ));
        let rendered = second.join("\n");
        assert!(rendered.contains("no_passing_rerun") && rendered.contains("expected_exit_code"));
        assert!(
            second
                .iter()
                .filter(|item| item.contains(&emulator))
                .all(|item| item.contains("does not by itself refuse")),
            "{second:?}"
        );

        // A stated expectation the receipt contradicts is refused: pgrep found a
        // process (exit 0) where the check asserts none is left.
        let left = add(
            "left",
            json!(["pgrep", "-f", "emulator-5558"]),
            Some(0),
            b"4242\n",
        );
        let contradicted = submission(
            "contradicted",
            json!([
                {"name":"Boot property","outcome":"passed","tool_call_ref":boot},
                {"name":"Emulator gone","outcome":"passed","tool_call_ref":left,"expected_exit_code":1}
            ]),
        );
        let checked = check_only(&store, &c, &i, &contradicted, evidence(), &[], false).unwrap();
        assert_eq!(checked["code"], "open_failed_check", "{checked}");
        assert!(
            checked["missing"].to_string().contains("unexpected_exit"),
            "{checked}"
        );

        // The corrected submission: the pgrep states its asserted exit 1, the teardown
        // is not cited (the runtime keeps the earlier citation as an unverified gap),
        // and the uncited pgrep that found a process is not a check.
        let accepted = submission(
            "accepted",
            json!([
                {"name":"Boot property","outcome":"passed","tool_call_ref":boot},
                {"name":"QEMU cleanup","outcome":"passed","tool_call_ref":pgrep,"expected_exit_code":1}
            ]),
        );
        let receipt = submit(&store, &c, &i, &accepted, evidence(), &[]).unwrap();
        assert_eq!(receipt["outcome"], "recorded", "{receipt}");
        let (status, result) = store
            .read(|db| {
                Ok(db.query_row(
                    "SELECT status,result_json FROM runtime_nodes WHERE assignment_ref='a'",
                    [],
                    |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
                )?)
            })
            .unwrap();
        assert_ne!(status, "failed");
        let result: Value = serde_json::from_str(&result).unwrap();
        let checks = result["checks"].as_array().unwrap();
        let named = |name: &str| checks.iter().find(|c| c["name"] == name).unwrap();
        assert_eq!(named("QEMU cleanup")["outcome"], "passed", "{result}");
        assert_eq!(named("QEMU cleanup")["evidence_strength"], "verified");
        assert_eq!(named("QEMU cleanup")["expected_exit_code"], 1);
        assert_eq!(named("Boot property")["outcome"], "passed");
        let teardown = named("Teardown diagnostic");
        assert_eq!(teardown["outcome"], "unverified", "{result}");
        assert_eq!(teardown["tool_call_ref"], emulator.as_str());
        assert!(teardown["blocker"].as_str().is_some_and(|b| !b.is_empty()));
        assert!(!checks.iter().any(|c| c["tool_call_ref"] == left.as_str()));
        drop(store);
        std::fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn passed_receipts_require_digest_nontrivial_command_unique_ref_and_intact_output() {
        let root = std::env::temp_dir().join(format!(
            "native-checks-{}",
            crate::native_effects::identity().unwrap()
        ));
        std::fs::create_dir(&root).unwrap();
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
        let store = Store::open(
            ProjectKey::new(&root, StoreChannel::Dev).unwrap(),
            OpenMode::Initialize,
        )
        .unwrap();
        let machine = TaskMachine::new(&store);
        let owner = machine.create("t", "checks", "owner").unwrap();
        machine
            .transition(
                "t",
                &owner,
                "planning",
                TaskState::Planning,
                None,
                &FoundationGuards,
            )
            .unwrap();
        let c = store
            .write(|db| channels::issue_tx(db, "t", &owner, channels::Principal::Coordinator))
            .unwrap();
        store
            .write(|db| channels::bind_session_tx(db, &c, "fixture-session"))
            .unwrap();
        let i = Identity {
            read_only: false,
            task: "t".into(),
            attempt: "fixture".into(),
            principal: "fixture".into(),
            epoch: 1,
            role: "worker".into(),
            profile: Some("worker-backend-dev".into()),
            stage: Some("execution".into()),
            assignment: None,
            session: None,
        };
        let dir = store.key().directory().join("t").join(".native-output");
        cortex_core::store::locks::private_directory(dir.parent().unwrap(), true).unwrap();
        cortex_core::store::locks::private_directory(&dir, true).unwrap();
        let path = dir.join("lo_fixture.bin");
        let mut file = cortex_core::store::locks::open_private(&path, true, false).unwrap();
        use std::io::Write;
        file.write_all(b"complete output").unwrap();
        file.sync_all().unwrap();
        let hash = crate::native_project::digest(b"complete output");
        let digest = "a".repeat(64);
        let receipt = json!({"tool_call_ref":"native-command:fixture","argv":["cargo","test"],
            "cwd":root,"profile":"development","complete":true,"settled":true,"exit_code":0,"failure":null,
            "revision_digest":digest,"large_output_id":"lo_fixture","byte_count":15});
        store.write(|db|{
            db.execute("INSERT INTO large_outputs VALUES ('lo_fixture','t',?,'terminal',?,'lo_fixture.bin',15,0,0,NULL,NULL,'fixture')",
                (&c.channel_id,&hash))?;
            db.execute("INSERT INTO runtime_requests VALUES ('t','command',?,'command_run','bound',?)",(&c.channel_id,receipt.to_string()))?;Ok(())
        }).unwrap();
        let args = json!({"report":"# Evidence","summary":"checked","checks":[{"name":"tests","outcome":"passed","tool_call_ref":"native-command:fixture"}]});
        let evidence = EvidenceSnapshot {
            project_digest: Some(digest.clone()),
            ..Default::default()
        };
        let checks = validate_result(&store, &c, &i, &args, &evidence).unwrap();
        assert_eq!(checks[0]["evidence_strength"], "verified");
        assert_eq!(checks[0]["revision_digest"], digest);
        // Stored fixture receipts exercise result validation without executing scripts.
        let mut failed = receipt.clone();
        failed["tool_call_ref"] = json!("native-command:compound-failed");
        failed["exit_code"] = json!(1);
        failed["large_output_id"] = json!("lo_compound_failed");
        let mut compound = receipt.clone();
        compound["tool_call_ref"] = json!("native-command:compound-rerun");
        store.write(|db| {
            db.execute("INSERT INTO large_outputs VALUES ('lo_compound_failed','t',?,'terminal',?,'lo_fixture.bin',15,0,1,NULL,NULL,'fixture')", (&c.channel_id, &hash))?;
            db.execute("INSERT INTO runtime_requests VALUES ('t','compound-failed',?,'command_run','bound',?)", (&c.channel_id, failed.to_string()))?;
            db.execute("INSERT INTO runtime_requests VALUES ('t','compound-rerun',?,'command_run','bound',?)", (&c.channel_id, compound.to_string()))?;
            Ok(())
        }).unwrap();
        let mut compound_args = args.clone();
        compound_args["checks"] = json!([
            {"name":"original", "outcome":"failed", "tool_call_ref":"native-command:compound-failed"},
            {"name":"rerun", "outcome":"passed", "tool_call_ref":"native-command:compound-rerun"}
        ]);
        for (script, safe) in [
            ("for x in a b; do cargo test; done", false),
            ("f() { cargo test; }; f", false),
            ("if cargo check; then cargo test; fi", false),
            ("cargo test | cargo check", false),
            ("cargo check || cargo test", false),
            ("cargo test && cargo test '$HOME'", false),
            ("cargo test && cargo test $HOME", false),
            ("cargo test && true", false),
            ("cargo test && cargo test private-token", false),
            ("npx tsc --noEmit && npx vitest run", true),
        ] {
            failed["argv"] = json!(["sh", "-c", script]);
            compound["argv"] = failed["argv"].clone();
            store.write(|db| {
                db.execute("UPDATE runtime_requests SET result_json=? WHERE request_key='compound-failed'", [failed.to_string()])?;
                db.execute("UPDATE runtime_requests SET result_json=? WHERE request_key='compound-rerun'", [compound.to_string()])?;
                Ok(())
            }).unwrap();
            let error = validate_result(&store, &c, &i, &compound_args, &evidence).unwrap_err();
            assert_eq!(error.code(), "open_failed_check", "{script}");
            let details = refusal_missing(&store, &c, &i, &compound_args, error.code())
                .unwrap()
                .join(" ");
            assert!(
                details.contains("inspect the original output"),
                "{script}: {details}"
            );
            if safe {
                assert!(
                    details.contains("[\"npx\",\"tsc\",\"--noEmit\"]")
                        && details.contains("[\"npx\",\"vitest\",\"run\"]"),
                    "{details}"
                );
            } else {
                assert!(
                    details.contains("opaque") && !details.contains("[\""),
                    "{script}: {details}"
                );
            }
        }
        // Remove this isolated scenario before exercising the unrelated receipt
        // cases below in the same disposable fixture.
        store.write(|db| {
            db.execute("DELETE FROM runtime_events WHERE task_id='t' AND type='CHECK_FAILURE_PRESENTED' AND json_extract(payload_json,'$.ref')='native-command:compound-failed'", [])?;
            db.execute("DELETE FROM runtime_requests WHERE task_id='t' AND request_key IN ('compound-failed','compound-rerun')", [])?;
            db.execute("DELETE FROM large_outputs WHERE id='lo_compound_failed'", [])?;
            Ok(())
        }).unwrap();
        let indexed_id = "lo_indexed";
        let indexed_path = dir.join("lo_indexed.bin");
        let mut indexed =
            cortex_core::store::locks::open_private(&indexed_path, true, false).unwrap();
        indexed.write_all(&vec![b'a'; 65537]).unwrap();
        let fingerprints = crate::native_output_index::fingerprint(&mut indexed).unwrap();
        store
            .write(|db| {
                db.execute(
                    "INSERT INTO large_outputs VALUES ('lo_indexed','t',?,'terminal',?,
                'lo_indexed.bin',65537,0,0,NULL,NULL,'fixture')",
                    (&c.channel_id, &fingerprints.sha256),
                )?;
                fingerprints.persist(db, indexed_id)?;
                Ok(())
            })
            .unwrap();
        use std::io::{Seek, SeekFrom};
        indexed.seek(SeekFrom::Start(65536)).unwrap();
        indexed.write_all(b"x").unwrap();
        let page = crate::native_commands::read_output(
            &store,
            &i,
            &c,
            &json!({"large_output_id": indexed_id, "offset": 0, "limit": 1}),
            false,
        )
        .unwrap();
        assert_eq!(page["structuredContent"]["chunk"], "a");
        assert_eq!(page["structuredContent"]["integrity_verified"], true);
        let corrupted =
            crate::native_commands::verify_output(&store, &i, &c, indexed_id).unwrap_err();
        assert_eq!(corrupted.code(), "output_integrity_mismatch");
        let stale = EvidenceSnapshot {
            project_digest: Some("b".repeat(64)),
            ..Default::default()
        };
        assert_eq!(
            validate_result(&store, &c, &i, &args, &stale).unwrap()[0]["evidence_gap"],
            "revision_mismatch"
        );
        let mut duplicate = args.clone();
        duplicate["checks"]
            .as_array_mut()
            .unwrap()
            .push(args["checks"][0].clone());
        assert_eq!(
            validate_result(&store, &c, &i, &duplicate, &evidence).unwrap()[1]["evidence_gap"],
            "ref_already_cited"
        );
        let mut trivial = receipt.clone();
        trivial["argv"] = json!(["env", "A=1", "ls"]);
        store
            .write(|db| {
                db.execute(
                    "UPDATE runtime_requests SET result_json=? WHERE request_key='command'",
                    [trivial.to_string()],
                )?;
                Ok(())
            })
            .unwrap();
        assert_eq!(
            validate_result(&store, &c, &i, &args, &evidence).unwrap()[0]["evidence_gap"],
            "trivial_command"
        );
        // Confirmed outside receipts have the same evidence rule and full-output binding.
        // A genuine receipt from this attempt can name a different checkout.
        // Keep it unverified and explain why it cannot establish a pass.
        let mut elsewhere = receipt.clone();
        elsewhere["checkout"] = json!({"id":"other","root":root.join("other")});
        store.write(|db|{
            db.execute("UPDATE runtime_requests SET operation='outside_command',result_json=? WHERE request_key='command'",
                [json!({"complete":true,"reply":{"structuredContent":elsewhere}}).to_string()])?;Ok(())
        }).unwrap();
        let mismatched = validate_result(&store, &c, &i, &args, &evidence).unwrap();
        assert_eq!(mismatched[0]["outcome"], "unverified");
        assert_eq!(mismatched[0]["evidence_gap"], "checkout_mismatch");
        assert_eq!(mismatched[0]["evidence_strength"], "none");
        let mut reply = json!({});
        note_unverified_claims(&mut reply, &mismatched);
        assert!(reply["unverified_claims"][0]
            .as_str()
            .unwrap()
            .contains("assigned checkout"));
        let mut unknown = args.clone();
        unknown["checks"][0]["tool_call_ref"] = json!("native-command:unknown");
        assert_eq!(
            validate_result(&store, &c, &i, &unknown, &evidence).unwrap()[0]["evidence_gap"],
            "tool_call_ref_unknown"
        );
        store.write(|db| {
            db.execute("INSERT INTO runtime_requests SELECT task_id,'duplicate',actor,operation,digest,result_json
                FROM runtime_requests WHERE request_key='command'", [])?;
            Ok(())
        }).unwrap();
        assert_eq!(
            validate_result(&store, &c, &i, &args, &evidence).unwrap()[0]["evidence_gap"],
            "ambiguous_ref"
        );
        store.write(|db|{
            db.execute("DELETE FROM runtime_requests WHERE request_key='duplicate'", [])?;
            db.execute("UPDATE runtime_requests SET operation='outside_command',result_json=? WHERE request_key='command'",
                [json!({"complete":true,"reply":{"structuredContent":receipt}}).to_string()])?;Ok(())
        }).unwrap();
        assert_eq!(
            validate_result(&store, &c, &i, &args, &evidence).unwrap()[0]["evidence_strength"],
            "verified"
        );
        let mut diagnostic = receipt.clone();
        diagnostic["tool_call_ref"] = json!("native-command:diagnostic");
        diagnostic["argv"] = json!(["git", "diff", "--no-index", "--check", "/dev/null", "file"]);
        diagnostic["exit_code"] = json!(1);
        diagnostic["large_output_id"] = json!("lo_diagnostic");
        store.write(|db|{
            db.execute("INSERT INTO large_outputs VALUES ('lo_diagnostic','t',?,'terminal',?,'lo_fixture.bin',15,0,1,NULL,NULL,'fixture')",(&c.channel_id,&hash))?;
            db.execute("INSERT INTO runtime_requests VALUES ('t','diagnostic',?,'command_run','bound',?)",
                (&c.channel_id,diagnostic.to_string()))?;
            Ok(())
        }).unwrap();
        let mut diagnostic_args = args.clone();
        diagnostic_args["checks"] = json!([{"name":"inspect diff","outcome":"failed","tool_call_ref":"native-command:diagnostic"}]);
        assert!(validate_result(&store, &c, &i, &diagnostic_args, &evidence)
            .unwrap()
            .is_empty());
        assert!(!store
            .read(|db| Ok(db.query_row(
                "SELECT EXISTS(SELECT 1 FROM runtime_events WHERE type='CHECK_FAILURE_PRESENTED'
             AND json_extract(payload_json,'$.ref')='native-command:diagnostic')",
                [],
                |r| r.get::<_, bool>(0),
            )?))
            .unwrap());

        // Persist a nonzero receipt, refuse it, reopen, then require its history.
        let mut failed_receipt = receipt.clone();
        failed_receipt["tool_call_ref"] = json!("native-command:failed");
        failed_receipt["exit_code"] = json!(1);
        failed_receipt["large_output_id"] = json!("lo_failed");
        let mut rerun = receipt.clone();
        rerun["tool_call_ref"] = json!("native-command:rerun");
        store.write(|db|{
            db.execute("INSERT INTO large_outputs VALUES ('lo_failed','t',?,'terminal',?,'lo_fixture.bin',15,0,1,NULL,NULL,'fixture')",(&c.channel_id,&hash))?;
            db.execute("INSERT INTO runtime_requests VALUES ('t','failed',?,'command_run','bound',?)",(&c.channel_id,failed_receipt.to_string()))?;
            Ok(())
        }).unwrap();
        let mut failed_args = args.clone();
        failed_args["checks"] =
            json!([{"name":"tests","outcome":"failed","tool_call_ref":"native-command:failed"}]);
        let mut invalid = failed_args.clone();
        invalid["checks"][0]["invocation_error"] =
            json!({"corrected_by":"unknown","reason":"not proven"});
        assert_eq!(
            validate_result(&store, &c, &i, &invalid, &evidence)
                .unwrap_err()
                .code(),
            "invalid_check_retraction"
        );
        assert_eq!(
            validate_result(&store, &c, &i, &failed_args, &evidence)
                .unwrap_err()
                .code(),
            "open_failed_check"
        );
        // The refusal names the open check, its receipt and what keeps it open.
        let items = refusal_missing(&store, &c, &i, &failed_args, "open_failed_check").unwrap();
        assert_eq!(items.len(), 1, "{items:?}");
        assert!(
            items[0].starts_with("tests [native-command:failed]: no_passing_rerun:"),
            "{items:?}"
        );
        // Taken once: a later unrelated refusal does not repeat it.
        assert_eq!(
            refusal_missing(&store, &c, &i, &failed_args, "open_failed_check"),
            None
        );
        let mut explicit_failure = failed_args.clone();
        explicit_failure["assignment_outcome"] = json!("failed");
        let mut reader = i.clone();
        reader.profile = Some("worker-explorer".into());
        // A failure is only a named dead end: without its blocker it is refused,
        // correctably, and the assignment stays active.
        let unnamed =
            validate_result(&store, &c, &reader, &explicit_failure, &evidence).unwrap_err();
        assert_eq!(unnamed.code(), "assignment_blocker_required");
        assert!(correctable(unnamed.code()));
        explicit_failure["blocker"] = json!({"kind":"other_role_work",
            "detail":"The failing test is in a module only the backend developer may change."});
        assert!(validate_result(&store, &c, &reader, &explicit_failure, &evidence).is_ok());
        let honest_failure = validate_result(&store, &c, &i, &explicit_failure, &evidence).unwrap();
        assert_eq!(honest_failure[0]["outcome"], "failed");
        drop(store);
        let store = Store::open(
            ProjectKey::new(&root, StoreChannel::Dev).unwrap(),
            OpenMode::RuntimeValidate,
        )
        .unwrap();
        store
            .write(|db| {
                db.execute(
                    "INSERT INTO runtime_requests VALUES ('t','rerun',?,'command_run','bound',?)",
                    (&c.channel_id, rerun.to_string()),
                )?;
                Ok(())
            })
            .unwrap();
        let mut success_args = args.clone();
        success_args["checks"][0]["tool_call_ref"] = json!("native-command:rerun");
        // The omitted earlier-cited failure is carried over by the runtime and closed by
        // the exact passing rerun (whatever the passed check is named), never refused.
        let carried = validate_result(&store, &c, &i, &success_args, &evidence).unwrap();
        assert_eq!(carried.len(), 2);
        assert_eq!(carried[1]["tool_call_ref"], "native-command:failed");
        assert_eq!(carried[1]["outcome"], "failed");
        assert_eq!(carried[1]["closed_by"], "native-command:rerun");
        failed_args["checks"]
            .as_array_mut()
            .unwrap()
            .push(success_args["checks"][0].clone());
        let history = validate_result(&store, &c, &i, &failed_args, &evidence).unwrap();
        assert_eq!(history[0]["outcome"], "failed");
        assert_eq!(history[0]["closed_by"], "native-command:rerun");
        assert_eq!(history[0]["evidence_strength"], "verified");
        assert_eq!(history[1]["outcome"], "passed");
        assert_eq!(
            store
                .read(|db| Ok(db.query_row(
                    "SELECT count(*) FROM runtime_events WHERE type='CHECK_FAILURE_PRESENTED'",
                    [],
                    |r| r.get::<_, i64>(0)
                )?))
                .unwrap(),
            1
        );
        // The retained failed citation must still be present after tampering.
        std::fs::write(path, "tampered").unwrap();
        assert_eq!(
            validate_result(&store, &c, &i, &failed_args, &evidence)
                .unwrap_err()
                .code(),
            "open_failed_check"
        );
        // The item names the actual gap (both runs share the tampered output here).
        let items = refusal_missing(&store, &c, &i, &failed_args, "open_failed_check").unwrap();
        assert!(
            items[0].starts_with("tests [native-command:failed]: call_incomplete:"),
            "{items:?}"
        );
        drop(store);
        std::fs::remove_dir_all(root).unwrap();
    }
    /// A pass whose run saw the shared checkout change elsewhere (another task's
    /// writes) verifies against its own unchanged work set, and only that.
    #[tokio::test]
    async fn a_pass_and_inline_rerun_bind_to_unchanged_work_set() {
        let root = std::env::temp_dir().join(format!(
            "native-work-set-submit-{}",
            crate::native_effects::identity().unwrap()
        ));
        std::fs::create_dir_all(root.join("ui")).unwrap();
        std::fs::create_dir_all(root.join("core")).unwrap();
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::write(root.join(".gitignore"), ".cortex-dev/\n").unwrap();
        std::fs::write(root.join("ui/a.ts"), "a").unwrap();
        std::fs::write(root.join("core/x.rs"), "x").unwrap();
        for args in [
            vec!["init", "-q"],
            vec!["add", "."],
            vec!["commit", "-qm", "base"],
        ] {
            assert!(std::process::Command::new("git")
                .args(["-c", "user.name=t", "-c", "user.email=t@t"])
                .args(args)
                .current_dir(&root)
                .status()
                .unwrap()
                .success());
        }
        let store = Store::open(
            ProjectKey::new(&root, StoreChannel::Dev).unwrap(),
            OpenMode::Initialize,
        )
        .unwrap();
        let machine = TaskMachine::new(&store);
        let owner = machine.create("t", "checks", "owner").unwrap();
        machine
            .transition(
                "t",
                &owner,
                "planning",
                TaskState::Planning,
                None,
                &FoundationGuards,
            )
            .unwrap();
        let c = store.write(|db| {
            db.execute("UPDATE runtime_tasks SET state='EXECUTING',revision=1 WHERE task_id='t'", [])?;
            db.execute("INSERT INTO runtime_nodes (task_id,revision,node_id,role,objective,dependencies_json,scope_json,stage,status,assignment_ref)
                VALUES ('t',1,'test','worker-frontend-dev','test','[]','[]','execution','running','a')", [])?;
            channels::issue_tx(db, "t", &owner, channels::Principal::Worker { assignment: "a" })
        }).unwrap();
        store
            .write(|db| channels::bind_session_tx(db, &c, "fixture-session"))
            .unwrap();
        let i = store
            .read(|db| channels::authenticate(db, &c.channel_id, c.secret(), true))
            .unwrap();
        let dir = store.key().directory().join("t").join(".native-output");
        cortex_core::store::locks::private_directory(dir.parent().unwrap(), true).unwrap();
        cortex_core::store::locks::private_directory(&dir, true).unwrap();
        let mut file =
            cortex_core::store::locks::open_private(&dir.join("lo_fixture.bin"), true, false)
                .unwrap();
        use std::io::Write;
        file.write_all(b"complete output").unwrap();
        file.sync_all().unwrap();
        let hash = crate::native_project::digest(b"complete output");
        let receipt = json!({"tool_call_ref":"native-command:fixture","argv":["npm","test"],
            "cwd":root,"profile":"development","complete":true,"settled":true,"exit_code":0,"failure":null,
            "revision_digest":"c".repeat(64),"large_output_id":"lo_fixture","byte_count":15});
        let set = vec!["ui/**".to_owned()];
        let observed = crate::native_work_set::digest(&root, &set).unwrap();
        store.write(|db|{
            db.execute("INSERT INTO large_outputs VALUES ('lo_fixture','t',?,'terminal',?,'lo_fixture.bin',15,0,0,NULL,NULL,'fixture')",
                (&c.channel_id,&hash))?;
            db.execute("INSERT INTO runtime_requests VALUES ('t','command',?,'command_run','bound',?)",(&c.channel_id,receipt.to_string()))?;
            lifecycle::event_tx(db, "t", "NATIVE_COMMAND_STARTED", json!({"ref":"native-command:fixture"}))?;
            lifecycle::worker_checks::record_work_set_tx(db, "t", "native-command:fixture", "a", &set, &observed, &observed)
        }).unwrap();
        let args = json!({"report":"# Evidence","summary":"checked","checks":[{"name":"tests","outcome":"passed","tool_call_ref":"native-command:fixture"}]});
        let evidence = EvidenceSnapshot {
            project_digest: Some("b".repeat(64)),
            ..Default::default()
        };
        // Another writer's file changes: the work set is unchanged even if a
        // full checkout observation cannot bind a revision.
        std::fs::write(root.join("core/x.rs"), "changed by another task").unwrap();
        let unavailable = EvidenceSnapshot {
            incomplete: true,
            ..Default::default()
        };
        let scoped = validate_result(&store, &c, &i, &args, &unavailable).unwrap();
        assert_eq!(scoped[0]["outcome"], "passed");
        assert_eq!(scoped[0]["revision_binding"]["kind"], "work_set");
        let mut outside_receipt = receipt.clone();
        outside_receipt["profile"] = json!("outside_confirmed");
        store.write(|db| {
            db.execute("UPDATE runtime_requests SET operation='outside_command',result_json=? WHERE request_key='command'",
                [json!({"reply":{"structuredContent":outside_receipt}}).to_string()])?;
            Ok(())
        }).unwrap();
        let outside = validate_result(&store, &c, &i, &args, &unavailable).unwrap();
        assert_eq!(outside[0]["revision_binding"]["kind"], "work_set");
        store.write(|db| {
            db.execute("UPDATE runtime_requests SET operation='command_run',result_json=? WHERE request_key='command'", [receipt.to_string()])?;
            Ok(())
        }).unwrap();
        let mut forged = args.clone();
        forged["checks"][0]["tool_call_ref"] = json!("native-command:missing");
        for has_real_pass in [false, true] {
            if has_real_pass {
                forged["checks"]
                    .as_array_mut()
                    .unwrap()
                    .push(args["checks"][0].clone());
            }
            assert_eq!(
                validate_result(&store, &c, &i, &forged, &unavailable)
                    .unwrap_err()
                    .code(),
                "project_revision_unavailable"
            );
        }
        let items =
            refusal_missing(&store, &c, &i, &forged, "project_revision_unavailable").unwrap();
        assert!(items
            .iter()
            .any(|item| item.contains("native-command:missing")));
        // The runtime-written blocker of a downgraded passed claim is what refuses the
        // result; it must not be presented as a disclosed gap that does not refuse it.
        assert!(
            items.iter().all(|item| !item.contains("disclosed gap")),
            "{items:?}"
        );
        forged["assignment_outcome"] = json!("failed");
        forged["objective_status"] = json!("partial");
        forged["remaining"] = json!(["Verify the unbound check"]);
        forged["blocker"] = json!({"kind":"owner_decision","detail":"Rerunning this command may repeat an external write."});
        let checks = validate_result(&store, &c, &i, &forged, &unavailable).unwrap();
        assert_eq!(checks[0]["outcome"], "unverified");
        assert_eq!(checks[0]["claimed_outcome"], "passed");
        assert_eq!(checks[0]["tool_call_ref"], "native-command:missing");
        assert_eq!(checks[1]["outcome"], "passed");
        let partial = EvidenceSnapshot {
            project_digest: Some("c".repeat(64)),
            cap_reached: true,
            ..Default::default()
        };
        let scoped = validate_result(&store, &c, &i, &args, &partial).unwrap();
        assert_eq!(scoped[0]["revision_binding"]["kind"], "work_set");
        let checks = validate_result(&store, &c, &i, &args, &evidence).unwrap();
        assert_eq!(checks[0]["outcome"], "passed");
        assert_eq!(checks[0]["evidence_strength"], "verified");
        assert_eq!(
            checks[0]["revision_binding"],
            json!({"kind":"work_set","work_set":["ui/**"],"digest":observed})
        );
        // Another assignment's record never binds this one.
        let mut other = i.clone();
        other.assignment = Some("b".into());
        assert_eq!(
            validate_result(&store, &c, &other, &args, &evidence).unwrap()[0]["evidence_gap"],
            "revision_mismatch"
        );
        std::fs::write(root.join("ui/a.ts"), "edited after the run").unwrap();
        assert_eq!(
            validate_result(&store, &c, &i, &args, &evidence).unwrap()[0]["evidence_gap"],
            "revision_mismatch"
        );
        std::fs::write(root.join("ui/a.ts"), "a").unwrap();

        // A legacy inline receipt has no checkout observation. Exercise the
        // new observation gate and the scoped route with separately stored receipts.
        let argv = vec!["bash".into(), "-lc".into(), "npm test > check.log".into()];
        assert!(completion::trivial_command(&argv));
        assert!(crate::native_commands::check_digest(root.clone(), &argv)
            .await
            .is_some());
        assert!(
            crate::native_commands::check_digest(root.clone(), &["ls".into()])
                .await
                .is_none()
        );
        let mut failed = receipt.clone();
        failed["tool_call_ref"] = json!("native-command:inline-failed");
        failed["argv"] = json!(argv);
        failed["exit_code"] = json!(1);
        failed["large_output_id"] = json!("lo_inline_failed");
        failed["revision_digest"] = Value::Null;
        let mut rerun = failed.clone();
        rerun["tool_call_ref"] = json!("native-command:inline-rerun");
        rerun["exit_code"] = json!(0);
        rerun["large_output_id"] = receipt["large_output_id"].clone();
        store.write(|db| {
            db.execute("INSERT INTO large_outputs VALUES ('lo_inline_failed','t',?,'terminal',?,'lo_fixture.bin',15,0,1,NULL,NULL,'fixture')", (&c.channel_id, &hash))?;
            db.execute("INSERT INTO runtime_requests VALUES ('t','inline-failed',?,'command_run','bound',?)", (&c.channel_id, failed.to_string()))?;
            db.execute("INSERT INTO runtime_requests VALUES ('t','inline-rerun',?,'command_run','bound',?)", (&c.channel_id, rerun.to_string()))?;
            lifecycle::event_tx(db, "t", "NATIVE_COMMAND_STARTED", json!({"ref":"native-command:inline-rerun"}))?;
            lifecycle::worker_checks::record_work_set_tx(db, "t", "native-command:inline-rerun", "a", &set, &observed, &observed)
        }).unwrap();
        let mut closure = args.clone();
        closure["checks"] = json!([{"name":"tests","outcome":"failed","tool_call_ref":"native-command:inline-failed"}]);
        let mut cited = closure.clone();
        cited["checks"].as_array_mut().unwrap().push(
            json!({"name":"tests","outcome":"passed","tool_call_ref":"native-command:inline-rerun"})
        );
        assert_eq!(
            validate_result(&store, &c, &i, &cited, &evidence)
                .unwrap_err()
                .code(),
            "open_failed_check"
        );
        let items = refusal_missing(&store, &c, &i, &cited, "open_failed_check").unwrap();
        assert!(items
            .iter()
            .any(|item| item.contains("submit only the failed check")));
        let history = validate_result(&store, &c, &i, &closure, &unavailable).unwrap();
        assert_eq!(history.len(), 1);
        assert_eq!(history[0]["outcome"], "failed");
        assert_eq!(history[0]["closed_by"], "native-command:inline-rerun");
        assert_eq!(history[0]["rerun_binding"], checks[0]["revision_binding"]);
        assert!(history[0]["revision_binding"].is_null());
        store
            .read(|db| {
                let mut runs = lifecycle::worker_checks::load_runs(db, "t", &c.channel_id)?;
                for run in &mut runs {
                    // Both observations above already checked the retained output.
                    run.output_verified = true;
                }
                lifecycle::worker_checks::accept_recorded_bindings(db, "t", &history, &mut runs)?;
                let reevaluated = lifecycle::worker_checks::evaluate(&history, &runs, None)?;
                assert_eq!(reevaluated, history);
                Ok(())
            })
            .unwrap();

        // A change inside the work set after the run unbinds it.
        std::fs::write(root.join("ui/a.ts"), "edited after the run").unwrap();
        assert_eq!(
            validate_result(&store, &c, &i, &closure, &evidence)
                .unwrap_err()
                .code(),
            "open_failed_check"
        );
        // Omitting the presented failure and citing an unrelated direct test
        // does not hide the now-unbound inline failure either.
        assert_eq!(
            validate_result(&store, &c, &i, &args, &evidence)
                .unwrap_err()
                .code(),
            "open_failed_check"
        );
        drop(store);
        std::fs::remove_dir_all(root).unwrap();
    }
}
/// A value is a report id only when it is exactly `r_` plus twelve lowercase
/// hexadecimal digits. Anything else, including prose that merely starts with
/// `r_` or has surrounding whitespace, is inline report text.
/// Content refusals of `result_submit` that the worker can correct and submit again.
/// Authority and identity refusals are not among them; they stay opaque to the engine.
pub(super) fn correctable(code: &str) -> bool {
    matches!(
        code,
        "worker_dependency_result_pending"
            | "command_not_settled"
            | "shared_conflict_submission_required"
            | "project_revision_unavailable"
            | "failed_check_repair_required"
            | "open_failed_check"
            | "omitted_failed_check"
            | "check_blocker_required"
            | "invalid_native_result"
            | "native_inline_report_required"
            | "inline_report_contains_draft_marker"
            | "native_summary_required"
            | "invalid_publication"
            | "invalid_check_retraction"
            | "invalid_check_supersession"
            | "invalid_replacement_proposal"
            | "replacement_checkout_binding_required"
            | "invalid_replacement_decision"
            | "replacement_decision_reviewer_required"
            | "replacement_decision_duplicate"
            | "replacement_decision_not_bound"
            | "replacement_review_pending"
            | "replacement_review_rejected"
            | "result_report_not_owned"
            | "deliverable_output_missing"
            | "deliverable_output_duplicate"
            | "deliverable_output_wrong_node"
            | "request_key_reused"
            | "invalid_arguments"
            | "draft_guidance_remaining"
            | "report_sections_missing"
            | "required_reports_unread"
            | "review_project_revision_changed"
            | "review_project_revision_unstable"
            | "review_resubmit_required"
            | "review_predecessor_reports_required"
            | "review_coverage_unfinished"
            | "review_file_coverage_required"
            | "review_block_findings_required"
            | "review_findings_scope"
            | "review_findings_reference"
            | "sprint_review_findings_required"
            | "review_not_covered_required"
            | "review_private_handoff_check_invalid"
            | "assignment_blocker_required"
            | "tool_blocker_evidence_required"
            | "capability_blocker_unobserved"
            | "objective_partial_blocker_required"
            | "review_goal_coverage_required"
    )
}
/// The report text a submission names: the inline Markdown, or the complete body of
/// a report published in this task (read page by page). `None` when the id names no
/// report of this task; ownership is refused later with `result_report_not_owned`.
fn submitted_report(store: &Store, i: &Identity, args: &Value) -> CoreResult<Option<String>> {
    let report = text(args, "report")?;
    if !is_report_id(report) {
        return Ok(Some(report.to_owned()));
    }
    // Only this principal's own publication is read, exactly as the result binds it.
    let owned: bool = store.read(|db| {
        Ok(db.query_row(
            "SELECT EXISTS(SELECT 1 FROM reports r JOIN drafts d ON d.published_report_id=r.id
             WHERE r.id=? AND r.task_id=? AND d.owner_thread_id=? AND r.kind='report')",
            (report, &i.task, &i.principal),
            |r| r.get(0),
        )?)
    })?;
    if !owned {
        return Err(CoreError::Refused("result_report_not_owned"));
    }
    let publisher = Publisher::new(store);
    let (mut body, mut cursor) = (String::new(), None::<String>);
    for _ in 0..256 {
        let page = match publisher.read_report(&i.task, report, cursor.as_deref(), 4000) {
            Ok(page) => page,
            Err(e) if e.code() == "not_found" => return Ok(None),
            Err(e) => return Err(e),
        };
        body.push_str(&page.markdown);
        match page.next_cursor {
            Some(next) => cursor = Some(next),
            None => return Ok(Some(body)),
        }
    }
    Ok(Some(body))
}
/// The required report sections this submission lacks, in template order.
pub(super) fn missing_sections(store: &Store, i: &Identity, args: &Value) -> Vec<String> {
    match submitted_report(store, i, args) {
        Ok(Some(report)) => cortex_core::assignment_brief::missing_sections(
            &report,
            i.profile.as_deref().unwrap_or(""),
            i.stage.as_deref().unwrap_or("execution"),
        ),
        _ => Vec::new(),
    }
}
/// Presence check of the runtime-selected template's required `##` sections. A report
/// lacking one is refused (correctable) up to `STRUCTURE_REFUSALS` times per attempt;
/// after that it is accepted and the result carries `REPORT_STRUCTURE_INCOMPLETE`.
fn report_structure(store: &Store, i: &Identity, args: &Value) -> CoreResult<Option<Value>> {
    use cortex_core::assignment_brief::{
        SECTIONS_MISSING, STRUCTURE_INCOMPLETE, STRUCTURE_REFUSALS,
    };
    let missing = missing_sections(store, i, args);
    if missing.is_empty() {
        return Ok(None);
    }
    let refused: i64 = store.read(|db| {
        Ok(db.query_row(
            "SELECT count(*) FROM runtime_events WHERE task_id=? AND type='WORKER_RESULT_REFUSED'
             AND json_extract(payload_json,'$.attempt')=? AND json_extract(payload_json,'$.code')=?",
            (&i.task, &i.attempt, SECTIONS_MISSING),
            |r| r.get(0),
        )?)
    })?;
    if refused < STRUCTURE_REFUSALS {
        return Err(CoreError::Refused(SECTIONS_MISSING));
    }
    Ok(Some(
        json!({"status":STRUCTURE_INCOMPLETE,"missing":missing,"refusals":refused}),
    ))
}
/// The `open_failed_check` correction. A planned test-first baseline is established
/// through the runtime's assertion helper, never by a raw nonzero run.
fn open_failed_check_hint() -> String {
    let helper = cortex_core::assignment_brief::baseline_guidance()["usage"]
        .as_str()
        .unwrap_or(cortex_core::assignment_brief::BASELINE_HELPER)
        .to_owned();
    format!("The listed checks are open. Inspect their receipts first. Only the commands you cite are checks. If a nonzero exit is a cited check's asserted success (pgrep or a search that must find nothing exits 1), cite that receipt as passed with expected_exit_code set to the status; the runtime verifies it against the receipt. A teardown or diagnostic step that is not a check (for example an emulator killed by a signal while shutting down after the cited checks ran) is cited as unverified with a blocker naming the residual risk, or left uncited and described in the report. If the receipt proves a safe local repair, you may rerun the exact command under the same accepted scope. Do not blindly repeat opaque shells or commands with unknown external effects (including an HTTP conflict): retain the original failed receipt and submit assignment_outcome failed with blocker.kind and a concrete blocker.detail when safe repair is not established. A replacement must have its own receipt and must never be reported as a pass for the original check. For partial work, set objective_status partial and name the unfinished parts in remaining. If the failure is the planned test-first baseline (your assignment asks you to show a regression failing before the fix; the plan node has test_first_baseline), the raw nonzero run is not the baseline's check: run the same test through the runtime's assertion helper, `{helper}`, naming the expected failing test and failure text with --match (and the exact status with --exit); it keeps the output and exits 0 only when the run failed as named, and it exits nonzero when the test passes or fails differently. Run the helper directly and cite its passing receipt as the baseline check. The source fix and the later passing regression stay with the dependent nodes.")
}
/// The worker-facing reply to a correctable refusal: its code and what to change.
/// Nothing was recorded or published; the channel stays active.
/// `missing` names the exact missing sections for `report_sections_missing`.
pub(super) fn refusal_reply_with(code: &str, missing: Option<Vec<String>>) -> Value {
    submission_refusal(code, missing, false)
}

pub(super) fn submission_refusal(
    code: &str,
    missing: Option<Vec<String>>,
    reviewer: bool,
) -> Value {
    let open_failed_hint;
    let hint = match code {
        "open_failed_check" if reviewer => "The listed checks are open. Inspect the receipts and retain each unresolved failed check with its tool_call_ref. Do not repeat commands with unknown external effects. An unresolved failure prevents APPROVE. For a confirmed defect use REQUEST_CHANGES or BLOCK with findings. For genuinely inaccessible coverage use INCOMPLETE with not_covered entries naming item, reason and blocker.",
        "project_revision_unavailable" if reviewer => "The listed checks lack a current checkout or work-set binding. Keep the receipt and cite the check as unverified with a concrete blocker and its exact project-relative scope. Do not rerun it merely to obtain a new receipt. If required coverage remains inaccessible, use verdict INCOMPLETE and list each gap in not_covered with item, reason and blocker.",
        "open_failed_check" => {
            open_failed_hint = open_failed_check_hint();
            open_failed_hint.as_str()
        }
        "deliverable_output_missing" => "Publish every output assigned to this node in one write_report call, then submit that report_id. See sprint_deliverables.produces in the assignment. If publication is genuinely blocked, submit an inline failed result with its blocker.",
        "deliverable_output_duplicate" => "Keep one artifact for each assigned name and version and retry publication on this assignment.",
        "deliverable_output_wrong_node" => "Publish only this node's assigned outputs. Compare each artifact name, version and kind with sprint_deliverables.produces in the assignment.",
        "worker_dependency_result_pending" => "Continue independent work. If the dependency blocks all remaining work, checkpoint it and end the turn. Use the delivered producer result before claiming success.",
        "command_not_settled" => "The listed commands have no final receipt. For a supervised command still running, use command_wait with its reference and a fresh request_key for the wait. End the turn if the reply is waiting. Inspect its terminal receipt before claiming success. If its outcome cannot be established safely within your authority, submit assignment_outcome failed with blocker.kind and a concrete blocker.detail.",
        "project_revision_unavailable" => "The listed checks lack an exact current checkout or work-set binding. The missing entries name the real checks and their retained scope; do not rerun the same command merely to obtain a new receipt. Keep the original receipt, cite the affected check as unverified, and name its exact project-relative scope. If no safe scoped repair exists, submit assignment_outcome failed with the concrete blocker. For partial work, add objective_status partial and list the unfinished parts in remaining.",
        "draft_guidance_remaining" => "The report still contains a report template's guidance comment line (<!-- ... -->). Replace it with the content it asks for.",
        "report_sections_missing" => "Add the sections listed in missing as level-two headings with their exact English text. Keep the rest of the report and use a fresh request_key for the corrected submission.",
        "review_project_revision_changed" => "The project changed while you reviewed it; the review is now bound to the current state. Re-read what changed, then submit with a fresh request_key.",
        "review_project_revision_unstable" => "The project kept changing during the review. Once it settles, submit with a fresh request_key to rebind the review, then re-read the changed files. An ordinary project review can return the blocker to the coordinator now: use a fresh request_key, verdict INCOMPLETE and not_covered entries with the item, blocker other_role_work and a reason describing the checkout changes. Use empty checks and omit findings, goal coverage and replacement decisions.",
        "review_resubmit_required" => "This request_key belongs to a refused submission of this review. Submit again with a fresh request_key.",
        "required_reports_unread" => "The runtime delivers each whole required report as a digest that counts as read, so a whole report is listed only when its digest was not delivered or an essential section it names is unread: for an essential section (digest_essential) use start for the listed missing character ranges and read through their exclusive ends; otherwise (no digest receipt) read the exact report_id from the beginning and follow each returned next_cursor to the end. For each required section, use start for the listed missing character ranges and read through their exclusive ends. Then submit again. If the exact report is unavailable, tell the coordinator what is blocked.",
        "review_predecessor_reports_required" => "Assess any inline_reads pages. For each unfinished required report use direct read_report calls. Pass the last delivered next_cursor as cursor or recover it from the first read_capsule page with review_coverage=true. If no page was read, start with report_id. Follow next_cursor to the end before resubmitting.",
        "review_coverage_unfinished" => "Review each reachable item in missing before resubmitting. For genuine blockers use verdict INCOMPLETE and list each remaining item in not_covered with item, reason and a valid blocker. If no gaps remain, omit not_covered and choose the verdict supported by the evidence.",
        "review_file_coverage_required" => "Assess any inline_reads pages, which count as read. Pass each inline_reads.next_reads entry directly to project_read. For remaining paths in missing, check read_capsule with review_coverage=true and follow next_cursor as coverage_cursor. Read current required files or their specified review_lines. Continue with next_offset and next_column until covered. Resubmit after covering all reachable parts. Only genuine blockers belong in INCOMPLETE with not_covered entries naming item, reason and blocker.",
        "review_block_findings_required" => "A BLOCK must name each confirmed problem in findings. Name them, or finish the review and choose the verdict your evidence supports.",
        "review_findings_reference" => "Correct the listed finding details and submit again in this review session. Use an exact execution node, recorded repair, or key or member id from the sprint proposal being reviewed. For type=evidence choose a current node in evidence_finding_targets, use files=[], cross_cutting=false, and a specific request in fix. Describe unfinished goals in the report. When missing work prevents review, submit INCOMPLETE with not_covered, its actual blocker, and reason. A report_ref or check_id must belong to that node. File repairs require safe project-relative paths.",
        "sprint_review_findings_required" => "A sprint proposal review requesting changes needs at least one finding. Name the affected plan key or revision member id and describe the concrete fix. Use an empty files list for a finding about the proposal alone. If you found no problem requiring changes, use the verdict your evidence supports.",
        "review_findings_scope" => "Use an exact current execution node for an executed-work finding. Ordinary repair findings must list safe project-relative repair targets in files; supporting paths go in evidence_files and do not widen repair scope. For a finding that only records execution evidence and must not create a repair, set type to evidence, keep the current node, and files may be []. Consult repair_scopes in the review packet; do not use a historical or proposal-only node for execution evidence. A real defect in a file that no current repair node covers stays a structured finding: keep its node, files and fix and set cross_cutting to true so the runtime retains it complete and asks the coordinator to replan its repair. Never drop it from findings or keep it only in the summary; the runtime carries a refused repair finding forward if a resubmission omits it.",
        "review_not_covered_required" => "not_covered goes with verdict INCOMPLETE only, and INCOMPLETE needs at least one not_covered part with its blocker.",
        "review_private_handoff_check_invalid" => "Use check_id only once, for the matching private_handoff_review ID in the review packet. Use its ID as item and tool_unavailable as blocker. Report every unread file separately.",
        "assignment_blocker_required" => "A failed assignment needs blocker: the dead end (kind and concrete detail) you cannot clear within your role and permissions. If you can still finish the work, finish it and submit the completed result instead.",
        "tool_blocker_evidence_required" => "For tool_unavailable, name the exact tool, operation or host capability in blocker.capability. In blocker.detail, describe how you observed its absence or the refusal it returned, and why you cannot proceed with the tools you have. If the remaining work is still possible, continue in this session.",
        "capability_blocker_unobserved" => "Nothing ended this assignment. The runtime observed no failed tool call, refusal, denied permission, failed command or resource wait in this attempt. Continue independent work while your tools are available. If delivery was uncertain, reconcile the recorded outcome before any retry. Do not repeat an unresolved effect. For a confirmed failure that prevents completion, identify the capability in blocker.capability and the exact call and error in blocker.detail.",
        "objective_partial_blocker_required" => "objective_status partial (with the undone parts in remaining) is accepted only at a dead end, as assignment_outcome failed with its blocker. Finish the remaining parts listed in missing in this session and submit objective_status complete; only a part you genuinely cannot do goes back as a failed assignment.",
        "review_goal_coverage_required" => "Answer each applicable outcome ID exactly once in goal_coverage. Use only the scoped outcome ID for a single-outcome review. Mark delivered true only for work that meets the stated goal and false for deferred work. Re-reviews requesting changes solely for late findings also count as approvals.",
        "invalid_replacement_proposal" => "A replacement proposal must name one criterion, a distinct verified exit-0 receipt on the current checkout, and a concrete reason. The runtime keeps the original failed evidence; correct the proposal or submit assignment_outcome failed with a blocker. Only the independent reviewer can decide equivalence.",
        "replacement_checkout_binding_required" => "The passing receipt is verified for a work set. A replacement needs a current whole-checkout receipt. Use an authorized whole-checkout verification route if available. Otherwise remove the replacement proposal, retain both check receipts, and submit assignment_outcome failed with a concrete blocker for the required checkout verification.",
        "failed_check_repair_required" => "A project check failed. Repair the cause in your scope and rerun only when the receipt establishes that the exact command is safe and has no unknown external effect. Otherwise retain the current failed receipt and submit assignment_outcome failed with a concrete blocker. Never turn an opaque or externally-conflicted command into passed evidence.",
        "omitted_failed_check" => "A failed check run that an earlier submission cited is missing (each is named in missing by its tool_call_ref). Cite each again as a failed check; a verified exact passing rerun cited as passed under the same name closes it. At a genuine dead end, submit assignment_outcome \"failed\" with its blocker.",
        "check_blocker_required" => "Give each listed not_run or unverified check a concrete blocker. At a dead end, submit assignment_outcome failed with a blocker describing why this attempt cannot proceed safely.",
        "inline_report_contains_draft_marker" => "Remove the Cortex draft ID header and submit the complete Markdown, or supply the exact report_id of a report published by this attempt.",
        "native_inline_report_required" => "The report must be the complete Markdown report, or the exact report_id of a report published by this attempt.",
        "native_summary_required" => "The summary must not be empty.",
        "invalid_publication" => "The report title must be 1 to 200 characters.",
        "invalid_check_retraction" if reviewer => "Remove invocation_error. For REQUEST_CHANGES, retain the original failed check with its own tool_call_ref and list the corrected invocation as a separate check with a distinct name and its own receipt. A passed outcome requires verified evidence for that invocation. Explain the changed expectation and keep each actionable finding in findings. The original remains failed. Required checks and any claim about expected behavior need their own supporting evidence.",
        "invalid_check_retraction" | "invalid_check_supersession" => "The cited correction is not eligible. It applies only to a failed check whose run is a mistaken invocation of your own (a standalone python/python3 -c probe for invocation_error, or a mistyped command line for command_correction), when corrected_by is the tool_call_ref of a passed check with exactly the same name, cited by no other correction, whose run is the same operation, cwd and profile, came later in this attempt and whose argv is a recognised correction of the failed one, with no other later unresolved or failed run of the failed command. A genuine nonzero observation is a real failed check: retain its receipt. Repeat it only when its effects are known and safe; otherwise submit assignment_outcome \"failed\" with a concrete blocker. A separate replacement never passes the original check.",
        "result_report_not_owned" => "The report_id must name a report this attempt published.",
        "request_key_reused" => "Use a new request_key.",
        "shared_conflict_submission_required" => "Submit the exact resolved files through shared_conflict_submit before publishing a successful result.",
        "replacement_decision_reviewer_required" => "Remove replacement_decisions. Only the assigned code reviewer may decide the proposed replacements.",
        "invalid_replacement_decision" | "replacement_decision_duplicate" | "replacement_decision_not_bound" =>
            "Use each replacement tuple from this review packet once. Include your decision and the evidence for it.",
        "replacement_review_pending" =>
            "Review the original and corrected runs for each pending criterion before approving. Record what you could assess and use INCOMPLETE for evidence you could not verify.",
        "replacement_review_rejected" =>
            "Your decision rejects evidence for a criterion. Submit the finding and a verdict consistent with that decision.",
        "invalid_arguments" | "invalid_native_result" => "Use tools_discover with name result_submit on this channel. Check the required fields and checks item schema. Pass the complete Markdown or the exact report_id returned by write_report as the string in report.",
        _ => "",
    };
    let mut value = json!({"code":code,"recorded":false,"hint":hint,
        "message":format!("No result was recorded ({code}). {hint} Correct the result and submit it again.")});
    let field = match code {
        "draft_guidance_remaining"
        | "report_sections_missing"
        | "native_inline_report_required"
        | "inline_report_contains_draft_marker"
        | "result_report_not_owned" => Some("report"),
        "review_project_revision_changed"
        | "review_project_revision_unstable"
        | "review_resubmit_required"
        | "request_key_reused" => Some("request_key"),
        "review_coverage_unfinished"
        | "review_not_covered_required"
        | "review_private_handoff_check_invalid" => Some("not_covered"),
        "review_block_findings_required" => Some("findings"),
        "review_findings_scope"
        | "review_findings_reference"
        | "sprint_review_findings_required" => Some("findings"),
        "assignment_blocker_required" => Some("blocker"),
        "tool_blocker_evidence_required" => Some("blocker.capability"),
        "capability_blocker_unobserved" => Some("blocker"),
        "objective_partial_blocker_required" => Some("objective_status"),
        "review_goal_coverage_required" => Some("goal_coverage"),
        "invalid_replacement_decision"
        | "replacement_decision_duplicate"
        | "replacement_decision_reviewer_required"
        | "replacement_decision_not_bound"
        | "replacement_review_pending"
        | "replacement_review_rejected" => Some("replacement_decisions"),
        "native_summary_required" => Some("summary"),
        "invalid_publication" => Some("report_title"),
        "open_failed_check"
        | "project_revision_unavailable"
        | "command_not_settled"
        | "omitted_failed_check"
        | "check_blocker_required"
        | "failed_check_repair_required"
        | "invalid_check_retraction"
        | "invalid_check_supersession"
        | "invalid_replacement_proposal" => Some("checks"),
        _ => None,
    };
    let field = if code == "replacement_checkout_binding_required" {
        value["actual_binding"] = json!("work_set");
        value["required_binding"] = json!("checkout");
        missing
            .as_ref()
            .and_then(|items| items.first())
            .map(String::as_str)
    } else {
        field
    };
    if let Some(field) = field {
        value["field"] = json!(field);
    }
    if let Some(missing) = missing.filter(|m| !m.is_empty()) {
        value["missing"] = json!(missing);
    }
    json!({"content":[{"type":"text","text":value.to_string()}],"structuredContent":value,"isError":true})
}
/// Retains why an authenticated worker's `result_submit` was refused: the refusal
/// code with the attempt binding and the outstanding items it named (paths, report
/// ids or part names), never arguments, report text or check output.
pub(super) fn record_refusal(
    store: &Store,
    c: &Credential,
    i: &Identity,
    code: &str,
    missing: Option<&[String]>,
    superseded_commands: &[String],
) -> CoreResult<()> {
    store.write(|db| {
        let mut detail=json!({"channel_id":c.channel_id,"attempt":i.attempt,"assignment_ref":i.assignment,"code":code});
        if let Some(missing) = missing.filter(|m| !m.is_empty()) {
            detail["missing"] = json!(missing.iter().take(32).collect::<Vec<_>>());
        }
        if code == "required_reports_unread" && i.stage.as_deref() == Some("execution") {
            let gaps = required_report_preflight(store, db, &c.channel_id, i)?;
            if let Some(digest) = coverage_digest(&gaps)? {
                detail["coverage_digest"] = json!(digest);
            }
        }
        if code == "review_findings_scope" {
            let refused = review_carry::take(&c.channel_id);
            if !refused.is_empty() {
                detail["refused_findings"] = json!(refused);
            }
        }
        if code == "command_not_settled" {
            let pending = pending_commands(db, &i.task, &c.channel_id, superseded_commands)?;
            detail["command_refs"] = json!(pending.iter().take(REFUSAL_ITEM_LIMIT)
                .filter_map(|reference| reference.as_deref()).collect::<Vec<_>>());
            if pending.len() > REFUSAL_ITEM_LIMIT {
                detail["command_refs_truncated"] = json!(true);
            }
        }
        lifecycle::event_tx(db,&i.task,"WORKER_RESULT_REFUSED",detail)?;
        Ok(())
    })
}
fn is_report_id(value: &str) -> bool {
    value.strip_prefix("r_").is_some_and(|tail| {
        tail.len() == 12 && tail.bytes().all(|c| matches!(c, b'0'..=b'9' | b'a'..=b'f'))
    })
}
#[cfg(test)]
mod report_id_tests {
    use super::is_report_id;
    #[test]
    fn only_exact_ids_are_report_references() {
        assert!(is_report_id("r_0123456789ab"));
        for inline in [
            "r_check passed after the fix",
            "r_0123456789ab and notes",
            "r_0123456789ab\n",
            " r_0123456789ab",
            "r_0123456789AB",
            "r_0123456789a",
            "r_0123456789abc",
            "r_",
            "r_regression analysis\n\nDetails follow.",
            "# Report",
        ] {
            assert!(!is_report_id(inline), "{inline:?}");
        }
    }
}
fn title(args: &Value) -> CoreResult<&str> {
    if let Some(title) = args["report_title"].as_str() {
        return Ok(title);
    }
    Ok(text(args, "report")?
        .lines()
        .find_map(|line| line.strip_prefix("# "))
        .unwrap_or("Native worker report"))
}
/// Capture the runtime events in one read snapshot. The slow part runs after
/// that snapshot closes, before the submission enters the project writer.
#[derive(PartialEq)]
pub(super) struct ReviewInput {
    start: Option<(i64, String)>,
    packet: Option<(i64, String)>,
    paths: Option<Vec<String>>,
    base: Option<String>,
    receipt_matches: bool,
}

impl ReviewInput {
    pub(super) fn read(
        db: &rusqlite::Connection,
        task: &str,
        assignment: &str,
    ) -> CoreResult<Self> {
        use rusqlite::OptionalExtension;
        let latest = |kind: &str| -> CoreResult<Option<(i64, String)>> {
            Ok(db
                .query_row(
                    "SELECT id,payload_json FROM runtime_events WHERE task_id=? AND type=?
                 AND json_extract(payload_json,'$.assignment_ref')=? ORDER BY id DESC LIMIT 1",
                    (task, kind, assignment),
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?)
        };
        let start = latest("REVIEW_STARTED")?;
        let packet = latest("REVIEW_PACKET")?;
        let base = match &packet {
            Some((_, raw)) => crate::native_project::review_base(
                db,
                task,
                &serde_json::from_str::<Value>(raw)?["packet"],
            )?,
            None => None,
        };
        let receipt_matches = match &start {
            Some((_, raw)) => cortex_core::workspace::worktrees::receipt_matches(
                db,
                task,
                &serde_json::from_str::<Value>(raw)?,
                true,
            )?,
            None => false,
        };
        Ok(Self {
            start,
            packet,
            paths: completion::review_bound_files(db, task, assignment)?,
            base,
            receipt_matches,
        })
    }

    pub(super) fn prepare(
        self,
        root: std::path::PathBuf,
        project_digest: Option<String>,
    ) -> CoreResult<PreparedReview> {
        use crate::native_project::{open_project_root, review_identity};
        use std::os::unix::fs::MetadataExt;
        let folder = open_project_root(&root)?;
        let directory = folder.metadata()?;
        let mut versions = std::collections::BTreeMap::new();
        let mut observation = EvidenceSnapshot::default();
        let digest = if let Some(paths) = &self.paths {
            for path in paths {
                versions.insert(path.clone(), review_identity(&folder, path)?);
            }
            observation.task_files =
                crate::native_change_set::identify(&root, paths.iter().cloned().collect());
            Some(completion::task_files_digest(paths, &observation)?)
        } else {
            project_digest
        };
        // This is only an optimization. Core decides whether to rebind in
        // preflight_result_tx, and an unprepared refresh fails closed.
        let mut refresh = None;
        if let (Some((bound, start)), Some((recorded, raw))) = (&self.start, &self.packet) {
            let start: Value = serde_json::from_str(start)?;
            let pending = bound > recorded && start["rebind"].is_number();
            if pending
                || !self.receipt_matches
                || start["revision_digest"].as_str() != digest.as_deref()
            {
                let mut event: Value = serde_json::from_str(raw)?;
                for path in event["packet"]["changed_files"]["files"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|file| file["path"].as_str())
                {
                    if !versions.contains_key(path) {
                        versions.insert(path.to_owned(), review_identity(&folder, path)?);
                    }
                }
                let bytes = crate::native_project::rebound_review_lines(
                    &root,
                    self.base.as_deref(),
                    &mut event["packet"],
                )
                .map_err(|_| CoreError::Refused("review_revision_unavailable"))?;
                refresh = Some((event, bytes));
            }
        }
        Ok(PreparedReview {
            input: self,
            root,
            directory: (directory.dev(), directory.ino()),
            versions,
            files: observation.task_files,
            refresh,
        })
    }
}

pub(super) struct PreparedReview {
    input: ReviewInput,
    root: std::path::PathBuf,
    directory: (u64, u64),
    versions: std::collections::BTreeMap<String, Option<[u64; 8]>>,
    files: std::collections::BTreeMap<String, String>,
    refresh: Option<(Value, Option<usize>)>,
}

impl PreparedReview {
    fn verify(&self, db: &rusqlite::Connection, task: &str, assignment: &str) -> CoreResult<()> {
        use std::os::unix::fs::MetadataExt;
        let folder = crate::native_project::open_project_root(&self.root)?;
        let directory = folder.metadata()?;
        if self.input != ReviewInput::read(db, task, assignment)?
            || self.directory != (directory.dev(), directory.ino())
            || self.versions.iter().any(|(path, version)| {
                crate::native_project::review_identity(&folder, path)
                    .ok()
                    .as_ref()
                    != Some(version)
            })
        {
            return Err(CoreError::Refused("review_revision_unavailable"));
        }
        Ok(())
    }
}

/// A rebind must publish a matching packet atomically. Never reuse the
/// previous packet's file hashes, line ranges or coverage obligations.
fn refresh_rebound_review_packet_tx(
    db: &rusqlite::Transaction<'_>,
    prepared: &PreparedReview,
    task: &str,
    assignment: &str,
) -> CoreResult<bool> {
    let (Some((bound, started)), Some((recorded, _))) = (
        ReviewInput::read(db, task, assignment)?.start,
        &prepared.input.packet,
    ) else {
        return Ok(false);
    };
    if bound <= *recorded || !serde_json::from_str::<Value>(&started)?["rebind"].is_number() {
        return Ok(false);
    }
    let (mut event, bytes) = prepared
        .refresh
        .clone()
        .ok_or(CoreError::Refused("review_revision_unavailable"))?;
    if event["packet"]["review_strategy"].is_object() {
        let risk = cortex_core::strategy::review_strategy(db, task, &mut event["packet"], bytes)?;
        lifecycle::review::escalate_for_observed_risk_tx(db, task, risk)?;
    }
    lifecycle::completion::mark_reviewed_before(db, task, assignment, &mut event["packet"])?;
    event["refreshed_from"] = json!(recorded);
    crate::native_command_credential::PublicationGuard::load(&prepared.root)?.check(&event)?;
    lifecycle::event_tx(db, task, "REVIEW_PACKET", event)?;
    Ok(true)
}
fn review_revision_refusal(
    db: &rusqlite::Transaction<'_>,
    prepared: &PreparedReview,
    task: &str,
    assignment: &str,
    key: &str,
    evidence: &mut EvidenceSnapshot,
) -> CoreResult<Option<CoreError>> {
    prepared.verify(db, task, assignment)?;
    if prepared.input.paths.is_some() {
        evidence.task_files.clone_from(&prepared.files);
    }
    let refusal = lifecycle::review::preflight_result_tx(db, task, assignment, key, evidence)?;
    if refresh_rebound_review_packet_tx(db, prepared, task, assignment)? && refusal.is_none() {
        // A pending refresh changed the coverage contract. Validate again
        // against the newly published packet on a fresh submission.
        return Ok(Some(CoreError::Refused("review_resubmit_required")));
    }
    Ok(refusal.map(|r| {
        CoreError::Refused(match r["error"].as_str() {
            Some("review_project_revision_changed") => "review_project_revision_changed",
            Some("review_project_revision_unstable") => "review_project_revision_unstable",
            _ => "review_resubmit_required",
        })
    }))
}

/// The same correctable refusal (same code, same named items) at most this many
/// times in one attempt. At the limit a disclosable refusal is recorded with its
/// items as `unverified` runtime limits, and a failed-check refusal as a failed
/// assignment (or, for a review, an INCOMPLETE verdict) whose blocker is the open
/// check, never as a pass. Stricter per-code bounds stay: report sections and
/// changed-file coverage (2). The limit is 2: the second identical refusal is not
/// repeated but recorded or returned to the coordinator with its reason.
pub(super) const SAME_REFUSAL_LIMIT: usize = 2;
const REVIEW_FINDINGS_SCOPE_LIMIT: usize = 2;

fn refusal_limit(code: &str) -> usize {
    if code == "review_findings_scope" {
        REVIEW_FINDINGS_SCOPE_LIMIT
    } else {
        SAME_REFUSAL_LIMIT
    }
}
/// Refusals that name a failed check the worker could not close.
const FAILED_CHECK_CODES: [&str; 6] = [
    "open_failed_check",
    "omitted_failed_check",
    "failed_check_repair_required",
    "invalid_check_retraction",
    "invalid_check_supersession",
    "invalid_replacement_proposal",
];
fn copy_evidence(e: &EvidenceSnapshot) -> EvidenceSnapshot {
    EvidenceSnapshot {
        checkout_evidence: e.checkout_evidence.clone(),
        review_checkout_evidence: e.review_checkout_evidence.clone(),
        project_digest: e.project_digest.clone(),
        ignored_digest: e.ignored_digest.clone(),
        head: e.head.clone(),
        metadata_only: e.metadata_only,
        cap_reached: e.cap_reached,
        incomplete: e.incomplete,
        artifacts: e.artifacts.clone(),
        workers: e.workers.clone(),
        task_files: e.task_files.clone(),
        verification_files: e.verification_files.clone(),
    }
}
#[cfg(test)]
pub(super) fn submit(
    store: &Store,
    credential: &Credential,
    expected: &Identity,
    args: &Value,
    evidence: EvidenceSnapshot,
    superseded_commands: &[String],
) -> CoreResult<Value> {
    let review = if expected.stage.as_deref() == Some("review") {
        let binding = crate::native_project::checkout_binding(store, expected)?;
        let root = binding
            .as_ref()
            .and_then(|b| b["root"].as_str())
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| store.key().checkout_root().to_path_buf());
        let assignment = expected
            .assignment
            .as_deref()
            .ok_or(CoreError::Refused("worker_required"))?;
        Some(
            store
                .read(|db| ReviewInput::read(db, &expected.task, assignment))?
                .prepare(root, evidence.project_digest.clone()),
        )
    } else {
        None
    };
    submit_prepared(
        store,
        credential,
        expected,
        args,
        evidence,
        superseded_commands,
        review.as_ref(),
    )
}

/// Only called after schema validation, on the serial writer lane. A correctable
/// refusal that already repeated identically ([`SAME_REFUSAL_LIMIT`]) is relieved
/// once ([`relieve`]): the submission is recorded with what stays open disclosed,
/// and `LOOP_BROKEN` names the loop. Every other outcome is the submission's own.
pub(super) fn submit_prepared(
    store: &Store,
    credential: &Credential,
    expected: &Identity,
    args: &Value,
    evidence: EvidenceSnapshot,
    superseded_commands: &[String],
    review: Option<&CoreResult<PreparedReview>>,
) -> CoreResult<Value> {
    let spare = copy_evidence(&evidence);
    let first = submit_once(
        store,
        credential,
        expected,
        args,
        evidence,
        &Relief::default(),
        superseded_commands,
        review,
    );
    let code = match &first {
        Err(error) if correctable(error.code()) => error.code(),
        _ => return first,
    };
    let Ok(Some((relieved, relief, action, missing))) =
        relieve(store, credential, expected, args, code)
    else {
        return first;
    };
    // The relieved submission is recorded instead of the refusal: drop its stash.
    let _ = review_carry::take(&credential.channel_id);
    let outcome = submit_once(
        store,
        credential,
        expected,
        &relieved,
        spare,
        &relief,
        superseded_commands,
        review,
    );
    if outcome.is_ok() {
        let attempt = expected.attempt.clone();
        let _ = store.write(|db| {
            let node: Option<String> = expected
                .assignment
                .as_deref()
                .map(|a| {
                    db.query_row(
                        "SELECT node_id FROM runtime_nodes WHERE task_id=? AND assignment_ref=?",
                        (&expected.task, a),
                        |r| r.get(0),
                    )
                })
                .transpose()
                .unwrap_or(None);
            let mut items = missing.clone();
            items.sort();
            let subject = format!("{code}|{}", items.join("|"));
            lifecycle::event_tx(
                db,
                &expected.task,
                "LOOP_BROKEN",
                json!({"key":cortex_core::scheduler::retry::loop_key("result_refusal",node.as_deref().unwrap_or(""),&subject),
                    "kind":"result_refusal","node":node,"attempt":attempt,"code":code,"count":refusal_limit(code),
                    "action":action,"limits":relief.limits,"missing":missing.iter().take(32).collect::<Vec<_>>()}),
            )?;
            Ok(())
        });
    }
    outcome
}
fn check_commands(
    store: &Store,
    credential: &Credential,
    i: &Identity,
    checks: &[Value],
    superseded_commands: &[String],
) -> CoreResult<()> {
    // An uncited live command is superseded after the result commits. A
    // cited command must settle before its receipt can substantiate a check.
    let pending = store
        .read(|db| pending_commands(db, &i.task, &credential.channel_id, superseded_commands))?;
    if !pending.is_empty() {
        let mut items = unresolved_check_items(checks, &[]);
        items.extend(pending.into_iter().map(|reference| match reference {
            Some(reference) => format!(
                "Command [{}]: no settled receipt; inspect its current status",
                check_text(&reference, 160)
            ),
            None => "An owned command has no settled receipt or retained reference.".to_owned(),
        }));
        refusal_details(&credential.channel_id, "command_not_settled", items);
        return Err(CoreError::Refused("command_not_settled"));
    }
    Ok(())
}

fn check_replacement_decisions(
    db: &rusqlite::Transaction<'_>,
    i: &Identity,
    assignment: &str,
    args: &Value,
    unstable_review: bool,
) -> CoreResult<()> {
    if i.stage.as_deref() == Some("review") && !unstable_review {
        // Refuse an incomplete decision before binding its key or publishing
        // the report. Core rechecks the proposal when the verdict commits.
        let revision = lifecycle::domain::task_tx(db, &i.task)?.1;
        let mut decision =
            json!({"verdict":args["verdict"].as_str().unwrap_or("").to_ascii_uppercase()});
        if let Some(items) = args.get("replacement_decisions") {
            decision["replacement_decisions"] = items.clone();
        }
        lifecycle::review::validate_replacement_decisions_tx(
            db,
            &i.task,
            assignment,
            revision,
            &mut decision,
        )?;
    }
    Ok(())
}

/// What a `check_only` answer says the real submission also decides, so a clean check
/// is never read as an acceptance guarantee.
const CHECK_ONLY_NOT_CHECKED: [&str; 4] = [
    "request_key binding and report publication",
    "a review's checkout drift at the moment of submission (review_project_revision_changed, review_project_revision_unstable)",
    "an open question of this assignment and the assigned deliverable outputs",
    "the runtime's relief after repeated identical refusals (a check never counts toward it)",
];

/// A side-effect-free pre-check of a `result_submit`: it runs the content validation
/// the real submission runs first (report, checks, open failed checks, unsettled
/// commands, required reports, review file coverage, goal coverage, blockers and report
/// sections) and answers with exactly what the real submission would refuse, or that it
/// would pass them. It publishes no report, binds no `request_key`, records no refusal
/// event, reads no file for the reviewer and stops no command; a later real submission
/// behaves as if it never ran.
pub(super) fn check_only(
    store: &Store,
    credential: &Credential,
    expected: &Identity,
    args: &Value,
    mut evidence: EvidenceSnapshot,
    superseded_commands: &[String],
    reviewer: bool,
) -> CoreResult<Value> {
    let i = store
        .read(|db| channels::authenticate(db, &credential.channel_id, credential.secret(), true))?;
    if &i != expected {
        return Err(CoreError::Refused("channel_identity_changed"));
    }
    if evidence.incomplete || evidence.cap_reached || evidence.metadata_only {
        evidence.project_digest = None;
    }
    let assignment = i
        .assignment
        .as_deref()
        .ok_or(CoreError::Refused("worker_required"))?;
    let key = text(args, "request_key")?;
    let unstable_review =
        i.stage.as_deref() == Some("review")
            && store.read(|db| {
                Ok(lifecycle::review::unstable_handoff_observation(
                    db, &i.task, assignment, key, args,
                )?
                .is_some())
            })?;
    // The publication lane is serial. Give the preview its own diagnostic slot
    // and restore any real submission's pending correction on every outcome.
    let previous = REFUSAL_DETAILS
        .lock()
        .ok()
        .and_then(|mut d| d.remove(&credential.channel_id));
    let verdict = (|| -> CoreResult<Vec<Value>> {
        if args["assignment_outcome"] != "failed" {
            store.read(|db| cortex_core::lifecycle::shared_conflict::require_submission(db, &i))?;
        }
        let checks = validate_result_with(
            store,
            credential,
            &i,
            args,
            &mut evidence,
            None,
            unstable_review,
        )?;
        if args["assignment_outcome"] != "failed" {
            check_commands(store, credential, &i, &checks, superseded_commands)?;
        }
        store.read_transaction(|db| {
            check_replacement_decisions(db, &i, assignment, args, unstable_review)
        })?;
        report_structure(store, &i, args)?;
        Ok(checks)
    })();
    let response = match verdict {
        Ok(checks) => {
            let mut value = json!({"check_only":true,"submitted":false,"would_accept":true,
                "not_checked":CHECK_ONLY_NOT_CHECKED,
                "message":"Nothing was submitted. The content checks the real result_submit runs first found nothing to refuse; submit again without check_only to record the result."});
            note_unverified_claims(&mut value, &checks);
            Ok(value)
        }
        Err(error) if correctable(error.code()) => {
            let code = error.code();
            let missing = refusal_missing(store, credential, &i, args, code);
            let mut value =
                submission_refusal(code, missing, reviewer)["structuredContent"].clone();
            value["check_only"] = json!(true);
            value["submitted"] = json!(false);
            value["would_accept"] = json!(false);
            value["not_checked"] = json!(CHECK_ONLY_NOT_CHECKED);
            let hint = value["hint"].as_str().unwrap_or_default().to_owned();
            value["message"] = json!(format!(
                "Nothing was submitted or recorded. A real result_submit with these arguments would be refused ({code}). {hint} Correct the result, check again if you like, then submit."
            ));
            Ok(value)
        }
        Err(error) => Err(error),
    };
    if let Ok(mut details) = REFUSAL_DETAILS.lock() {
        details.remove(&credential.channel_id);
        if let Some(detail) = previous {
            details.insert(credential.channel_id.clone(), detail);
        }
    }
    response
}

/// The relief for the `code` refusal of `args` once it is the
/// [`SAME_REFUSAL_LIMIT`]-th identical one of this attempt: the arguments to record,
/// what the runtime relaxes, the action (`disclosed` or `failed_assignment`) and the
/// named items. `None` below the limit or for a refusal nothing can relieve (a
/// malformed submission, a moving checkout, a command still running).
fn relieve(
    store: &Store,
    c: &Credential,
    i: &Identity,
    args: &Value,
    code: &'static str,
) -> CoreResult<Option<(Value, Relief, &'static str, Vec<String>)>> {
    // A checkout that another writer keeps changing (`review_project_revision_*`,
    // `drift: external`) is not the reviewer's to correct and never counts toward
    // this limit; neither does a command that is still running.
    if matches!(
        code,
        "review_project_revision_changed"
            | "review_project_revision_unstable"
            | "review_resubmit_required"
            | "command_not_settled"
            | "replacement_checkout_binding_required"
            | "review_findings_reference"
            | "sprint_review_findings_required"
            | "tool_blocker_evidence_required"
            // Bounded by its own count (`capability_claim::REFUSAL_LIMIT`): at the
            // limit the claim is recorded unchanged, never rewritten.
            | "capability_blocker_unobserved"
    ) {
        return Ok(None);
    }
    let missing = refusal_missing(store, c, i, args, code);
    // The caller names these items in the refusal it records; keep them for it.
    if names_check_items(code) {
        if let Some(items) = &missing {
            refusal_details(&c.channel_id, code, items.clone());
        }
    }
    let items = missing.clone().unwrap_or_default();
    let named = if items.is_empty() {
        Value::Null
    } else {
        json!(items.iter().take(32).collect::<Vec<_>>())
    };
    let prior: Vec<String> = store.read(|db| {
        Ok(db
            .prepare(
                "SELECT payload_json FROM runtime_events WHERE task_id=? AND type='WORKER_RESULT_REFUSED'
                 AND json_extract(payload_json,'$.attempt')=? AND json_extract(payload_json,'$.code')=?",
            )?
            .query_map((&i.task, &i.attempt, code), |r| r.get(0))?
            .collect::<Result<Vec<_>, _>>()?)
    })?;
    let execution_gaps = if code == "required_reports_unread" {
        let digest = store
            .read(|db| coverage_digest(&required_report_preflight(store, db, &c.channel_id, i)?))?;
        if digest.is_none() || items.is_empty() {
            return Ok(None);
        }
        digest
    } else {
        None
    };
    let same = prior
        .iter()
        .filter_map(|raw| serde_json::from_str::<Value>(raw).ok())
        .filter(|p| {
            execution_gaps
                .as_deref()
                .is_none_or(|digest| p["coverage_digest"] == digest)
        })
        .filter(|p| code == "review_findings_scope" || p["missing"] == named)
        .count();
    let limit_count = refusal_limit(code);
    if same + 1 < limit_count {
        return Ok(None);
    }
    let review = i.stage.as_deref() == Some("review");
    let shown = |items: &[String]| -> String {
        let mut text = items
            .iter()
            .take(10)
            .cloned()
            .collect::<Vec<_>>()
            .join("; ");
        if items.len() > 10 {
            text.push_str(&format!("; and {} more", items.len() - 10));
        }
        text
    };
    let limit = |name: &str, blocker: String| json!({"name":name,"outcome":"unverified","blocker":blocker,"source":"runtime"});
    let mut relieved = args.clone();
    let mut relief = Relief::default();
    // A review part left open is recorded as not covered, with the reviewer's own
    // words, under a dead end the next plan owns (`other_role_work`).
    let close_gaps = |relieved: &mut Value| {
        if let Some(gaps) = relieved["not_covered"].as_array_mut() {
            for gap in gaps {
                if !lifecycle::review::valid_blocker(&gap["blocker"]) {
                    gap["blocker"] = json!("other_role_work");
                    if gap["reason"].as_str().is_none_or(|r| r.trim().is_empty()) {
                        gap["reason"] = json!("The reviewer named no dead end for this part.");
                    }
                }
            }
        }
    };
    let action = match code {
        "check_blocker_required" => {
            for check in relieved["checks"].as_array_mut().into_iter().flatten() {
                if matches!(check["outcome"].as_str(), Some("not_run" | "unverified"))
                    && check["blocker"]
                        .as_str()
                        .is_none_or(|s| s.trim().is_empty())
                {
                    check["blocker"] = json!("No blocker was given for this check; the runtime recorded it unverified after repeated identical refusals.");
                }
            }
            "disclosed"
        }
        // Required reports the runtime delivered inline and the worker still did not
        // cover: the assignment goes back with the gap disclosed and flagged for the
        // recorded result, never silently counted as read.
        "required_reports_unread" if !review => {
            relief.execution_gaps = execution_gaps;
            relief.limits.push(limit(
                "Required reports not read",
                format!("These required reports were not read to their end after repeated identical refusals: {}.", shown(&items)),
            ));
            "disclosed"
        }
        "review_predecessor_reports_required" if review => {
            relief.disclose_predecessors = true;
            relief.limits.push(limit(
                "Predecessor reports not read",
                format!("The reviewer did not read these required predecessor reports to their last page after repeated identical refusals: {}.", shown(&items)),
            ));
            "disclosed"
        }
        "review_coverage_unfinished"
        | "review_not_covered_required"
        | "review_block_findings_required"
            if review =>
        {
            let incomplete = |v: &Value| {
                v["verdict"]
                    .as_str()
                    .is_some_and(|v| v.eq_ignore_ascii_case("INCOMPLETE"))
            };
            let blocks = lifecycle::review::block_without_findings(&relieved);
            if blocks || !incomplete(&relieved) {
                // Never a pass: a BLOCK without findings, or a verdict that left parts
                // uncovered, is recorded as INCOMPLETE.
                relieved["verdict"] = json!("INCOMPLETE");
            }
            let mut gaps = relieved["not_covered"]
                .as_array()
                .cloned()
                .unwrap_or_default();
            if blocks {
                gaps.push(json!({"item":"Blocking problems the reviewer did not name","blocker":"other_role_work",
                    "reason":"The reviewer returned BLOCK without naming a finding after repeated identical refusals."}));
            }
            if gaps.is_empty() {
                gaps.push(json!({"item":"Parts the reviewer did not name","blocker":"other_role_work",
                    "reason":"The reviewer returned INCOMPLETE without naming what it did not cover after repeated identical refusals."}));
            }
            relieved["not_covered"] = json!(gaps);
            close_gaps(&mut relieved);
            let open: Vec<String> = relieved["not_covered"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|g| g["item"].as_str().map(str::to_owned))
                .collect();
            relief.limits.push(limit(
                "Review parts not covered",
                format!("The review was recorded INCOMPLETE after repeated identical refusals; these parts stay uncovered: {}.", shown(&open)),
            ));
            "disclosed"
        }
        // Never a pass: a partial objective is recorded as the failed assignment it is,
        // and an approval's unanswered goal outcomes as not delivered.
        "objective_partial_blocker_required" => {
            relieved["assignment_outcome"] = json!("failed");
            if relieved["remaining"].as_array().is_none_or(Vec::is_empty) {
                relieved["remaining"] = json!(["Parts of the objective the worker did not name"]);
            }
            if !lifecycle::review::valid_blocker(&relieved["blocker"]["kind"]) {
                relieved["blocker"] = json!({"kind":"other_role_work","derived":"turn_not_finished","detail":
                    "The worker reported its objective as partly done without naming a dead end; the runtime recorded the remaining work for the coordinator after repeated identical refusals."});
            }
            "failed_assignment"
        }
        "review_goal_coverage_required" if review => {
            let outcomes = store
                .read(|db| lifecycle::plan::task_outcomes(db, &i.task))?
                .unwrap_or_default();
            let mut coverage: Vec<Value> = relieved["goal_coverage"]
                .as_array()
                .cloned()
                .unwrap_or_default()
                .into_iter()
                .filter(|c| outcomes.iter().any(|o| o["id"] == c["id"]))
                .collect();
            for o in &outcomes {
                if !coverage.iter().any(|c| c["id"] == o["id"]) {
                    coverage.push(json!({"id":o["id"],"delivered":false,
                        "note":"The reviewer did not report this outcome after repeated identical refusals."}));
                }
            }
            relieved["goal_coverage"] = json!(coverage);
            "disclosed"
        }
        "review_findings_scope" if review => {
            // Preserve the reviewer's exact report, verdict and findings. The
            // lifecycle layer records conservative fallback metadata and
            // allocates the original findings to validated scopes.
            relief.allow_review_findings_scope = true;
            relief.limits.push(limit(
                "Review finding routing",
                "The review findings could not be routed to their original scopes after the bounded correction window; the runtime will conservatively replan the original findings.".into(),
            ));
            "disclosed"
        }
        "assignment_blocker_required" => {
            let detail = relieved["blocker"]["detail"].as_str().filter(|d| !d.trim().is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| "The worker reported the assignment failed without naming a dead end; the runtime recorded the failure after repeated identical refusals.".into());
            relieved["blocker"] =
                json!({"kind":"other_role_work","derived":"turn_not_finished","detail":detail});
            "failed_assignment"
        }
        code if FAILED_CHECK_CODES.contains(&code) => {
            if code == "omitted_failed_check" {
                // The runtime cites the failed runs the submission left out, as failed.
                let refs: Vec<String> = items
                    .iter()
                    .filter_map(|item| {
                        item.strip_prefix('[')
                            .and_then(|rest| rest.split_once(']'))
                            .map(|(r, _)| r.to_owned())
                    })
                    .collect();
                if refs.is_empty() {
                    return Ok(None);
                }
                let checks = relieved["checks"]
                    .as_array_mut()
                    .ok_or(CoreError::Refused("invalid_native_result"))?;
                for reference in refs {
                    checks.push(json!({"name":format!("Earlier failed run {reference}"),"outcome":"failed","tool_call_ref":reference}));
                }
            }
            if matches!(
                code,
                "invalid_check_retraction"
                    | "invalid_check_supersession"
                    | "invalid_replacement_proposal"
            ) {
                for check in relieved["checks"].as_array_mut().into_iter().flatten() {
                    if let Some(check) = check.as_object_mut() {
                        check.remove("invocation_error");
                        check.remove("command_correction");
                        check.remove("replacement_proposal");
                    }
                }
            }
            let open = if items.is_empty() {
                "an open failed check".to_owned()
            } else {
                shown(&items)
            };
            if review {
                if relieved["verdict"]
                    .as_str()
                    .is_some_and(|v| v.eq_ignore_ascii_case("APPROVE"))
                {
                    relieved["verdict"] = json!("INCOMPLETE");
                    let mut gaps = relieved["not_covered"]
                        .as_array()
                        .cloned()
                        .unwrap_or_default();
                    gaps.push(json!({"item":"Open failed check","blocker":"other_role_work",
                        "reason":format!("A failed check stayed open after repeated identical refusals: {open}.")}));
                    relieved["not_covered"] = json!(gaps);
                }
                close_gaps(&mut relieved);
            } else {
                relieved["assignment_outcome"] = json!("failed");
                let own = relieved["blocker"]["detail"]
                    .as_str()
                    .filter(|d| !d.trim().is_empty())
                    .map(str::to_owned);
                relieved["blocker"] = json!({"kind":"other_role_work","derived":"checks_unresolved","detail":format!(
                    "The open failed check could not be closed in this attempt after repeated identical refusals: {open}. Its repair belongs to the next plan.{}",
                    own.map(|o| format!(" Worker: {o}")).unwrap_or_default())});
            }
            "failed_assignment"
        }
        _ => return Ok(None),
    };
    Ok(Some((relieved, relief, action, items)))
}
/// Only called after schema validation, on the serial writer lane. Re-authenticate
/// before every phase; external epoch changes may fence a publication in progress.
/// Such a publication remains retained, but is never promoted to a node result.
#[allow(clippy::too_many_arguments)]
fn submit_once(
    store: &Store,
    credential: &Credential,
    expected: &Identity,
    args: &Value,
    mut evidence: EvidenceSnapshot,
    relief: &Relief,
    superseded_commands: &[String],
    review: Option<&CoreResult<PreparedReview>>,
) -> CoreResult<Value> {
    let i = store
        .read(|db| channels::authenticate(db, &credential.channel_id, credential.secret(), true))?;
    if &i != expected {
        return Err(CoreError::Refused("channel_identity_changed"));
    }
    // Keep a partial fingerprint out of the persisted result. Completion
    // re-evaluates receipts against this result's retained project digest.
    if evidence.incomplete || evidence.cap_reached || evidence.metadata_only {
        evidence.project_digest = None;
    }
    let assignment = i
        .assignment
        .as_deref()
        .ok_or(CoreError::Refused("worker_required"))?;
    let key = text(args, "request_key")?;
    let unstable_review =
        i.stage.as_deref() == Some("review")
            && store.read(|db| {
                Ok(lifecycle::review::unstable_handoff_observation(
                    db, &i.task, assignment, key, args,
                )?
                .is_some())
            })?;
    if args["assignment_outcome"] != "failed" {
        store.read(|db| cortex_core::lifecycle::shared_conflict::require_submission(db, &i))?;
    }
    // A complete read of newer bytes cannot satisfy the old packet. Let the
    // authenticated revision check below refresh it before returning that gap.
    // Every other content error still stops here, including malformed reviews.
    let validation = match validate_result_with(
        store,
        credential,
        &i,
        args,
        &mut evidence,
        Some(relief),
        unstable_review,
    ) {
        Err(error) if error.code() != "review_file_coverage_required" => return Err(error),
        result => result,
    };
    if i.stage.as_deref() == Some("review") {
        store.read(|db| {
            if !cortex_core::workspace::worktrees::assignments::review_bound(
                db, &i.task, assignment,
            )? {
                return Ok(());
            }
            let raw: String = db.query_row(
                "SELECT payload_json FROM runtime_events WHERE task_id=? AND actor='runtime'
                  AND type='REVIEW_STARTED' AND json_extract(payload_json,'$.assignment_ref')=?
                 ORDER BY id DESC LIMIT 1",
                (&i.task, assignment),
                |row| row.get(0),
            )?;
            let start: Value = serde_json::from_str(&raw)?;
            let source = &start["review_checkout"];
            let source_binding = json!({"checkout":source["checkout"],"cwd":source["cwd"]});
            if evidence.checkout_evidence.as_ref() != Some(&source_binding)
                || evidence.project_digest.as_deref().is_none()
                || evidence.project_digest.as_deref() != source["source_digest"].as_str()
                || evidence.ignored_digest.as_deref() != source["ignored_digest"].as_str()
                || source["canonical_digest"].as_str().is_none()
            {
                return Err(CoreError::Refused("review_revision_unavailable"));
            }
            evidence.review_checkout_evidence = Some(source.clone());
            evidence.checkout_evidence = start["checkout"]
                .is_object()
                .then(|| json!({"checkout":start["checkout"], "cwd":start["cwd"]}));
            evidence.project_digest = source["canonical_digest"].as_str().map(str::to_owned);
            evidence.ignored_digest = source["canonical_ignored_digest"]
                .as_str()
                .map(str::to_owned);
            Ok(())
        })?;
    }
    if let (Ok(checks), true) = (&validation, args["assignment_outcome"] != "failed") {
        check_commands(store, credential, &i, checks, superseded_commands)?;
    }
    // A review verdict is compared with what its review binds: the current bytes
    // of the task's own files (`native_change_set`), or the whole checkout.
    let prepared = if i.stage.as_deref() == Some("review") && !unstable_review {
        let binding = crate::native_project::checkout_binding(store, &i)?;
        let root = binding
            .as_ref()
            .and_then(|b| b["root"].as_str())
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| store.key().checkout_root().to_path_buf());
        let prepared = review
            .ok_or(CoreError::Refused("review_revision_unavailable"))?
            .as_ref()
            .map_err(|error| CoreError::Refused(error.code()))?;
        if prepared.root != root {
            return Err(CoreError::Refused("review_revision_unavailable"));
        }
        Some(prepared)
    } else {
        None
    };
    let intent_actor = format!("native-publication:{}", credential.channel_id);
    // Conflict-check the complete payload before any file effect. This committed
    // intent makes a crash/retry deterministic, not a new report or changed claim.
    if let Some(review) = prepared {
        if let Some(refusal) = store.write(|db| {
            let current =
                channels::authenticate(db, &credential.channel_id, credential.secret(), true)?;
            if current != i {
                return Err(CoreError::Refused("channel_identity_changed"));
            }
            review_revision_refusal(db, review, &i.task, assignment, key, &mut evidence)
        })? {
            // Commit the re-binding before asking the reviewer to recheck.
            return Err(refusal);
        }
    }
    let mut checks = validation?;
    // What the runtime recorded open after repeated identical refusals stays visible.
    checks.extend(relief.limits.iter().cloned());
    // The required report sections are checked once the assignment may record a result
    // (an open question still refuses first) and before the payload binds the key, so a
    // corrected resubmission with the same request_key is a new payload, not a conflict.
    store.write(|db| {
        channels::authenticate(db, &credential.channel_id, credential.secret(), true)?;
        waits::check_mutation_tx(db, &i.task, assignment)?;
        check_replacement_decisions(db, &i, assignment, args, unstable_review)
    })?;
    let prior_report = if is_report_id(text(args, "report")?) {
        let id = text(args, "report")?;
        // A report reference is not authority: it must come from this exact
        // channel principal's publication in this task, not a sibling's result.
        Some(store.read(|db| {
            Ok(db
                .query_row(
                    "SELECT r.id,e.digest,e.size_bytes,coalesce(p.source_revision,0),
                coalesce(p.artifacts,'[]') FROM reports r JOIN editions e ON e.report_id=r.id
                LEFT JOIN report_provenance p ON p.edition_sequence=e.sequence
                JOIN drafts d ON d.published_report_id=r.id
                WHERE r.id=? AND r.task_id=? AND d.owner_thread_id=? AND r.kind='report'
                ORDER BY e.sequence DESC LIMIT 1",
                    (id, &i.task, &i.principal),
                    |r| {
                        Ok(Published {
                            report_id: r.get(0)?,
                            sha256: r.get(1)?,
                            size_bytes: r.get::<_, i64>(2)? as u64,
                            source_revision: r.get(3)?,
                            artifacts: serde_json::from_str(&r.get::<_, String>(4)?)
                                .map_err(|_| rusqlite::Error::InvalidQuery)?,
                        })
                    },
                )
                .map_err(|_| CoreError::Refused("result_report_not_owned"))?)
        })?)
    } else {
        None
    };
    if i.stage.as_deref() == Some("execution") {
        store.read(|db| {
            if let Some(owned) = crate::native_documents::worker_outputs(db, &i)? {
                let empty = json!([]);
                let artifacts = prior_report
                    .as_ref()
                    .map_or(&empty, |report| &report.artifacts);
                cortex_core::deliverables::check_output_set(
                    &owned,
                    artifacts,
                    args["assignment_outcome"] != "failed",
                )?;
            }
            Ok(())
        })?;
    }
    let structure = report_structure(store, &i, args)?;
    let source_revision = store.write(|db| {
        channels::authenticate(db, &credential.channel_id, credential.secret(), true)?;
        waits::check_mutation_tx(db, &i.task, assignment)?;
        if !unstable_review && !required_reports_unread(store, db, credential, &i, relief)?.is_empty() {
            return Err(CoreError::Refused("required_reports_unread"));
        }
        // An earlier tool on this channel may already own this key. Refuse
        // before publication, not after creating an otherwise unused artifact.
        let used: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM runtime_requests WHERE task_id=? AND actor=? AND request_key=?)",
            (&i.task, &credential.channel_id, key), |r| r.get(0),
        )?;
        if used {
            return Err(CoreError::Refused("request_key_reused"));
        }
        lifecycle::request_tx(
            db,
            &i.task,
            &intent_actor,
            key,
            "result_payload",
            args,
            || {
                let revision: i64 = db.query_row(
                    "SELECT coalesce(max(revision),0) FROM source_revisions WHERE task_id=?",
                    [&i.task],
                    |r| r.get(0),
                )?;
                Ok(json!({"source_revision":revision}))
            },
        )
    })?["source_revision"]
        .as_i64()
        .ok_or(CoreError::Refused("invalid_result_intent"))?;
    let publisher = Publisher::new(store);
    let report = if let Some(report) = prior_report {
        report
    } else {
        // The runtime, not the model, selects the report template for the role and stage.
        let template = cortex_core::assignment_brief::template_for(
            i.profile.as_deref().unwrap_or(""),
            i.stage.as_deref().unwrap_or("execution"),
        );
        let draft = publisher.create_draft(&i.task, &i.principal, template, key)?;
        let published: bool = store.read(|db| Ok(db.query_row(
        "SELECT published_report_id IS NOT NULL FROM drafts WHERE id=? AND task_id=? AND owner_thread_id=?",
        (&draft.draft_id, &i.task, &i.principal), |r| r.get(0),
    )?))?;
        if !published {
            publisher.write_draft(
                &i.task,
                &i.principal,
                &draft.draft_id,
                &format!(
                    "Cortex draft ID: `{}`\n\n{}",
                    draft.draft_id,
                    text(args, "report")?
                ),
            )?;
        }
        store.read(|db| {
            channels::authenticate(db, &credential.channel_id, credential.secret(), true)
        })?;
        let profile = i
            .profile
            .as_deref()
            .ok_or(CoreError::Refused("worker_required"))?;
        let modules = if workspace_protocol::worker_labels::is_adaptive(profile) {
            store.read(|db| {
                use rusqlite::OptionalExtension;
                let delivery: Option<String> = db.query_row(
                    "SELECT instruction_delivery FROM delegation_provisioning WHERE task_id=? AND attempt_id=?",
                    (&i.task, &i.attempt),
                    |row| row.get::<_, Option<String>>(0),
                ).optional()?.flatten();
                crate::native_owner_controls::worker_display_competencies(
                    db, &i.task, i.assignment.as_deref().unwrap_or_default(), delivery.as_deref(),
                )
            })?
        } else {
            Vec::new()
        };
        let author = workspace_protocol::worker_labels::display_label(
            profile,
            modules.iter().map(String::as_str),
        );
        let report = publisher.publish(
            &i.task,
            &i.principal,
            &draft.draft_id,
            key,
            Publication {
                title: title(args)?,
                // The full untruncated result summary is retained on the result, not
                // squeezed into the catalogue's independent 320-character field.
                summary: "Native worker result; see the immutable report and structured checks.",
                author: &author,
                source_revision,
                artifacts: json!([]),
            },
        )?;
        report
    };
    // Publisher verifies the complete file against the edition digest, even
    // though this read exposes only its bounded first page.
    let observed = publisher.read_report(&i.task, &report.report_id, None, 4000)?;
    evidence
        .artifacts
        .insert(report.report_id.clone(), observed.sha256);
    // A repair finding that an earlier scope refusal of this attempt named and this
    // accepted submission no longer covers stays a finding (cross-cutting), so the
    // lifecycle layer retains it complete instead of leaving it in the summary only.
    let carried = if unstable_review {
        Vec::new()
    } else {
        review_carry::carried(store, &i, args)?
    };
    if !carried.is_empty() {
        checks.push(json!({"name":"Review finding carried forward","outcome":"unverified",
            "blocker":format!("{} repair finding(s) named in a refused review submission were not repeated in the accepted one; the runtime kept them as cross-cutting findings.", carried.len()),
            "source":"runtime"}));
    }
    let mut result = args.clone();
    if !carried.is_empty() {
        let mut findings = args["findings"].as_array().cloned().unwrap_or_default();
        findings.extend(carried);
        result["findings"] = json!(findings);
    }
    result["checks"] = json!(checks);
    let object = result
        .as_object_mut()
        .ok_or(CoreError::Refused("invalid_native_result"))?;
    object.remove("report");
    object.remove("report_title");
    object.remove("request_key");
    // Only the runtime's own relief may waive required-report reading.
    object.remove("required_reports_waived");
    if relief.execution_gaps.is_some() && i.stage.as_deref() == Some("execution") {
        object.insert("required_reports_waived".into(), json!(true));
    }
    result["report_ref"] = json!(report.report_id);
    if let Some(verdict) = result["verdict"].as_str() {
        result["verdict"] = json!(verdict.to_ascii_uppercase());
    }
    // A required predecessor report nobody can read is retained on the review result
    // with its reason, for the coordinator; it never held the review back.
    if i.stage.as_deref() == Some("review") {
        let (_, unreadable) = predecessor_reading(store, credential, &i, args)?;
        if !unreadable.is_empty() {
            result["predecessor_reports_unreadable"] = json!(unreadable);
        }
    }
    let mut bound = json!({"report_ref":report.report_id,"attempt_id":i.attempt,"checks":checks});
    if let Some(structure) = &structure {
        // Visible to the reviewer and the coordinator with the result itself.
        result["report_structure"] = structure.clone();
        bound["report_structure"] = structure.clone();
    }
    if relief.allow_review_findings_scope {
        result["review_scope_fallback"] = json!("conservative_replan");
    }
    store.write(|db| {
        let current = channels::authenticate(db, &credential.channel_id, credential.secret(), true)?;
        if current != i {
            return Err(CoreError::Refused("channel_identity_changed"));
        }
        // Publication can take time. Re-observe the leased review inputs in
        // the transaction that records the verdict, even after preflight passed.
        if let Some(review) = prepared {
            if let Some(refusal) = review_revision_refusal(db, review, &i.task, assignment, key, &mut evidence)? {
                return Ok(Err(refusal));
            }
        }
        lifecycle::request_tx(db, &i.task, &credential.channel_id, key, "result_submit", args, || {
            if args["assignment_outcome"] != "failed" {
                cortex_core::lifecycle::shared_conflict::require_submission(db, &i)?;
            }
            if !unstable_review && !required_reports_unread(store, db, credential, &i, relief)?.is_empty() {
                return Err(CoreError::Refused("required_reports_unread"));
            }
            // Binding is created by the authenticated host, not by report text.
            db.execute(
                "INSERT INTO task_events(task_id,event_type,assignment_ref,dedup_key,payload_json,origin,created_at)
                 VALUES (?,'worker_result',?,?,?,'native-runtime',?)",
                (&i.task, assignment, format!("native-result:{}:{key}", credential.channel_id),
                    bound.to_string(), cortex_core::now()),
            )?;
            if unstable_review {
                completion::record_unstable_review_result_tx(db, &i.task, assignment, &result, &evidence, key)?;
            } else {
                completion::record_result_tx(db, &i.task, assignment, &result, &evidence)?;
                cortex_core::store::fact_memory::retain_result_tx(db, &i.task, assignment, &credential.channel_id, &result, crate::native_project::memory_source_path)?;
            }
            let mut receipt = json!({"outcome":"recorded","report_ref":report.report_id,"assignment_ref":assignment,
                "certified":false});
            note_unverified_claims(&mut receipt, &checks);
            if let Some(structure) = &structure {
                receipt["report_structure"] = structure.clone();
            }
            Ok(receipt)
        }).map(Ok)
    })?
}

#[cfg(test)]
mod rebound_packet_tests {
    use super::*;
    use cortex_core::{lifecycle::TaskMachine, OpenMode, ProjectKey, StoreChannel};
    use sha2::{Digest, Sha256};
    use std::os::unix::fs::PermissionsExt;

    fn sha(b: &[u8]) -> String {
        format!("{:x}", Sha256::digest(b))
    }
    fn packets(store: &Store) -> Vec<Value> {
        store
            .read(|db| {
                Ok(db
                    .prepare(
                        "SELECT payload_json FROM runtime_events WHERE task_id='t'
                         AND type='REVIEW_PACKET' ORDER BY id",
                    )?
                    .query_map([], |r| r.get::<_, String>(0))?
                    .map(|s| serde_json::from_str(&s.unwrap()).unwrap())
                    .collect())
            })
            .unwrap()
    }

    /// Owner store 2026-11-19: CHANGELOG.md and a document changed 25 s after a
    /// review packet was recorded. The review was rebound to the new project
    /// revision, but the packet kept the old file hashes, so every complete read
    /// of the current bytes was "missing or stale" and each verdict was refused.
    #[test]
    fn a_rebound_review_packet_names_the_current_bytes_of_its_changed_files() {
        let root = std::env::temp_dir().join(format!(
            "native-rebound-packet-{}",
            crate::native_effects::identity().unwrap()
        ));
        std::fs::create_dir(&root).unwrap();
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
        let store = Store::open(
            ProjectKey::new(&root, StoreChannel::Dev).unwrap(),
            OpenMode::Initialize,
        )
        .unwrap();
        TaskMachine::new(&store)
            .create("t", "review", "owner")
            .unwrap();
        std::fs::write(root.join("a.md"), "reviewed\n").unwrap();
        std::fs::write(root.join("gone.md"), "reviewed\n").unwrap();
        let old = sha(b"reviewed\n");
        let files = json!([
            {"path":"a.md","change":"modified","current_sha256":old},
            {"path":"gone.md","change":"added","current_sha256":old},
            {"path":"was.md","change":"deleted"},
        ]);
        let prepare = || {
            store
                .read(|db| ReviewInput::read(db, "t", "a1"))
                .unwrap()
                .prepare(root.clone(), None)
                .unwrap()
        };
        let refresh = || {
            let prepared = prepare();
            store
                .write(|db| {
                    prepared.verify(db, "t", "a1")?;
                    refresh_rebound_review_packet_tx(db, &prepared, "t", "a1")
                })
                .unwrap()
        };
        store
            .write(|db| {
                lifecycle::event_tx(
                    db,
                    "t",
                    "REVIEW_STARTED",
                    json!({"assignment_ref":"a1","revision_digest":"r1"}),
                )?;
                lifecycle::event_tx(
                    db,
                    "t",
                    "REVIEW_PACKET",
                    json!({"assignment_ref":"a1",
                    "node":"_review_1","packet":{"changed_files":{"complete":true,"files":files}}}),
                )?;
                Ok(())
            })
            .unwrap();
        // The project changes while the review runs.
        std::fs::write(root.join("a.md"), "edited meanwhile\n").unwrap();
        std::fs::remove_file(root.join("gone.md")).unwrap();
        // Without a rebind the delivered packet stays as recorded.
        refresh();
        assert_eq!(packets(&store).len(), 1);
        let prior_binding = prepare();

        store
            .write(|db| {
                lifecycle::event_tx(
                    db,
                    "t",
                    "REVIEW_STARTED",
                    json!({"assignment_ref":"a1",
                    "revision_digest":"r2","rebound_from":"r1","rebind":1}),
                )?;
                Ok(())
            })
            .unwrap();
        assert_eq!(
            store
                .write(|db| prior_binding.verify(db, "t", "a1"))
                .unwrap_err()
                .code(),
            "review_revision_unavailable"
        );
        let prior_packet = prepare();
        assert!(refresh());
        assert_eq!(
            store
                .write(|db| prior_packet.verify(db, "t", "a1"))
                .unwrap_err()
                .code(),
            "review_revision_unavailable"
        );
        let all = packets(&store);
        assert_eq!(all.len(), 2);
        let files = &all[1]["packet"]["changed_files"]["files"];
        assert_eq!(files[0]["current_sha256"], sha(b"edited meanwhile\n"));
        assert_eq!(files[1]["current_sha256"], Value::Null);
        assert_eq!(files[2], json!({"path":"was.md","change":"deleted"}));
        assert_eq!(all[1]["assignment_ref"], "a1");
        assert_eq!(all[1]["packet"]["changed_files"]["complete"], true);
        // Recorded once per rebind, never rewritten while the project is unchanged.
        refresh();
        assert_eq!(packets(&store).len(), 2);
        let _ = std::fs::remove_dir_all(&root);
    }
}
#[cfg(test)]
mod refusal_limit_tests {
    use super::*;
    use cortex_core::{
        lifecycle::{FoundationGuards, TaskMachine},
        OpenMode, ProjectKey, StoreChannel, TaskState,
    };
    use std::os::unix::fs::PermissionsExt;
    include!("native_results/unstable_checkout_tests.rs");
    fn fixture(stage: &str) -> (std::path::PathBuf, Store, Credential, Identity) {
        let root = std::env::temp_dir().join(format!(
            "native-refusal-limit-{}",
            crate::native_effects::identity().unwrap()
        ));
        std::fs::create_dir(&root).unwrap();
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
        let store = Store::open(
            ProjectKey::new(&root, StoreChannel::Dev).unwrap(),
            OpenMode::Initialize,
        )
        .unwrap();
        let owner = TaskMachine::new(&store)
            .create("t", "goal", "owner")
            .unwrap();
        TaskMachine::new(&store)
            .transition(
                "t",
                &owner,
                "planning",
                TaskState::Planning,
                None,
                &FoundationGuards,
            )
            .unwrap();
        let c = store
            .write(|db| channels::issue_tx(db, "t", &owner, channels::Principal::Coordinator))
            .unwrap();
        let i = Identity {
            read_only: false,
            task: "t".into(),
            attempt: "xa_fixture".into(),
            principal: "fixture".into(),
            epoch: 1,
            role: "worker".into(),
            profile: Some(
                if stage == "review" {
                    "worker-code-reviewer"
                } else {
                    "worker-backend-dev"
                }
                .into(),
            ),
            stage: Some(stage.into()),
            assignment: Some("a".into()),
            session: None,
        };
        (root, store, c, i)
    }

    #[test]
    fn submission_corrections_match_the_review_and_execution_fields() {
        for code in ["open_failed_check", "project_revision_unavailable"] {
            let review = submission_refusal(code, None, true);
            let body = &review["structuredContent"];
            let hint = body["hint"].as_str().unwrap();
            assert!(hint.contains("INCOMPLETE") && hint.contains("not_covered"));
            assert!(!hint.contains("objective_status") && !hint.contains("remaining"));
            assert_eq!(
                serde_json::from_str::<Value>(review["content"][0]["text"].as_str().unwrap())
                    .unwrap(),
                *body
            );
            let execution = submission_refusal(code, None, false);
            let hint = execution["structuredContent"]["hint"].as_str().unwrap();
            assert!(hint.contains("objective_status") && hint.contains("remaining"));
            assert!(!hint.contains("not_covered"));
        }
    }

    #[tokio::test]
    async fn corrected_execution_result_is_reconciled_without_replaying_publication() {
        let (root, store, _, _) = fixture("execution");
        let owner = cortex_core::ownership::OwnerEpoch {
            owner: "owner".into(),
            epoch: 1,
        };
        let worker = store.write(|db| {
            lifecycle::event_tx(db, "t", "TASK_CREATED", json!({"execution_host":"rust"}))?;
            db.execute("UPDATE runtime_tasks SET state='EXECUTING', revision=1, plan_json='{}' WHERE task_id='t'", [])?;
            db.execute("INSERT INTO runtime_nodes VALUES ('t',1,'work','worker-backend-dev','Implement','[]','[]','execution','running','a',NULL)", [])?;
            let worker = channels::issue_tx(db, "t", &owner, channels::Principal::Worker { assignment: "a" })?;
            channels::bind_session_tx(db, &worker, "fixture-session")?;
            Ok(worker)
        }).unwrap();
        let identity = store
            .read(|db| channels::authenticate(db, &worker.channel_id, worker.secret(), true))
            .unwrap();
        let mut args = json!({"request_key":"submit", "report":"# Execution result",
            "summary":"Implementation complete.", "checks":[]});
        let submit_result = |args: &Value| {
            submit(
                &store,
                &worker,
                &identity,
                args,
                EvidenceSnapshot::default(),
                &[],
            )
        };
        assert_eq!(
            submit_result(&args).unwrap_err().code(),
            "report_sections_missing"
        );
        let mut report = String::from("# Execution result\n");
        let skeleton = cortex_core::assignment_brief::skeleton("worker-backend-dev", "execution");
        for section in skeleton["sections"].as_array().unwrap() {
            report.push_str(&format!(
                "\n{}\n\nImplementation details for this fixture.\n",
                section["heading"].as_str().unwrap()
            ));
        }
        args["report"] = json!(report);
        let original = submit_result(&args).unwrap();
        assert_eq!(original["outcome"], "recorded");
        assert_eq!(original["certified"], false);
        // The channel is closed by the commit even if the worker loses the reply.
        assert_eq!(
            submit_result(&args).unwrap_err().code(),
            "channel_authority_refused"
        );
        let key = store.key().clone();
        drop(store);

        let host =
            tokio::task::spawn_blocking(move || crate::native_sessions::NativeHost::open(key))
                .await
                .unwrap()
                .unwrap();
        for _ in 0..2 {
            let recovered = host
                .result_receipt("t".into(), owner.clone(), "a".into(), "submit".into())
                .await
                .unwrap();
            assert_eq!(recovered.as_ref(), Some(&original));
        }
        host.executor
            .read(|db| {
                let counts: (i64, i64, i64) = db.query_row(
                    "SELECT (SELECT count(*) FROM reports WHERE task_id='t' AND kind='report'),
                            (SELECT count(*) FROM task_events WHERE task_id='t' AND event_type='worker_result'),
                            (SELECT count(*) FROM runtime_requests WHERE task_id='t' AND operation='result_submit')",
                    [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )?;
                assert_eq!(counts, (1, 1, 1));
                Ok(())
            })
            .unwrap()
            .await
            .unwrap()
            .unwrap();
        tokio::task::spawn_blocking(move || drop(host))
            .await
            .unwrap();
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn inline_review_reports_have_a_distinct_draft_marker_refusal() {
        let (root, store, credential, reviewer) = fixture("review");
        let body = "# Independent review\n\n## Coverage\n\nInspected the changed paths.\n\n## Findings\n\nNo findings.\n\n## Verdict\n\nAPPROVE";
        assert!(cortex_core::assignment_brief::missing_sections(
            body,
            "worker-code-reviewer",
            "review"
        )
        .is_empty());
        for (report, code) in [
            (" ".to_owned(), "native_inline_report_required"),
            (
                format!("Cortex draft ID: `d_fixture`\n\n{body}"),
                "inline_report_contains_draft_marker",
            ),
        ] {
            let args = json!({"summary":"Review complete", "report":report});
            let error = validate_result(&store, &credential, &reviewer, &args, &Default::default())
                .unwrap_err();
            assert_eq!(error.code(), code);
            assert!(correctable(code));
            assert_eq!(
                submission_refusal(code, None, true)["structuredContent"]["field"],
                "report"
            );
        }
        let refusal = submission_refusal("inline_report_contains_draft_marker", None, true);
        let hint = refusal["structuredContent"]["hint"].as_str().unwrap();
        assert!(hint.contains("Remove the Cortex draft ID header"));
        assert!(hint.contains("report_id"));
        drop(store);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn reviewer_submission_keeps_a_revised_fixture_expectation_unverified() {
        use std::io::Write;
        let (root, store, _, _) = fixture("review");
        let owner = cortex_core::ownership::OwnerEpoch {
            owner: "owner".into(),
            epoch: 1,
        };
        let c = store.write(|db| {
            db.execute("UPDATE runtime_tasks SET state='REVIEWING', revision=1, plan_json='{}' WHERE task_id='t'", [])?;
            db.execute("INSERT INTO runtime_nodes VALUES ('t',1,'review','worker-code-reviewer','Review','[]','[]','review','running','a',NULL)", [])?;
            channels::issue_tx(db,"t",&owner,channels::Principal::Worker {assignment:"a"})
        }).unwrap();
        store
            .write(|db| channels::bind_session_tx(db, &c, "review-fixture"))
            .unwrap();
        let identity = store
            .read(|db| channels::authenticate(db, &c.channel_id, c.secret(), true))
            .unwrap();
        let probe = "import subprocess\nfor label in [1, 0]:\n    child = subprocess.run(['true'], check=True)\n    value = ('a', label)\n    print(label, value)\n    assert value == (('a', 1) if label else ('b', 0))";
        let evidence = crate::native_effects::observe(root.clone()).await.unwrap();
        let out = store.key().directory().join("t/.native-output");
        cortex_core::store::locks::private_directory(out.parent().unwrap(), true).unwrap();
        cortex_core::store::locks::private_directory(&out, true).unwrap();
        let mut checks = vec![];
        for (id, source) in [
            ("bad", probe.to_owned()),
            ("good", probe.replace("('b', 0)", "('a', 0)")),
        ] {
            let argv = ["python3", "-c", &source];
            let run = std::process::Command::new(argv[0])
                .args(&argv[1..])
                .current_dir(&root)
                .output()
                .unwrap();
            let exit = run.status.code().unwrap();
            assert_eq!(exit, if id == "bad" { 1 } else { 0 });
            let body = String::from_utf8([run.stderr, run.stdout].concat()).unwrap();
            let reference = format!("native-command:{id}");
            let receipt = json!({"tool_call_ref":reference,"argv":argv,"cwd":root,"profile":"development",
                "complete":true,"settled":true,"exit_code":exit,"failure":null,"large_output_id":id,
                "output":body,"byte_count":body.len(),"revision_digest":evidence.project_digest});
            let filename = format!("{id}.bin");
            cortex_core::store::locks::open_private(&out.join(&filename), true, false)
                .unwrap()
                .write_all(body.as_bytes())
                .unwrap();
            store.write(|db| {
                db.execute("INSERT INTO large_outputs VALUES (?,'t',?,'terminal',?,?,?,0,?,NULL,NULL,'fixture')",
                    (id,&c.channel_id,crate::native_project::digest(body.as_bytes()), filename,body.len() as i64,exit))?;
                db.execute("INSERT INTO runtime_requests VALUES ('t',?,?,'command_run','bound',?)",
                    (id,&c.channel_id,receipt.to_string()))?;
                db.execute("INSERT INTO runtime_events(task_id,type,actor,payload_json,created_at)
                    VALUES('t','NATIVE_COMMAND_FINISHED','runtime',?,'now')",
                    [json!({"receipt":{"tool_call_ref":reference,"observation":{"changed_paths_complete":true,"changed_paths":[]}}}).to_string()])?;
                Ok(())
            }).unwrap();
            checks.push(
                json!({"name":"ad hoc fixture comparison","tool_call_ref":reference,
                "outcome":if exit == 0 {"passed"} else {"failed"}}),
            );
        }
        checks[0]["invocation_error"] = json!({"corrected_by":"native-command:good","reason":"The original diagnostic expectation lacked independent support."});
        let args = json!({"report":"# Independent review\n\nFixture observations are attached.","summary":"Fixture observations.",
            "checks":checks,"verdict":"APPROVE","goal_coverage":[]});
        let normalized = validate_result(&store, &c, &identity, &args, &evidence).unwrap();
        assert_eq!(normalized[0]["retracted_by"], "native-command:good");
        assert_eq!(normalized[1]["outcome"], "unverified");
        let projected = || {
            store
                .read(|db| {
                    Ok(crate::machine::withdrawn_checks(
                        db,
                        "t",
                        Some("a"),
                        &json!({"project_digest":evidence.project_digest}),
                        &normalized,
                    ))
                })
                .unwrap()
        };
        assert_eq!(projected(), [true, false]);
        let good_path = out.join("good.bin");
        let body = std::fs::read(&good_path).unwrap();
        std::fs::write(&good_path, b"changed").unwrap();
        assert_eq!(projected(), [false, false]);
        std::fs::write(good_path, body).unwrap();
        let mut changes = args.clone();
        changes["verdict"] = json!("REQUEST_CHANGES");
        assert_eq!(
            validate_result(&store, &c, &identity, &changes, &evidence).unwrap()[0]
                ["current_outcome"],
            "retracted"
        );
        store
            .write(|db| {
                db.execute(
                    "UPDATE runtime_tasks SET plan_json=? WHERE task_id='t'",
                    [json!({"verification":[["python3","-c",probe]]}).to_string()],
                )?;
                Ok(())
            })
            .unwrap();
        assert_eq!(
            validate_result(&store, &c, &identity, &args, &evidence)
                .unwrap_err()
                .code(),
            "invalid_check_retraction"
        );
        let reply = submission_refusal("invalid_check_retraction", None, true);
        assert!(reply["structuredContent"]["hint"]
            .as_str()
            .unwrap()
            .contains("Remove invocation_error"));
        store.write(|db| {
            db.execute(r#"INSERT INTO runtime_nodes VALUES ('t',1,'producer','worker-backend-dev','Implement','[]','["source.txt"]','execution','completed','p','{}')"#, [])?;
            completion::start_review_tx(db, "t", "a", &evidence)
        }).unwrap();
        changes["checks"][0]
            .as_object_mut()
            .unwrap()
            .remove("invocation_error");
        changes["checks"][1]["name"] = json!("separate fixture observation");
        changes["findings"] = json!([{"node":"producer","cross_cutting":false,"files":["source.txt"],"fix":"Handle the second fixture."}]);
        changes["request_key"] = json!("separate-observations");
        let mut report = String::from("# Review\n");
        for section in cortex_core::assignment_brief::skeleton("worker-code-reviewer", "review")
            ["sections"]
            .as_array()
            .unwrap()
        {
            report.push_str(&format!(
                "\n{}\n\nRetained fixture observations.\n",
                section["heading"].as_str().unwrap()
            ));
        }
        changes["report"] = json!(report);
        // An unbound decision is refused identically before publication. A corrected
        // submission can still use the same request key.
        let mut unbound = changes.clone();
        unbound["replacement_decisions"] = json!([{
            "criterion":"A1","failed_receipt":"native-command:bad","corrected_receipt":"native-command:good",
            "decision":"reject","reason":"No authorized proposal."
        }]);
        let preview = check_only(
            &store,
            &c,
            &identity,
            &unbound,
            copy_evidence(&evidence),
            &[],
            true,
        )
        .unwrap();
        assert_eq!(
            preview["code"], "replacement_decision_not_bound",
            "{preview}"
        );
        assert_eq!(preview["field"], "replacement_decisions");
        assert_eq!(
            submit(
                &store,
                &c,
                &identity,
                &unbound,
                copy_evidence(&evidence),
                &[]
            )
            .unwrap_err()
            .code(),
            preview["code"].as_str().unwrap()
        );
        submit(
            &store,
            &c,
            &identity,
            &changes,
            copy_evidence(&evidence),
            &[],
        )
        .unwrap();
        store
            .read(|db| {
                let raw: String = db.query_row(
                    "SELECT result_json FROM runtime_nodes WHERE assignment_ref='a'",
                    [],
                    |r| r.get(0),
                )?;
                let saved: Value = serde_json::from_str(&raw)?;
                assert_eq!(saved["verdict"], "REQUEST_CHANGES");
                assert_eq!(saved["findings"], changes["findings"]);
                assert_eq!(saved["checks"][0]["outcome"], "failed");
                assert_eq!(saved["checks"][0]["tool_call_ref"], "native-command:bad");
                assert!(
                    saved["checks"][0]["closed_by"].is_null()
                        && saved["checks"][0]["retracted_by"].is_null()
                );
                assert_eq!(saved["checks"][1]["outcome"], "passed");
                assert_eq!(saved["checks"][1]["evidence_strength"], "verified");
                assert_eq!(saved["checks"][1]["tool_call_ref"], "native-command:good");
                Ok(())
            })
            .unwrap();
        drop(store);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn native_submission_hands_two_exact_replacements_to_review_but_refuses_a_second_criterion(
    ) {
        use std::io::Write;

        for unresolved_a2 in [false, true] {
            let (root, store, _, _) = fixture("execution");
            let owner = cortex_core::ownership::OwnerEpoch {
                owner: "owner".into(),
                epoch: 1,
            };
            let worker = store.write(|db| {
                db.execute(
                    "UPDATE runtime_tasks SET state='EXECUTING',revision=1,plan_json=? WHERE task_id='t'",
                    [json!({"verification":[["cargo","test"]]}).to_string()],
                )?;
                db.execute("INSERT INTO runtime_nodes
                    VALUES ('t',1,'work','worker-backend-dev','Check criteria','[]','[]','execution','running','a',NULL)", [])?;
                channels::issue_tx(db, "t", &owner, channels::Principal::Worker { assignment: "a" })
            }).unwrap();
            store
                .write(|db| channels::bind_session_tx(db, &worker, "fixture-session"))
                .unwrap();
            let identity = store
                .read(|db| channels::authenticate(db, &worker.channel_id, worker.secret(), true))
                .unwrap();
            std::fs::write(root.join("source.txt"), "checked bytes").unwrap();
            let evidence = crate::native_effects::observe(root.clone()).await.unwrap();
            let digest = evidence.project_digest.as_deref().unwrap();
            let out = store.key().directory().join("t/.native-output");
            cortex_core::store::locks::private_directory(out.parent().unwrap(), true).unwrap();
            cortex_core::store::locks::private_directory(&out, true).unwrap();
            let mut checks = Vec::new();
            for (id, exit) in [
                ("a1-first", 1),
                ("a1-second", 1),
                ("a1-corrected", 0),
                ("a2-failed", 1),
            ] {
                if id == "a2-failed" && !unresolved_a2 {
                    continue;
                }
                let reference = format!("native-command:{id}");
                let filename = format!("{id}.bin");
                let mut file =
                    cortex_core::store::locks::open_private(&out.join(&filename), true, false)
                        .unwrap();
                file.write_all(id.as_bytes()).unwrap();
                file.sync_all().unwrap();
                let receipt = json!({"tool_call_ref":reference,"argv":["cargo","test","--test",id],
                    "cwd":root,"profile":"development","complete":true,"settled":true,"exit_code":exit,
                    "failure":null,"large_output_id":id,"byte_count":id.len(),"revision_digest":digest});
                store.write(|db| {
                    db.execute("INSERT INTO large_outputs VALUES (?,'t',?,'terminal',?,?,?,0,?,NULL,NULL,'fixture')",
                        (id, &worker.channel_id, crate::native_project::digest(id.as_bytes()), filename, id.len() as i64, exit))?;
                    db.execute("INSERT INTO runtime_requests VALUES ('t',?,?,'command_run','bound',?)",
                        (id, &worker.channel_id, receipt.to_string()))?;
                    Ok(())
                }).unwrap();
                let mut check = json!({"name":id,"outcome":if exit == 0 {"passed"} else {"failed"},
                    "tool_call_ref":reference});
                if id == "a1-first" || id == "a1-second" {
                    check["replacement_proposal"] = json!({"criterion":"A1",
                        "corrected_by":"native-command:a1-corrected",
                        "reason":"The corrected test uses the supported fixture binding."});
                }
                checks.push(check);
            }
            let skeleton =
                cortex_core::assignment_brief::skeleton("worker-backend-dev", "execution");
            let mut report = String::from("# Check results\n");
            for section in skeleton["sections"].as_array().unwrap() {
                report.push_str(&format!(
                    "\n{}\n\nRetained fixture observations.\n",
                    section["heading"].as_str().unwrap()
                ));
            }
            let args = json!({"request_key":"submit","report":report,"summary":"Retained check observations.",
                "checks":checks});
            // Even a refused preview with an invalid correction must leave no
            // earlier failure for a later submission to inherit.
            let mut invalid = args.clone();
            invalid["checks"][0]["replacement_proposal"]["corrected_by"] = json!("missing");
            let check = |value| {
                check_only(
                    &store,
                    &worker,
                    &identity,
                    value,
                    copy_evidence(&evidence),
                    &[],
                    false,
                )
                .unwrap()
            };
            let code = "replacement_checkout_binding_required";
            let field = "checks[0].replacement_proposal.corrected_by";
            refusal_details(&worker.channel_id, code, vec![field.to_owned()]);
            let refused = check(&invalid);
            assert_eq!(refused["code"], "invalid_replacement_proposal", "{refused}");
            assert!(
                refused["missing"]
                    .to_string()
                    .contains("native-command:a1-first"),
                "{refused}"
            );
            let preview = check(&args);
            assert_eq!(preview["would_accept"], !unresolved_a2, "{preview}");
            let presented = || {
                store.read(|db| Ok(db.query_row(
                "SELECT count(*) FROM runtime_events WHERE task_id='t' AND type='CHECK_FAILURE_PRESENTED'",
                [], |r| r.get::<_,i64>(0),
            )?)).unwrap()
            };
            assert_eq!(presented(), 0);
            assert!(relieve(&store, &worker, &identity, &args, code)
                .unwrap()
                .is_none());
            assert_eq!(
                refusal_missing(&store, &worker, &identity, &args, code).unwrap(),
                [field]
            );
            let submitted = submit(
                &store,
                &worker,
                &identity,
                &args,
                copy_evidence(&evidence),
                &[],
            );
            assert!(presented() > 0);
            if unresolved_a2 {
                assert_eq!(submitted.unwrap_err().code(), "open_failed_check");
                let items = refusal_missing(&store, &worker, &identity, &args, "open_failed_check")
                    .unwrap()
                    .join("\n");
                assert!(items.contains("native-command:a2-failed"), "{items}");
                store
                    .read(|db| {
                        let (status, result): (String, Option<String>) = db.query_row(
                            "SELECT status,result_json FROM runtime_nodes WHERE assignment_ref='a'",
                            [],
                            |r| Ok((r.get(0)?, r.get(1)?)),
                        )?;
                        assert_eq!(status, "running");
                        assert!(result.is_none());
                        Ok(())
                    })
                    .unwrap();
            } else {
                let submitted = submitted.unwrap();
                assert_eq!(submitted["outcome"], "recorded");
                assert_eq!(submitted["certified"], false);
                store
                    .write(|db| {
                        let (status, raw): (String, String) = db.query_row(
                            "SELECT status,result_json FROM runtime_nodes WHERE assignment_ref='a'",
                            [],
                            |r| Ok((r.get(0)?, r.get(1)?)),
                        )?;
                        let result: Value = serde_json::from_str(&raw)?;
                        assert_eq!(status, "completed");
                        assert_eq!(result["checks"][0]["outcome"], "failed");
                        assert_eq!(result["checks"][1]["outcome"], "failed");
                        assert_eq!(result["checks"][2]["outcome"], "passed");
                        completion::add_review_tx(db, "t", &evidence)?;
                        let packet = crate::native_driver::review_packet::draft_for_test(
                            db,
                            "t",
                            "_review_1",
                            root.clone(),
                            copy_evidence(&evidence),
                        )?;
                        let replacement = &packet["replacement_reviews"];
                        assert_eq!(replacement["status"], "pending");
                        let items = replacement["items"].as_array().unwrap();
                        assert_eq!(items.len(), 2);
                        for (item, failed) in items
                            .iter()
                            .zip(["native-command:a1-first", "native-command:a1-second"])
                        {
                            assert_eq!(item["criterion"], "A1");
                            assert_eq!(item["failed_receipt"], failed);
                            assert_eq!(item["corrected_receipt"], "native-command:a1-corrected");
                            assert_eq!(item["assignment_ref"], "a");
                            assert_eq!(item["project_digest"], digest);
                            assert_eq!(item["revision"], 1);
                            assert_eq!(item["report_ref"], submitted["report_ref"]);
                            assert_eq!(item["report_digest"], result["report_digest"]);
                        }
                        Ok(())
                    })
                    .unwrap();
            }
            drop(store);
            std::fs::remove_dir_all(root).unwrap();
        }
    }

    #[tokio::test]
    async fn review_coverage_rebind_refreshes_the_packet_after_reading_new_bytes() {
        review_coverage_rebind(true, false).await;
    }

    #[tokio::test]
    async fn review_coverage_rebind_preserves_a_real_gap_on_unchanged_bytes() {
        review_coverage_rebind(false, false).await;
    }

    #[tokio::test]
    async fn review_coverage_rebind_check_only_does_not_refresh_the_packet() {
        review_coverage_rebind(true, true).await;
    }

    async fn review_coverage_rebind(changed: bool, preview: bool) {
        let (root, store, _, _) = fixture("review");
        let owner = cortex_core::ownership::OwnerEpoch {
            owner: "owner".into(),
            epoch: 1,
        };
        let path = root.join("review.md");
        std::fs::write(&path, "original").unwrap();
        let initial = crate::native_effects::observe(root.clone()).await.unwrap();
        let c = store.write(|db| {
            db.execute("UPDATE runtime_tasks SET state='REVIEWING',revision=1,plan_json='{}' WHERE task_id='t'", [])?;
            db.execute("INSERT INTO runtime_nodes VALUES ('t',1,'_review_1','worker-code-reviewer','Review','[]','[\"**\"]','review','running','a',NULL)", [])?;
            let c = channels::issue_tx(db, "t", &owner, channels::Principal::Worker { assignment: "a" })?;
            channels::bind_session_tx(db, &c, "coverage-review")?;
            lifecycle::event_tx(db, "t", "REVIEW_PACKET", json!({
                "assignment_ref":"a","node":"_review_1","binding":{"kind":"checkout"},
                "packet":{"changed_files":{"complete":true,"attribution_complete":true,
                    "files":[{"path":"review.md","change":"modified","required":true,
                        "current_sha256":crate::native_project::current_sha256(&root, "review.md").unwrap()}]}}
            }))?;
            completion::start_review_tx(db, "t", "a", &initial)?;
            Ok(c)
        }).unwrap();
        let i = store
            .read(|db| channels::authenticate(db, &c.channel_id, c.secret(), true))
            .unwrap();
        if changed {
            std::fs::write(&path, "updated").unwrap();
            crate::native_project::execute(
                &store,
                &i,
                &c,
                "project_read",
                &json!({"path":"review.md"}),
                false,
                &root,
                false,
            )
            .unwrap();
        }
        let evidence = crate::native_effects::observe(root.clone()).await.unwrap();
        let args = json!({"request_key":"review-1","verdict":"APPROVE","checks":[],
            "summary":"Reviewed the change.","report":"# Review\n\n## Coverage\n\nChecked.\n\n## Findings\n\nNone.\n\n## Verdict\n\nAPPROVE"});
        let gaps = || {
            store
                .read(|db| completion::review_coverage_missing_tx(db, "t", "a", &args))
                .unwrap()
        };
        assert_eq!(gaps().len(), 1);
        if preview {
            let result = check_only(&store, &c, &i, &args, evidence, &[], true).unwrap();
            assert_eq!(result["code"], "review_file_coverage_required");
            assert_eq!(result["submitted"], false);
        } else {
            let error = submit(&store, &c, &i, &args, evidence, &[]).unwrap_err();
            assert_eq!(
                error.code(),
                if changed {
                    "review_project_revision_changed"
                } else {
                    "review_file_coverage_required"
                }
            );
        }
        let refreshed = changed && !preview;
        assert_eq!(gaps().is_empty(), refreshed);
        store.read(|db| {
            for kind in ["REVIEW_STARTED", "REVIEW_PACKET"] {
                let count: i64 = db.query_row("SELECT count(*) FROM runtime_events WHERE task_id='t' AND type=?", [kind], |r| r.get(0))?;
                assert_eq!(count, if refreshed { 2 } else { 1 });
            }
            let running: bool = db.query_row("SELECT status='running' AND result_json IS NULL FROM runtime_nodes WHERE assignment_ref='a'", [], |r| r.get(0))?;
            assert!(running);
            Ok(())
        }).unwrap();
        drop(store);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn verdict_recheck_uses_fresh_bytes_of_the_leased_review_files() {
        let (root, store, _, _) = fixture("review");
        std::fs::write(root.join("shared.md"), "reviewed").unwrap();
        let mut evidence = EvidenceSnapshot::default();
        store.write(|db| {
            db.execute("UPDATE runtime_tasks SET state='REVIEWING' WHERE task_id='t'", [])?;
            db.execute(
                "INSERT INTO runtime_nodes
                 SELECT task_id,revision,'_review_1','worker-code-reviewer','Review','[]','[]','review','running','a',NULL
                 FROM runtime_tasks WHERE task_id='t'",
                [],
            )?;
            lifecycle::event_tx(db, "t", "REVIEW_PACKET", json!({
                "assignment_ref":"a",
                "binding":{"kind":"task_files","paths":["shared.md"]}
            }))?;
            evidence.task_files = crate::native_change_set::identify(
                &root, ["shared.md".to_owned()].into_iter().collect(),
            );
            completion::start_review_tx(db, "t", "a", &evidence)
        }).unwrap();
        std::fs::write(root.join("other.md"), "written by a different task").unwrap();
        let prepare = || {
            store
                .read(|db| ReviewInput::read(db, "t", "a"))
                .unwrap()
                .prepare(root.clone(), None)
                .unwrap()
        };
        let mut check = |key, review: &PreparedReview| {
            store
                .write(|db| review_revision_refusal(db, review, "t", "a", key, &mut evidence))
                .map(|refusal| refusal.map(|error| error.code()))
                .map_err(|error| error.code())
        };
        let original = prepare();
        assert!(original.refresh.is_none());
        assert_eq!(check("verdict", &original), Ok(None));
        std::fs::write(root.join("shared.md"), "changed after preflight").unwrap();
        assert_eq!(
            check("verdict", &original),
            Err("review_revision_unavailable")
        );
        assert_eq!(
            check("verdict", &prepare()),
            Ok(Some("review_project_revision_changed"))
        );
        assert_eq!(
            check("verdict", &prepare()),
            Ok(Some("review_resubmit_required"))
        );
        assert_eq!(check("new verdict", &prepare()), Ok(None));
        drop(store);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn sprint_change_requests_refuse_empty_findings_and_never_relax_unsafe_paths() {
        let (root, store, c, i) = fixture("review");
        store.write(|db| {
            db.execute(
                "INSERT INTO runtime_nodes
                 SELECT task_id,revision,'_plan_review_1','worker-code-reviewer','Review','[]','[]','review','running','a',NULL
                 FROM runtime_tasks WHERE task_id='t'",
                [],
            )?;
            let plan = lifecycle::event_tx(db, "t", lifecycle::sprint_planning::SUBMITTED, json!({"tasks":[{"key":"work"}]}))?;
            lifecycle::event_tx(db, "t", "SPRINT_PLAN_REVIEW_SCHEDULED", json!({"node":"_plan_review_1","plan_event":plan}))?;
            Ok(())
        }).unwrap();
        let mut args = json!({"verdict":"REQUEST_CHANGES","report":"r","summary":"s","checks":[]});
        let relief = Relief {
            allow_review_findings_scope: true,
            ..Relief::default()
        };
        let evidence = EvidenceSnapshot::default();
        let refusal = |args: &Value| {
            let mut evidence = copy_evidence(&evidence);
            validate_result_with(&store, &c, &i, args, &mut evidence, Some(&relief), false)
                .unwrap_err()
                .code()
        };
        assert_eq!(refusal(&args), "sprint_review_findings_required");
        args["findings"] = json!([]);
        assert_eq!(refusal(&args), "sprint_review_findings_required");
        args["findings"] = json!([{"node":"work","files":["../outside"],"fix":"Name the verification criterion","cross_cutting":false}]);
        assert_eq!(refusal(&args), "review_findings_reference");
        store.read(|db| {
                let findings=[json!({"node":"work","type":"evidence","files":["src.rs"],"cross_cutting":true,"fix":"Review the proposal.","evidence_files":["../outside"]})];
                let errors=lifecycle::review::finding_scope_errors(db,"t","a",&findings,true)?;
                assert_eq!(errors.references.len(),2);
                assert!(errors.references[0].contains("evidence_files"));
                assert!(errors.references[1].contains("execution evidence must name a node"));
                Ok(())
            }).unwrap();
        drop(store);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn review_finding_evidence_does_not_widen_repair_scope() {
        let (root, store, _, _) = fixture("review");
        store.write(|db| {
            for (node, scope) in [
                ("inventory_doc", json!(["README.md","docs/SOUND-INVENTORY.md"])),
                ("mix_demo", json!(["episodes/sound-demo/**","package.json"])),
                ("sfx_library", json!(["database/**","package.json"])),
            ] {
                db.execute(
                    "INSERT INTO runtime_nodes SELECT task_id,revision,?1,'worker-general','Work','[]',?2,'execution','completed',NULL,NULL
                     FROM runtime_tasks WHERE task_id='t'",
                    (node, scope.to_string()),
                )?;
            }
            db.execute("INSERT INTO runtime_nodes SELECT task_id,revision,'_review_1','worker-code-reviewer','Review','[]','[]','review','running','a',NULL
                         FROM runtime_tasks WHERE task_id='t'", [])?;
            let validate = |node: &str, files: &[&str], evidence: Value| {
                lifecycle::review::finding_scope_errors(db,"t","a",&[
                    json!({"node":node,"files":files,"evidence_files":evidence,"fix":"repair","cross_cutting":false})
                ],true)
            };
            let demo = validate("inventory_doc", &["episodes/sound-demo/dialogue-manifest.json", "episodes/sound-demo/checks.json","series/voice-casting/lock-v1.md"], json!([]))?;
            assert_eq!(demo.files.len(),3);
            assert!(demo.files[..2].iter().all(|item| item.ends_with("(matching current repair node: mix_demo)")));
            assert!(
                demo.files[2].contains("(no current repair node covers this path; keep this defect as a finding and set cross_cutting to true"),
                "{}",
                demo.files[2]
            );
            let inventory = validate("sfx_library",&["docs/SOUND-INVENTORY.md"],json!([]))?;
            assert!(inventory.files[0].ends_with("(matching current repair node: inventory_doc)"));
            let packages = validate("inventory_doc",&["package.json","database/package.json"],json!([]))?;
            assert!(packages.files[0].ends_with("(matching current repair nodes: mix_demo, sfx_library)"));
            assert!(packages.files[1].ends_with("(matching current repair node: sfx_library)"));
            let allowed = validate("inventory_doc",&["docs/SOUND-INVENTORY.md"],json!(["database/package.json"]))?;
            assert!(allowed.files.is_empty() && allowed.references.is_empty());
            for invalid in [json!(["../unsafe"]),json!([42]),json!("invalid")] {
                assert!(!validate("inventory_doc",&["README.md"],invalid)?.references.is_empty());
            }
            Ok(())
        }).unwrap();
        drop(store);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn missing_device_evidence_binds_to_the_current_repair_result() {
        let (root, store, _, _) = fixture("review");
        store.write(|db| {
            let node = "_fix_2_rebuild_and_retest";
            let report = "r_0123456789ab";
            let result = json!({"report_ref":report,"checks":[
                {"name":"device","tool_call_ref":"receipt-a"},{"name":"device","tool_call_ref":"receipt-b"}
            ]});
            db.execute(
                "INSERT INTO runtime_nodes SELECT task_id,revision,?1,'worker-general','Retest','[]','[]','execution','completed',NULL,?2
                 FROM runtime_tasks WHERE task_id='t'",
                (node, result.to_string()),
            )?;
            db.execute("INSERT INTO runtime_nodes SELECT task_id,revision,'_review_2','worker-code-reviewer','Review','[]','[]','review','running','a',NULL
                         FROM runtime_tasks WHERE task_id='t'", [])?;
            lifecycle::event_tx(db, "t", "REVIEW_PACKET", json!({
                "assignment_ref":"a","packet":{"predecessor_reports":[{"node":node,"report_id":report}]}
            }))?;
            let validate = |f| lifecycle::review::finding_scope_errors(db,"t","a",&[f],true);
            let candidate = json!({"type":"evidence","node":node,"files":[],"cross_cutting":false,"fix":"Supply full phone replies."});
            let mut receipt = candidate.clone();
            receipt["check_id"] = json!("receipt-a");
            receipt["report_ref"] = json!(report);
            assert!(validate(receipt)?.references.is_empty());
            assert!(validate(candidate.clone())?.references.is_empty());
            for (field, value) in [("report_ref",json!("r_other")),("check_id",json!("device")),("files",json!(["../unsafe"])),("cross_cutting",json!(true)),("fix",json!(" ")),("node",json!("unrelated"))] {
                let mut invalid = candidate.clone();
                invalid[field] = value;
                assert!(!validate(invalid)?.references.is_empty(), "{field}");
            }
            let revision: i64 = db.query_row("SELECT revision FROM runtime_tasks WHERE task_id='t'", [], |row| row.get(0))?;
            for issued in [revision - 1, revision] {
                lifecycle::event_tx(db, "t", "REVIEW_PACKET", json!({
                    "assignment_ref":"a", "packet":{
                        "predecessor_reports":[{"node":node,"report_id":report}],
                        "evidence_finding_revision":issued, "evidence_finding_targets":{(node):report}
                    }
                }))?;
                assert_eq!(validate(candidate.clone())?.references.is_empty(), issued == revision);
            }
            db.execute("UPDATE runtime_nodes SET result_json=? WHERE task_id='t' AND node_id=?", (json!({"report_ref":"r_new_report"}).to_string(),node))?;
            let rejected=validate(candidate.clone())?;
            assert_eq!(rejected.references.len(),1);
            assert!(rejected.references[0].contains("no bindable execution result"));
            let mut repair = candidate;
            repair.as_object_mut().unwrap().remove("type");
            assert!(validate(repair)?.references.iter().any(|message| message.contains("non-empty array")));
            Ok(())
        }).unwrap();
        drop(store);
        std::fs::remove_dir_all(root).unwrap();
    }

    /// Owner stores (audit 2026-11-22): `review_coverage_unfinished`,
    /// `assignment_blocker_required`, `open_failed_check` and others were refused
    /// without bound inside one turn. The second identical refusal is relieved: a
    /// review is recorded INCOMPLETE with the parts disclosed, a failed check makes
    /// the assignment failed with that check as its blocker; never a pass.
    #[test]
    fn the_second_identical_refusal_is_relieved_never_as_a_pass() {
        let (root, store, c, i) = fixture("review");
        let args = json!({"verdict":"INCOMPLETE","report":"r","summary":"s","checks":[],
            "not_covered":[{"item":"channels/life-is-broken/README.md","reason":"not read yet"}]});
        let code = "review_coverage_unfinished";
        let items = vec!["channels/life-is-broken/README.md".to_string()];
        assert!(relieve(&store, &c, &i, &args, code).unwrap().is_none());
        // A different item set is a different loop.
        record_refusal(&store, &c, &i, code, Some(&["other".to_string()]), &[]).unwrap();
        assert!(relieve(&store, &c, &i, &args, code).unwrap().is_none());
        record_refusal(&store, &c, &i, code, Some(&items), &[]).unwrap();
        let (relieved, relief, action, missing) =
            relieve(&store, &c, &i, &args, code).unwrap().unwrap();
        assert_eq!(action, "disclosed");
        assert_eq!(missing, items);
        assert_eq!(relieved["verdict"], "INCOMPLETE");
        assert_eq!(relieved["not_covered"][0]["blocker"], "other_role_work");
        assert_eq!(relief.limits[0]["outcome"], "unverified");
        assert_eq!(relief.limits[0]["source"], "runtime");
        assert!(lifecycle::review::unfinished_coverage(&relieved).is_empty());
        // Finding attribution gets exactly one correction turn. The next
        // identical refusal keeps the original payload for conservative
        // lifecycle re-planning instead of inventing replacement findings.
        let malformed = json!({"verdict":"REQUEST_CHANGES","report":"r","summary":"s","checks":[],
            "findings":[{"node":"work","files":["outside.txt"],"fix":"repair"}]});
        let finding_items =
            vec!["finding 1 (work): outside.txt is outside the effective scope [src]".to_string()];
        assert!(relieve(&store, &c, &i, &malformed, "review_findings_scope")
            .unwrap()
            .is_none());
        refusal_details(
            &c.channel_id,
            "review_findings_scope",
            finding_items.clone(),
        );
        record_refusal(
            &store,
            &c,
            &i,
            "review_findings_scope",
            Some(&finding_items),
            &[],
        )
        .unwrap();
        let (preserved, finding_relief, action, _) =
            relieve(&store, &c, &i, &malformed, "review_findings_scope")
                .unwrap()
                .unwrap();
        assert_eq!(action, "disclosed");
        assert_eq!(preserved["verdict"], "REQUEST_CHANGES");
        assert_eq!(preserved["findings"], malformed["findings"]);
        assert!(finding_relief.allow_review_findings_scope);
        // An APPROVE carrying an open failed check becomes INCOMPLETE, never a pass.
        let approve = json!({"verdict":"APPROVE","report":"r","summary":"s","checks":[]});
        for _ in 0..2 {
            record_refusal(&store, &c, &i, "open_failed_check", None, &[]).unwrap();
        }
        let (relieved, _, action, _) = relieve(&store, &c, &i, &approve, "open_failed_check")
            .unwrap()
            .unwrap();
        assert_eq!(action, "failed_assignment");
        assert_eq!(relieved["verdict"], "INCOMPLETE");
        // Checkout drift is never the reviewer's to correct and is never relieved.
        for _ in 0..3 {
            record_refusal(
                &store,
                &c,
                &i,
                "review_project_revision_unstable",
                None,
                &[],
            )
            .unwrap();
        }
        assert!(
            relieve(&store, &c, &i, &approve, "review_project_revision_unstable")
                .unwrap()
                .is_none()
        );
        drop(store);
        std::fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn unread_relief_requires_a_verified_gap_in_the_current_attempt() {
        let (root, store, c, i) = fixture("execution");
        let args = json!({"report":"r","summary":"s","checks":[]});
        let code = "required_reports_unread";
        record_refusal(&store, &c, &i, code, None, &[]).unwrap();
        assert!(relieve(&store, &c, &i, &args, code).unwrap().is_none());
        drop(store);
        std::fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn an_unsubstantiated_tool_blocker_leaves_the_attempt_active() {
        let (root, store, c, i) = fixture("execution");
        let code = "tool_blocker_evidence_required";
        let evidence = EvidenceSnapshot::default();
        let mut args = json!({"report":"# Work\n\nThe source is read.","summary":"Work remains.",
            "assignment_outcome":"failed","objective_status":"partial",
            "remaining":["Implement and verify the change"],"checks":[],
            "blocker":{"kind":"tool_unavailable","detail":"The source is read. Implementation and verification remain."}});
        for _ in 0..SAME_REFUSAL_LIMIT {
            let error = validate_result(&store, &c, &i, &args, &evidence).unwrap_err();
            assert_eq!(error.code(), code);
            assert!(correctable(code));
            assert!(relieve(&store, &c, &i, &args, code).unwrap().is_none());
            record_refusal(&store, &c, &i, code, None, &[]).unwrap();
        }
        let reply = refusal_reply_with(code, None);
        assert_eq!(reply["structuredContent"]["recorded"], false);
        assert_eq!(reply["structuredContent"]["field"], "blocker.capability");
        args["blocker"]["capability"] = json!("  ");
        assert_eq!(
            validate_result(&store, &c, &i, &args, &evidence)
                .unwrap_err()
                .code(),
            code
        );
        args["blocker"] = json!({"kind":"tool_unavailable","capability":"project test runner",
            "detail":"The command returned executable not found. The scoped tools cannot install it."});
        // A named capability still needs an observed failure of this attempt.
        let unobserved = lifecycle::capability_claim::UNOBSERVED_CODE;
        assert_eq!(
            validate_result(&store, &c, &i, &args, &evidence)
                .unwrap_err()
                .code(),
            unobserved
        );
        // A refused tool call on this channel is that observation.
        note_tool_refusal(&c.channel_id);
        assert!(validate_result(&store, &c, &i, &args, &evidence).is_ok());
        drop(store);
        std::fs::remove_dir_all(root).unwrap();
    }

    /// Owner store 2026-12-11: a worker failed with `tool_unavailable` "Execution
    /// capacity" although nothing had failed. The refusal keeps the session and tells
    /// it its tools are available; after two such refusals the claim is recorded as is.
    #[test]
    fn an_evidence_free_capability_blocker_is_refused_twice_then_recorded() {
        let (root, store, c, i) = fixture("execution");
        let code = lifecycle::capability_claim::UNOBSERVED_CODE;
        let evidence = EvidenceSnapshot::default();
        let args = json!({"report":"# Work\n\nThe source is read.","summary":"Work remains.",
            "assignment_outcome":"failed","objective_status":"partial",
            "remaining":["Implement and verify the change"],"checks":[],
            "blocker":{"kind":"tool_unavailable","capability":"Execution capacity",
                "detail":"This execution ended before implementation and verification could be completed; no technical access refusal was observed."}});
        for _ in 0..lifecycle::capability_claim::REFUSAL_LIMIT {
            let error = validate_result(&store, &c, &i, &args, &evidence).unwrap_err();
            assert_eq!(error.code(), code);
            assert!(correctable(code));
            assert!(relieve(&store, &c, &i, &args, code).unwrap().is_none());
            record_refusal(&store, &c, &i, code, None, &[]).unwrap();
        }
        let reply = refusal_reply_with(code, None);
        let message = reply["structuredContent"]["message"].as_str().unwrap();
        assert_eq!(reply["structuredContent"]["recorded"], false);
        assert_eq!(reply["structuredContent"]["field"], "blocker");
        assert!(
            message.contains("Nothing ended this assignment"),
            "{message}"
        );
        assert!(message.contains("your tools are available"), "{message}");
        assert!(
            message.contains("reconcile the recorded outcome"),
            "{message}"
        );
        assert!(validate_result(&store, &c, &i, &args, &evidence).is_ok());
        drop(store);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn an_execution_worker_with_an_open_failed_check_fails_with_that_check_as_blocker() {
        let (root, store, c, i) = fixture("execution");
        let args = json!({"report":"r","summary":"s","checks":[{"name":"tests","outcome":"failed","tool_call_ref":"f"}]});
        for _ in 0..2 {
            record_refusal(&store, &c, &i, "open_failed_check", None, &[]).unwrap();
        }
        let (relieved, _, action, _) = relieve(&store, &c, &i, &args, "open_failed_check")
            .unwrap()
            .unwrap();
        assert_eq!(action, "failed_assignment");
        assert_eq!(relieved["assignment_outcome"], "failed");
        assert_eq!(relieved["blocker"]["kind"], "other_role_work");
        assert_eq!(relieved["checks"][0]["outcome"], "failed");
        assert_eq!(relieved["blocker"]["derived"], "checks_unresolved");
        // A failed outcome without a dead end is recorded with one.
        let failed = json!({"report":"r","summary":"s","checks":[],"assignment_outcome":"failed"});
        for _ in 0..2 {
            record_refusal(&store, &c, &i, "assignment_blocker_required", None, &[]).unwrap();
        }
        let (relieved, _, _, _) = relieve(&store, &c, &i, &failed, "assignment_blocker_required")
            .unwrap()
            .unwrap();
        assert!(lifecycle::review::valid_blocker(
            &relieved["blocker"]["kind"]
        ));
        assert_eq!(relieved["blocker"]["derived"], "turn_not_finished");
        // A check without a blocker is recorded unverified with the runtime's disclosure.
        let unblocked =
            json!({"report":"r","summary":"s","checks":[{"name":"live","outcome":"not_run"}]});
        for _ in 0..2 {
            record_refusal(&store, &c, &i, "check_blocker_required", None, &[]).unwrap();
        }
        let (relieved, _, action, _) =
            relieve(&store, &c, &i, &unblocked, "check_blocker_required")
                .unwrap()
                .unwrap();
        assert_eq!(action, "disclosed");
        assert_eq!(relieved["checks"][0]["outcome"], "not_run");
        assert!(relieved["checks"][0]["blocker"]
            .as_str()
            .is_some_and(|b| !b.is_empty()));
        drop(store);
        std::fs::remove_dir_all(root).unwrap();
    }
}
#[test]
fn replacement_candidate_work_set_refusal_names_the_submitted_field() {
    let checks = vec![
        json!({"tool_call_ref":"old","outcome":"failed","evidence_strength":"verified",
                "replacement_proposal":{"criterion":"Same check","corrected_by":"candidate","reason":"Corrected invocation"}}),
        json!({"tool_call_ref":"candidate","outcome":"passed","evidence_strength":"verified",
                "revision_binding":{"kind":"work_set"}}),
    ];
    let error = validate_replacement_proposals(
        &checks,
        &checks,
        &[],
        None,
        &EvidenceSnapshot::default(),
        "replacement-fixture",
    )
    .unwrap_err();
    let missing = REFUSAL_DETAILS
        .lock()
        .unwrap()
        .remove("replacement-fixture")
        .map(|(_, items)| items);
    let reply = refusal_reply_with(error.code(), missing);
    assert_eq!(
        reply["structuredContent"]["field"],
        "checks[0].replacement_proposal.corrected_by"
    );
    assert_eq!(reply["structuredContent"]["actual_binding"], "work_set");
    assert_eq!(reply["structuredContent"]["required_binding"], "checkout");
}

/// Owner stores 2026-12-11: a successor cited its predecessor's receipts as passed
/// checks; the preview said would_accept with no evidence note and the recorded reply
/// was silent while both checks became unverified. Both replies now name them.
#[cfg(test)]
#[test]
fn accepting_replies_name_claimed_passes_kept_unverified() {
    let checks = [
        json!({"name":"Editorial binding rerun","outcome":"unverified","claimed_outcome":"passed",
            "evidence_gap":"foreign_attempt","tool_call_ref":"native-command:08fdbef69075-243c171f2c34"}),
        json!({"name":"Unit tests","outcome":"passed","evidence_strength":"verified",
            "tool_call_ref":"native-command:aaaaaaaaaaaa-bbbbbbbbbbbb"}),
    ];
    let mut reply = json!({"outcome":"recorded"});
    note_unverified_claims(&mut reply, &checks);
    let items = reply["unverified_claims"].as_array().unwrap();
    assert_eq!(items.len(), 1, "{reply}");
    let item = items[0].as_str().unwrap();
    assert!(item.starts_with(
        "Editorial binding rerun [native-command:08fdbef69075-243c171f2c34]: an earlier attempt's receipt."
    ));
    assert!(item.contains("run it once in this attempt"), "{item}");
    let mut clean = json!({"outcome":"recorded"});
    note_unverified_claims(&mut clean, &checks[1..]);
    assert!(clean.get("unverified_claims").is_none());
}

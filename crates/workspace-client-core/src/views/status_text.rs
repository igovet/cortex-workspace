//! Plain-language status and resource-wait copy from the Workspace view contract.
use std::borrow::Cow;

pub const GENERIC_STATUS: &str =
    "This step stopped for a reason the app cannot describe. Open the task for details";

pub const STATUS_TEXT: &[(&str, &str)] = &[
    ("turn_interrupted", "The turn was interrupted"),
    ("native_session_outcome_unknown", "The app stopped while this task ran, so how its engine session ended is not known"),
    ("native_control_outcome_unknown", "Whether your last stop, pause or message took effect is not known"),
    ("native_shutdown_unconfirmed", "The engine's exit could not be confirmed"),
    ("session_already_provisioned", "Checking the existing engine session before continuing"),
    ("native_exit_recheck_timeout", "Still waiting for the engine to exit or its commands to finish after 15 seconds. Cortex will keep checking"),
    ("native_answer_delivery_outcome_unknown", "Whether your answer reached the task is not known"),
    ("native_outside_outcome_unknown", "Whether an approved command or write outside the sandbox finished is not known"),
    ("native_verification_outcome_unknown", "Whether the final check finished is not known"),
    ("legacy_effect_outcome_unknown", "Whether a command started by an earlier version of the app finished is not known"),
    ("native_recovery_failed", "The app could not restore this task after a restart"),
    ("native_continuation_unavailable", "The task could not continue with its next step"),
    ("native_session_start_failed", "A worker session could not start"),
    ("native_session_lost", "The engine session was lost"),
    ("coordinator_session_start_failed", "The coordinator session could not start"),
    ("native_progress_limit", "The task reached its limit of steps"),
    ("native_driver_progress_limit", "The task reached its limit of steps"),
    ("coordinator_no_progress_limit", "The coordinator stopped making progress"),
    ("review_incomplete", "The review is incomplete"),
    ("review_blocked", "The independent review blocked this result"),
    ("review_changes_without_findings", "The review requested changes without identifying findings"),
    ("review_findings_unowned", "The review found problems in files no current step covers"),
    ("review_project_revision_changed", "The project changed while it was being reviewed"),
    ("review_project_revision_unstable", "The project kept changing during review"),
    ("review_cycle_limit", "The review reached its retry limit"),
    ("review_no_progress", "Fixes and reviews stopped making progress"),
    ("review_coverage_unfinished", "The review left parts unchecked"),
    ("review_block_findings_required", "The review blocked the result without naming findings"),
    ("assignment_blocker_required", "A failed step did not say what stopped it"),
    ("assignment_worktree_conflict_changed", "The assignment's worktree changed while it was being reconciled"),
    ("missing_access", "Needs access or a permission the agent does not have"),
    ("owner_decision", "Needs your decision"),
    ("other_role_work", "Needs work from another role"),
    ("tool_unavailable", "A required tool is unavailable"),
    ("review_required", "A review is still required"),
    ("review_resubmit_required", "The review result has to be submitted again"),
    ("review_verdict_required", "The review gave no verdict"),
    ("review_file_coverage_required", "The review did not cover every changed file"),
    ("review_not_covered_required", "The review left some items unchecked"),
    ("review_not_independent", "The review was not independent of the work"),
    ("review_revision_unavailable", "The reviewed version is no longer available"),
    ("review_predecessor_reports_required", "The review needs the earlier reports"),
    ("review_already_bound", "This review already belongs to another result"),
    ("review_in_progress", "A review is in progress"),
    ("review_in_flight", "A review is in progress"),
    ("automatic_acceptance_blocked", "Automatic acceptance needs your decision"),
    ("automatic_acceptance_required", "The result still needs to be accepted"),
    ("automatic_continuation_pending", "Preparing the next automatic step"),
    ("automatic_continuation_paused", "Automatic continuation is paused"),
    ("automatic_continuation", "Continuing automatically"),
    ("automatic_evidence_missing", "Evidence the automatic step needs is missing"),
    ("automatic_required_check_missing", "A check the automatic step needs has not been recorded"),
    ("automatic_finish_unavailable", "The task cannot be finished automatically"),
    ("automatic_queue_unavailable", "The automatic queue is unavailable"),
    ("automatic_real_decision_pending", "A decision from you is pending"),
    ("automatic_stop", "Automatic mode stopped"),
    ("outcome_unknown", "The outcome could not be confirmed"),
    ("task_content_unknown", "The task contents could not be confirmed"),
    ("task_files_changed", "The task files changed after this result"),
    ("workspace_drift", "The workspace changed after this result"),
    ("stale_result", "This result is out of date"),
    ("continuation_limit", "Automatic continuation reached its limit"),
    ("continuation_cap", "Automatic continuation reached its limit"),
    ("continuation_binding_lost", "The task lost track of what to continue"),
    ("continuation_required", "The task has to continue before it can finish"),
    ("answer_continuation_unconfirmed", "Whether your answer let the task continue could not be confirmed"),
    ("external_blocker", "Something outside the task is blocking it"),
    ("owner_blocker", "Another automatic attempt would not change this"),
    ("settlement_blocked", "The task cannot be settled yet"),
    ("queue_blocked", "The queue cannot continue yet"),
    ("start_refused", "The task could not be started"),
    ("owner_integration", "The result is waiting for you to finish it"),
    ("owner_accepted", "You accepted this result; confirm how to finish it"),
    ("owner_paused", "Paused by you"),
    ("owner_pause", "Paused by you"),
    ("owner_stopped", "Stopped by you"),
    ("owner_resolved", "Resolved by you"),
    ("authority_lost", "The task lost its permission to continue"),
    ("authorization_required", "Your permission is needed"),
    ("active_writer_conflict", "Another task is changing the same files"),
    ("no_ready_nodes", "No step is ready to run"),
    ("no_available_route", "No engine is available for this step"),
    ("no_model_listed_for_review", "No model may review this work. Add Review to a model's Preferred work in Settings › Engines and models"),
    ("no_model_listed_for_work_kind", "No model may do this kind of work. Add it to a model's Preferred work in Settings › Engines and models"),
    ("pinned_route_unavailable", "The engine chosen for this step is not available"),
    ("user_requested_route_unavailable", "The engine you chose is not available"),
    ("portable_coordinator_unavailable", "No engine is available to coordinate this task"),
    ("native_route_authorization_unavailable", "The engine for this step is not authorised"),
    ("native_route_executable_unavailable", "The engine program for this step is not installed"),
    ("native_task_route_unavailable", "The engine for this task is not available"),
    ("auto_route_unavailable", "Auto has no allowed model for this task right now. It tries again when one is available"),
    ("engine_authentication_required", "The engine needs you to sign in"),
    ("engine_quota_exhausted", "The engine's usage limit has been reached"),
    ("engine_unavailable", "The engine is not available"),
    ("engine_launch_failed", "The engine could not start"),
    ("engine_launch_retrying", "Starting the engine again"),
    ("connection_unavailable", "The connection is not available"),
    ("lost_worker_termination_unconfirmed", "A worker process was lost and its end could not be confirmed"),
    ("lost_worker_action_outcome_unknown", "Whether an action of a lost worker finished is not known"),
    ("native_answer_delivery_unconfirmed", "Whether your answer reached the task could not be confirmed"),
    ("native_guidance_delivery_unknown", "Whether your message reached the worker is not known"),
    ("verification_failed", "The final verification failed"),
    ("verification_review_revision_changed", "The project changed after the review, so the result has to be reviewed and verified again"),
    ("project_revision_unavailable", "The current state of the project could not be read"),
    ("unsafe_storage", "The task's saved records are not stored safely, so they are not used"),
    ("completion_unresolved_worker_check", "A worker's failed check was never resolved, so the work could not be confirmed as complete"),
    ("completion_dropped_failed_check", "A failed check was left out of the final result, so the work could not be confirmed as complete"),
    ("completion_worker_check_unverified", "A worker's check could not be verified, so the work could not be confirmed as complete"),
    ("coordinator_prompt_failed", "The coordinator's engine failed while it was working"),
    ("cancelled_worker_stopping", "Waiting for a cancelled worker to stop. The coordinator cancelled it to change the plan"),
    ("check_preflight_unavailable", "A check could not be prepared"),
    ("check_blocker_required", "A check marked not run gave no reason"),
    ("not_run", "Not run"),
    ("unverified", "Unverified"),
    ("not_started", "Not started"),
    ("waiting_for_files", "Waiting for another task to release files"),
    ("waiting_for_sprint_turn", "Waiting for a turn in the sprint queue"),
    ("automatic_continuation_unavailable", "Automatic continuation is unavailable"),
    ("workspace_unobservable", "The workspace could not be read"),
    ("task_paused", "Task paused"),
    ("task_stopped", "Task stopped"),
    ("task_stopped_for_question", "The task stopped to ask you a question"),
    ("task_not_paused", "The task is not paused"),
    ("task_not_resumable", "The task cannot be resumed"),
    ("task_archived", "Restore the task first."),
    ("task_not_closed", "Only a closed task can be returned for rework."),
    ("stale_epoch", "The task owner changed. Refresh it before sending."),
    ("rework_pending", "A task returned for rework is not closed yet."),
    ("rework_target_unavailable", "The task’s target branch is unavailable."),
    ("rework_target_not_checked_out", "Check out the task’s target branch in the project folder first."),
    ("rework_target_changed", "The target branch changed. Refresh before sending."),
    ("native_execution_binding_invalid", "Could not confirm which execution to reopen."),
    ("task_not_stoppable", "The task cannot be stopped"),
    ("user_input", "Waiting for your answer"),
    ("revision_conflict", "Another change was made first; read the latest and try again"),
    ("stale_version", "The page is out of date; read the latest and try again"),
    ("partial_effect", "Only part of this finished"),
    ("project_folder_missing", "The project folder is missing"),
    ("worktree_git_required", "A separate worktree needs a Git repository. Initialize Git or choose Project folder."),
    ("project_branch_changed", "The project is on another branch. Reopen the original branch in Git or edit the task to confirm the current branch."),
    ("worktree_branch_unavailable", "The selected local branch changed or is unavailable. Refresh and retry, or edit the task’s working folder."),
    ("worktree_branch_occupied", "The selected branch is already checked out. Free that branch or edit the task’s working folder."),
    ("worktree_head_unborn", "A separate worktree needs a commit. Make the first commit or choose Project folder."),
    ("worktree_dirty", "The worktree contains uncommitted, untracked, or ignored files."),
    ("worktree_removed", "This task was merged and its worktree folder was deleted, so it is closed for good. Start a new task for further changes."),
    ("worktree_cleanup_unconfirmed", "Refresh and inspect the worktree before attempting cleanup again."),
    ("unsafe_worktree_root", "Choose a safe worktree location outside registered project folders in machine settings."),
    ("contradictory_evidence", "The recorded evidence contradicts itself"),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatusSettingsPage {
    Engines,
}

pub fn settings_page(code: &str) -> Option<StatusSettingsPage> {
    match code {
        "no_model_listed_for_review" | "no_model_listed_for_work_kind" => {
            Some(StatusSettingsPage::Engines)
        }
        _ => None,
    }
}

fn lookup(code: &str) -> Option<&'static str> {
    STATUS_TEXT
        .iter()
        .find_map(|&(key, label)| (key == code).then_some(label))
}

fn code_token(s: &str, upper: bool) -> bool {
    let alpha = |b: u8| b.is_ascii_lowercase() || (upper && b.is_ascii_uppercase());
    let alnum = |b| alpha(b) || (b as u8).is_ascii_digit();
    let mut parts = s.split('_');
    let head = parts.next().unwrap_or_default();
    let tail = parts.next();
    head.bytes().next().is_some_and(alpha)
        && head.bytes().all(alnum)
        && tail
            .into_iter()
            .chain(parts)
            .all(|p| !p.is_empty() && p.bytes().all(alnum))
        && tail.is_some()
}

pub fn is_bare_code(text: &str) -> bool {
    code_token(text.trim(), false)
}

pub fn scrub_codes(text: &str) -> String {
    let word = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
    let mut out = String::new();
    let mut i = 0;
    while i < text.len() {
        let start = i;
        if word(text.as_bytes()[i]) {
            while i < text.len() && word(text.as_bytes()[i]) {
                i += 1;
            }
            let field = &text[start..i];
            if code_token(field, false) {
                if let Some(label) = lookup(field) {
                    out.push_str(&label[..1].to_ascii_lowercase());
                    out.push_str(&label[1..]);
                } else {
                    out.push_str(&field.replace('_', " "));
                }
            } else {
                out.push_str(field);
            }
        } else {
            let c = text[i..].chars().next().expect("character boundary");
            out.push(c);
            i += c.len_utf8();
        }
    }
    out
}

fn detail(text: &str) -> Option<(&str, &str)> {
    let (code, info) = text.split_once(':')?;
    (code_token(code, true) && !info.is_empty() && !info.chars().any(char::is_whitespace))
        .then_some((code, info))
}

fn detailed(text: &str) -> Option<Cow<'static, str>> {
    let (code, info) = detail(text)?;
    let code = code.to_ascii_lowercase();
    if code == "cancelled_worker_stopping" {
        let mut roles: Vec<_> = info.split(',').filter(|r| !r.is_empty()).collect();
        if let Some(last) = roles.pop() {
            let (names, pronoun) = if roles.is_empty() {
                (last.to_owned(), "it")
            } else {
                (format!("{} and {last}", roles.join(", ")), "them")
            };
            return Some(format!("Waiting for {names} to stop. The coordinator cancelled {pronoun} to change the plan").into());
        }
    }
    lookup(&code).map(Cow::Borrowed)
}

pub fn plain_reason(value: Option<&str>, fallback: &str) -> String {
    let text = value.unwrap_or_default().trim();
    if text.is_empty() {
        return fallback.into();
    }
    if let Some(label) = lookup(text) {
        return label.into();
    }
    if let Some(label) = detailed(text) {
        return label.into_owned();
    }
    let short_code = text.split_once(':').is_some_and(|(head, tail)| {
        !head.is_empty()
            && head.bytes().all(|b| b.is_ascii_lowercase())
            && !tail.is_empty()
            && tail
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
    });
    if is_bare_code(text) || short_code || detail(text).is_some() {
        return if fallback.is_empty() {
            GENERIC_STATUS
        } else {
            fallback
        }
        .into();
    }
    scrub_codes(text)
}

pub fn in_task(text: &str) -> &str {
    let prefix = text
        .strip_suffix("Open the task for details")
        .or_else(|| text.strip_suffix("Open the task for details."));
    prefix.map_or(text, |p| {
        p.trim_end().strip_suffix('.').unwrap_or(p.trim_end())
    })
}

pub fn plain_stop(reason: Option<&str>) -> String {
    let code = reason.unwrap_or_default().trim();
    if code.is_empty() {
        return "The turn was interrupted".into();
    }
    if let Some(label) = lookup(code) {
        return label.into();
    }
    if let Some(label) = detailed(code) {
        return label.into_owned();
    }
    if code.starts_with("completion_") {
        return "The work could not be confirmed as complete".into();
    }
    if code.starts_with("lost_worker_") {
        return "A worker process was lost".into();
    }
    plain_reason(Some(code), "")
}

pub fn plain_phase(phase: &str) -> String {
    match phase {
        "result" => "Runtime result".into(),
        "waiting" => "Waiting for you".into(),
        "recovery" => "Recovery".into(),
        code if lookup(code).is_some() => lookup(code).unwrap().into(),
        code if is_bare_code(code) => "Working".into(),
        text => {
            let mut chars = text.chars();
            chars
                .next()
                .into_iter()
                .flat_map(char::to_uppercase)
                .chain(chars)
                .collect()
        }
    }
}

fn digits(s: &str, min: usize, max: usize) -> bool {
    (min..=max).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_digit())
}

fn decimal(s: &str, max: usize, places: usize) -> bool {
    s.split_once('.')
        .is_some_and(|(a, b)| digits(a, 1, max) && digits(b, places, places))
}

fn measured_resource(text: &str) -> bool {
    let text = text
        .strip_prefix("Waiting for stable memory readings (2 s); last measurement: ")
        .or_else(|| text.strip_prefix("Waiting for memory pressure to clear; last measurement: "))
        .unwrap_or(text);
    let Some(text) = text.strip_prefix("Memory ") else {
        return false;
    };
    let (psi, text) = if let Some(rest) = text.strip_prefix("PSI at ") {
        (true, rest)
    } else if let Some(rest) = text.strip_prefix("at ") {
        (false, rest)
    } else {
        return false;
    };
    let Some((source, measurement)) = text.split_once(": ") else {
        return false;
    };
    if !matches!(source, "host" | "destination cgroup")
        && (psi || source != "configured command scope")
        && !source
            .strip_prefix("cgroup ancestor ")
            .is_some_and(|n| digits(n, 1, 4))
    {
        return false;
    }
    if psi {
        let Some(rest) = measurement
            .strip_prefix("full ")
            .or_else(|| measurement.strip_prefix("some "))
        else {
            return false;
        };
        return rest.split_once("% ≥ ").is_some_and(|(a, b)| {
            decimal(a, 3, 2) && b.strip_suffix('%').is_some_and(|b| digits(b, 1, 2))
        });
    }
    if let Some(n) = measurement
        .strip_suffix("% of hard limit (95% launch threshold)")
        .or_else(|| {
            measurement.strip_suffix("% used including startup reservations (80% launch threshold)")
        })
    {
        return decimal(n, 14, 1);
    }
    measurement
        .split_once(" MiB available, ")
        .is_some_and(|(a, b)| {
            decimal(a, 14, 1)
                && b.strip_suffix(" MiB reserve")
                    .is_some_and(|b| decimal(b, 14, 1))
        })
}

pub fn resource_wait_label(reason: Option<&str>) -> Option<&str> {
    let reason = reason?;
    match reason {
        "memory_critical" | "memory_headroom" | "waiting_for_memory" | "memory_reserve"
        | "memory_psi" | "memory_hard_limit" | "memory_recovering" => Some("Waiting for memory"),
        "cpu_busy" | "waiting_for_cpu" => Some("Waiting for CPU usage to fall below 80%"),
        "engine_start_slot" | "waiting_for_engine_start_slot" => {
            Some("Waiting for another engine to start")
        }
        "heavy_command_slot" | "waiting_for_heavy_command_slot" => {
            Some("Waiting for another heavy command to finish")
        }
        "command_launch_cycle" | "waiting_for_command_launch" => {
            Some("Waiting for a fresh memory sample")
        }
        "service_upgrade_hold" | "waiting_for_service_upgrade" => {
            Some("Waiting for the Cortex update to finish")
        }
        "Waiting for a fresh memory sample after another launch (128 MiB startup reserve)" => {
            Some(reason)
        }
        _ => measured_resource(reason).then_some(reason),
    }
}

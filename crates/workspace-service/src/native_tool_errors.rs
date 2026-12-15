//! How a failed Cortex tool call is reported to the model.
//!
//! Enforcement never changes here; only the report does. Once the channel is
//! authenticated, a handler failure is a structured tool error (`isError`)
//! carrying the stable refusal code, the offending field when known and a short
//! corrective hint, so the model can correct the call. A genuine authority
//! failure (channel no longer current, role/stage not served, protected path,
//! missing owner consent) stays a JSON-RPC refusal, which now names its code.
//! Messages are fixed strings: they never echo another task's data, a path
//! outside the project or a credential.
use cortex_core::CoreError;
use serde_json::{json, Value};

/// Codes that remain authority refusals rather than correctable tool errors.
pub(crate) fn authority(code: &str) -> bool {
    matches!(
        code,
        "channel_authority_refused"
            | "channel_identity_changed"
            | "invalid_channel"
            | "session_mismatch"
            | "stale_worker_authority"
            | "stale_epoch"
            | "tool_refused"
            | "task_outside_sprint"
            | "tool_not_offered"
            | "unknown_session_role"
            | "invalid_native_tool"
            | "worker_required"
            | "writing_worker_required"
            | "writing_scope_required"
            | "readonly_delete_refused"
            | "write_denied"
            | "read_only_task_writer_refused"
            | "outside_cwd_denied"
            | "deletion_not_confirmed"
            | "outside_action_not_confirmed"
            | "skill_link_replace_not_confirmed"
            | "access_mode_changed"
            | "channel_or_access_changed"
    )
}

/// The argument a code is about, when it names exactly one.
fn field(code: &str) -> Option<&'static str> {
    Some(match code {
        "request_key_conflict" | "payload_conflict" | "invalid_request_key" | "invalid_request" => {
            "request_key"
        }
        "invalid_cursor" | "discovery_cursor_stale" => "cursor",
        "invalid_review_coverage_cursor" => "coverage_cursor",
        "runtime_owned_operation" | "invalid_template" => "template",
        "draft_not_found" | "draft_not_owned" | "draft_published" | "draft_conflict" => "draft_id",
        "draft_marker_missing"
        | "draft_guidance_remaining"
        | "invalid_utf8"
        | "document_too_large" => "content",
        "not_found" | "use_read_source" => "report_id",
        "report_project_required" => "project_id",
        "invalid_source_revision" => "source_revision",
        "invalid_scope" | "scope_conflicts_with_user_policy" => "scope",
        "unknown_assignment" => "assignment",
        "gateway_write_conflict" | "file_effect_not_applied" => "expected_sha256",
        "gateway_edit_not_found"
        | "gateway_edit_not_unique"
        | "gateway_edit_no_change"
        | "invalid_edits" => "edits",
        "file_missing"
        | "symlink_refused"
        | "project_mount_alias_refused"
        | "regular_file_required"
        | "regular_unlinked_file_required"
        | "binary_file"
        | "file_too_large"
        | "private_or_invalid_path"
        | "gateway_path_exists"
        | "directory_required"
        | "outside_path_must_be_absolute"
        | "outside_symlink_refused"
        | "outside_path_unavailable"
        | "outside_path_inside_project"
        | "outside_parent_unavailable"
        | "write_outside_assignment_scope"
        | "missing_parent_outside_assignment_scope"
        | "rule_file_protected"
        | "cortex_live_store"
        | "protected_path_not_confirmed" => "path",
        "invalid_cwd"
        | "outside_cwd_unavailable"
        | "scoped_command_cwd_refused"
        | "worktree_command_cwd_refused" => "cwd",
        "skill_link_name_invalid" | "skill_source_missing" => "name",
        "skill_link_occupied" | "skill_link_conflict" => "replace_symlink_target",
        "skill_link_collision" | "skill_link_not_managed" | "skill_link_parent_unsafe" => "name",
        "publication_language_mismatch" => "report",
        "invalid_verification_command"
        | "verification_shell_syntax"
        | "verification_executable_unavailable" => "argv",
        "verification_failed_check_missing" | "automatic_required_check_missing" => "verification",
        "verification_unchanged" => "verification",
        "synthesis_text_required" => "text",
        "plan_outcomes_required"
        | "invalid_plan_outcome"
        | "invalid_outcome_ready_action"
        | "outcome_ready_action_target_changed"
        | "plan_outcome_uncovered"
        | "plan_outcome_deferral_conflict"
        | "plan_outcome_deferral_reason_required"
        | "plan_outcome_verification_order"
        | "service_action_requires_verification"
        | "plan_outcome_verification_pending"
        | "plan_outcome_owner_source_required"
        | "plan_outcome_dropped"
        | "plan_outcome_statement_required" => "plan.outcomes",
        "plan_outcome_unknown" => "plan.tasks.delivers",
        "plan_carry_forward_unbound"
        | "plan_carry_forward_conflict"
        | "plan_carry_forward_not_amendable"
        | "invalid_plan_carry_forward" => "plan.carried_outcomes",
        "invalid_plan_competencies" | "plan_competencies_required" => "plan.tasks.competencies",
        "plan_base_sufficiency_reason_required" | "invalid_plan_base_sufficiency_reason" => {
            "plan.tasks.base_sufficiency_reason"
        }
        "runtime_reserved_role" | "unknown_worker_role" | "plan_requires_base_role" => {
            "plan.tasks.role"
        }
        "verification_required"
        | "verification_trivial_command"
        | "verification_compound_command" => "plan.verification",
        "reopened_execution_inputs_unavailable" => "plan.tasks",
        "invalid_review_policy" => "plan.review_policy",
        "invalid_plan_fields" => "plan",
        "automatic_answer_plan_not_allowed" => "plan.deliverable",
        "invalid_plan_deliverable" => "plan.deliverable",
        "answer_plan_verification_unexpected" => "plan.verification",
        "plan_missing_piece_unexpected"
        | "invalid_plan_missing_piece"
        | "answer_plan_missing_piece_required" => "plan.missing_piece",
        "invalid_plan_size" | "invalid_plan_node" | "invalid_typed_outputs" => "plan.tasks",
        "invalid_required_tools" | "worker_tool_unavailable" | "worker_requires_write_access" => "plan.tasks.required_tools",
        "required_report_unavailable" | "required_report_section_unavailable" => "plan.tasks.required_reports",
        "model_reason_required" => "plan.tasks.model_reason",
        "duplicate_or_invalid_node" => "plan.tasks.id",
        "invalid_node_objective" | "worker_requires_coordinator_sprint_read" => {
            "plan.tasks.objective"
        }
        "invalid_assignment_scope"
        | "forbidden_assignment_scope"
        | "read_only_scope_not_writable" => "plan.tasks.scope",
        "invalid_dependencies" | "unknown_dependency" | "dependency_cycle" => {
            "plan.tasks.dependencies"
        }
        "active_plan_routing_locked" => "changes.upsert_tasks",
        "active_plan_changed" | "active_plan_graph_mismatch" => "expected_plan",
        "active_plan_duplicate_change" | "active_plan_unknown_task" => "changes",
        "active_plan_outcome_already_exists" => "changes.add_outcomes",
        "active_plan_verification_locked" => "plan.verification",
        "invalid_verification_outcomes" | "verification_outcomes_required" => {
            "plan.verification_requires_outcomes"
        }
        "active_plan_verification_outcomes_locked" => "plan.verification_requires_outcomes",
        "verification_goal_commands_missing" => "plan.verification",
        "final_outcomes_required"
        | "final_outcome_unknown"
        | "invalid_final_outcomes"
        | "final_outcome_evidence_required"
        | "completion_goal_not_met" => "outcomes",
        "not_verified_not_a_check" => "not_verified",
        "synthesis_gaps_undisclosed" | "invalid_not_verified" | "synthesis_blocker_required" => {
            "not_verified"
        }
        "invalid_question_batch" | "invalid_question_form" => "questions",
        "invalid_question_headline" => "question",
        "invalid_question_description" => "description",
        "question_recommendation_invalid" => "recommended",
        "owner_decision_kind_required" => "owner_decision_kind",
        "owner_question_process_matter" => "question",
        "technical_recovery_question_actions" => "question.options[].action",
        "consultation_same_approach" => "reason",
        "technical_recovery_question_recommended" => "question.recommended",
        "technical_recovery_question_text" => "question.text",
        "technical_recovery_question_option_text" => "question.options[]",
        "technical_recovery_question_duplicate_labels" => "question.options[].label",
        "unknown_model_hint" => "model",
        "unknown_command_ref" => "tool_call_ref",
        "metadata_only_requires_credential_file" | "credential_review_metadata_required" => {
            "metadata_only"
        }
        "peer_target_self" => "target_task_id",
        "unknown_large_output_ref" => "large_output_id",
        "unknown_source_ref" => "source_ref",
        "at_revision_out_of_range" => "at_revision",
        _ => return None,
    })
}

/// A short correction for the codes a model can act on.
fn hint(code: &str) -> &'static str {
    known_hint(code).unwrap_or("No change was made by this refusal unless the code says the outcome is unknown. Correct the call according to the code and the tool's live description.")
}

/// Only explicitly registered codes have a specific hint. The generic
/// fallback is never evidence that an adapter-supplied code is known.
pub(crate) fn known_hint(code: &str) -> Option<&'static str> {
    Some(match code {
        "handoff_approach_unchanged" => "Change the assignment to resolve the recorded blocker. Specify the new approach and what remains, or hand the work to a role that can perform the prerequisite.",
        "credential_in_publication" => "Private credential material was detected. Use the registered reference and resubmit the complete clean text. The proposed publication was refused.",
        "credential_scan_incomplete" => "The private credential check could not cover this text within its limit. Use a smaller complete submission.",
        "credential_in_command_arguments" => "Use the registered reference with the outside_command http-status or tracked-scan operation. Keep the login, password and Basic Auth header out of command arguments.",
        "publication_language_mismatch" => "Rewrite the indicated prose in the language required for that operation and resubmit. Preserve quotations, code, identifiers and commands.",
        "required_report_direct_read" => "Call read_report directly with the same arguments for required reports and sections. Continue directly with each next_cursor through the required range. Only optional reports may be batched.",
        "required_report_page_too_large" => "Retry read_report with a smaller limit to receive the required page inline.",
        "owner_file_lease_held" => "The owner is editing this file in Code. Leave it unchanged and report the conflict. Read it again after the lease is released before making a new request.",
        "worktree_command_cwd_refused" => "Omit cwd to use the task checkout, or choose an existing directory inside that checkout. Main and sibling checkouts are not command working directories for this task.",
        "worktree_host_effect_unavailable" => "For a host operation, request outside_command with the exact argv and cwd. Auto authorizes the command directly. Development and Guarded ask the owner before it runs.",
        "worktree_binding_invalid" | "worktree_unavailable" | "worktree_closed" => "The task's bound checkout cannot be used right now. Do not substitute the main folder. The checkout and its records belong to the runtime, not to you or the owner: do not inspect or repair them and do not ask the owner about them. Continue with work that does not need this checkout, or report the step as not done with this blocker; a coordinator submits its plan again in a later turn.",
        "workers_still_live_or_unknown" => "A worker of this task is still running or its exit is not confirmed yet. The runtime settles it itself; do not ask the owner about it. End the turn and submit again after the runtime reports the worker finished.",
        "worktree_receipt_binding_mismatch" => "This receipt does not describe the task's bound checkout. Use only observations from the current checkout and owner epoch.",
        "managed_codex_host_command_refused" => "Use outside_command for a host operation from this channel. Provide the exact argv and cwd. Development and Guarded ask the owner, and Auto authorizes eligible commands directly.",
        "scoped_command_cwd_refused" => "Use the current checkout or a directory in it. The command runs read-only at the real checkout, with a private scratch directory in TMPDIR.",
        "invalid_arguments" => "The arguments do not match this tool's advertised inputSchema. Read its live schema with tools_discover and send only its exact properties.",
        "command_ingress_overloaded_before_start" => cortex_engine::gateway::refusal_hint(code),
        "request_key_conflict" | "payload_conflict" => "This request_key already identifies a different request. Reconcile the original outcome before continuing. Do not retry an uncertain effect under a new key. Use a fresh request_key for a distinct action.",
        "invalid_request_key" | "invalid_request" => "Supply a request_key of 1 to 128 characters.",
        "invalid_cursor" => "Pass the exact next_cursor returned by the preceding page of this same document, or omit the cursor to start again.",
        "invalid_review_coverage_cursor" => "Use review_coverage=true and the exact next_cursor from this review packet on this channel. Omit coverage_cursor to start again.",
        "discovery_cursor_stale" => "The tool catalogue changed; start discovery again without a cursor.",
        "runtime_owned_operation" => "The pipeline is runtime-owned. Create an ordinary report with another template.",
        "draft_not_found" | "draft_not_owned" => "Use the exact draft_id of a draft this channel created; list_reports lists own_drafts.",
        "draft_published" => "This draft is already published and immutable. Create a new draft for further changes.",
        "draft_marker_missing" => "Keep the draft's required first line (its Cortex draft ID marker) unchanged.",
        "draft_guidance_remaining" => "Replace every template placeholder and guidance comment before publishing.",
        "not_found" => "Use read_report with the exact published report_id. If needed, supply the registered project_id to narrow the search.",
        "report_project_required" => "More than one registered project contains this report ID. Supply the project_id of its producer.",
        "related_not_found_or_not_linked" => "Check the exact registered Workspace item ID and project_id. Both coordinators and workers can read published reports by ID.",
        "related_identity_ambiguous" => "Try the exact project ID to disambiguate. If that project still has conflicting records, do not select one by guesswork.",
        "related_project_id_required" => "Supply the exact project_id to narrow this lookup.",
        "related_registry_changed" => "The project registrations changed during this read. Retry with the current exact ID.",
        "related_workspace_registry_unavailable" => "Related reads need the Workspace service's registered project catalogue.",
        "task_proposal_target_unavailable" => "Use the current Workspace project and an exact saved draft or open, created sprint ID. A kept started task accepts only a title rename; archived or unavailable items cannot be edited.",
        "task_proposal_stale" => "The saved selection changed. Read the current target before proposing different work; the previous approval cannot be reused.",
        "task_proposal_request_used" => "This request key was already used by this task. No effect was repeated. Check the Workspace before proposing new work.",
        "task_proposal_not_approved" => "No change was applied. Do not retry a declined or withdrawn proposal.",
        "task_proposal_checkout_conflict" => "The requested checkout conflicts with the sprint. Use the sprint checkout or omit that field.",
        "owner_decision_prior_answer_incomplete" => "Use read_source directly to page <owner_question_id>:question and <owner_question_id>:answer from offset zero through the last page before citing this answer.",
        "use_read_source" => "This document is a captured source, not a report; read it with read_source.",
        "pipeline_missing" => "This task has no pipeline document yet. list_reports lists the task's published reports; read one with its report_id.",
        "peer_target_ended" => "This execution has ended. The coordinator cannot receive another message. Read its context or published result.",
        "peer_target_self" => "Use peer_coordination with action=discover and no target_task_id to list other tasks. For action=context supply the exact target_task_id of a peer. Your own task is excluded.",
        "peer_target_outside_project" | "peer_task_unbound" => "Choose a current execution returned by peer_coordination discovery for this project.",
        "peer_message_not_found" => "Reply with a message ID from this task's own inbox.",
        "sprint_membership_required" => "Sprint reads need a current Workspace sprint member. Continue from the current task context.",
        "sprint_membership_changed" => "The sprint membership changed during this read. Read the current graph again.",
        "tool_not_available" => "That tool is not offered to this channel; tools_discover without a name lists the offered tools.",
        "invalid_scope" => "Each scope entry must be a project-relative path without wildcards or '..'.",
        "scope_conflicts_with_user_policy" => "A requested path is protected by the owner. Remove it from the request.",
        "shared_file_proposal_only" => "Send the proposed shared-file edit to its writer with shared_file_coordination. Continue other edits in your assigned write scope.",
        "assignment_shared_file_precise_edit_required" => "Use project_edit with unique matching text for this shared file. Preserve unrelated regions.",
        "invalid_shared_file_coordination" => "Use the advertised fields for this action and an exact project-relative file.",
        "shared_file_proposal_scope_required" => "Propose an edit only for a file named in your assignment's shared-file proposal scope.",
        "shared_file_proposal_limit" => "This attempt reached its shared-file proposal limit. Report any remaining shared-file work to the coordinator.",
        "shared_file_proposal_not_found" => "This proposal is unavailable to the current assignment attempt. Read the current proposals again.",
        "shared_file_wait_required" => "Ask only for a file in your current pending access request.",
        "shared_file_overlap_required" => "The selected peer no longer has a verified overlapping reservation on this checkout.",
        "shared_file_exchange_not_found" => "Use the exact exchange identity returned to this attempt by its own inbox.",
        "shared_conflict_not_current" => "Use the exact unresolved conflict from the current coordinator brief.",
        "invalid_shared_conflict" => "Use only exact conflicted paths and UTF-8 text without NUL characters. For a submission over the direct byte limit, send pages and seal them.",
        "shared_conflict_page_offset" => "Continue at the last accepted next_offset for this path. To replace its draft, clear it with reset_path and use new page request keys.",
        "shared_conflict_pages_incomplete" => "Finish the pages for every exact conflicted path before sealing the upload.",
        "shared_conflict_already_submitted" => "The resolution is already recorded for this worker attempt. Publish the result, or replay the exact accepted submission with its original request key.",
        "shared_conflict_submission_required" => "Submit the resolved files through shared_conflict_submit before publishing a successful result.",
        "shared_file_exchange_limit" => "This attempt reached its shared-file question limit. Continue through the normal access wait.",
        "replan_limit_requires_user_input" => "The automatic replan limit for this task is reached. Ask the owner through the question route, or report the blocker.",
        "invalid_replan_operation" => "Use replan_request, scope_request or escalation_request with their advertised fields.",
        "answer_plan_replan_limit" => "The investigation for this question already ran twice. Answer the owner now with answer_submit from the retained reports and list in not_verified what could not be established.",
        "plan_missing_piece_unexpected" => "Remove plan.missing_piece. It is allowed only on the second answer plan for the same question with plan.deliverable set to answer. Omitting plan.deliverable means changes.",
        "invalid_plan_missing_piece" => "Set plan.missing_piece to nonblank text of at most 1000 characters describing what the first answer plan could not establish.",
        "answer_plan_missing_piece_required" => "An answer plan already ran for this question. Another one is allowed once, only for a piece it could not establish: set plan.missing_piece to that piece, or answer with answer_submit and list the gaps in not_verified.",
        "answer_plan_read_only" => "The plan in force only investigates the owner's question, so nothing may be written. Read, inspect and report findings; the coordinator answers the owner.",
        "invalid_plan_deliverable" => "plan.deliverable is answer or changes.",
        "automatic_answer_plan_not_allowed" => "An automatic task requires verification and a final result. Submit a changes plan with verification commands. An investigation can use read-only steps.",
        "answer_plan_verification_unexpected" => "Set plan.verification to [] for an answer plan.",
        "direct_answer_not_allowed" | "answer_not_expected" =>"A direct answer is accepted only while planning a request that needs no workers. Submit a plan instead, or wait for the runtime.",
        "direct_answer_informational_signal_required" => "A direct answer needs informational: true and informational_reason when the request only asks to explain or look something up. If the request asks to change, build or fix anything, submit a plan instead.",
        "owner_close_decision_already_recorded" => "The owner already decided whether to close this task. Use the recorded decision and continue the allowed completion flow.",
        "synthesis_not_expected" => "No synthesis is expected in the current task state; end the turn and wait for the runtime.",
        "synthesis_text_required" => "Supply non-empty text.",
        "synthesis_gaps_undisclosed" => "List each current unresolved check in not_verified using its exact name and a concrete blocker, then submit again.",
        "synthesis_disclosure_in_text" => "Put verification-gap disclosures only in not_verified, not in text.",
        "invalid_not_verified" | "synthesis_blocker_required" => "Each not_verified entry needs the exact check name and a concrete blocker.",
        "scope_reduction_plan_required" => "Submit the narrowed plan with the remaining actions and verification before requesting another verification run.",
        "scope_reduction_source_required" => "Use the latest owner steering request that explicitly narrowed the current plan.",
        "scope_reduction_outcomes_invalid" => "Name distinct existing outcomes that the owner excluded. At least one outcome must remain.",
        "scope_reduction_outcome_reintroduced" => "Keep the confirmed exclusion. The owner can explicitly restore the exact outcome by name.",
        "scope_reduction_outcome_still_active" => "Omit the outcomes the owner confirmed as excluded.",
        "scope_reduction_task_still_active" => "Remove work that delivered only excluded outcomes and recalculate the remaining dependencies.",
        "scope_reduction_check_still_active" => "Omit the exact commands retired in the owner's confirmed scope decision.",
        "scope_reduction_review_changed" => "Keep the existing independent handoff review requirement.",
        "invalid_verification_outcome_bindings" => "Each binding needs one exact planned command and distinct outcome IDs from this plan.",
        "verification_outcome_binding_changed" => "Keep the outcome binding of that command. The runtime removes the outcome IDs the owner excluded.",
        "reopened_execution_inputs_unavailable" => "A completed step lacks a comparable scope observation after reopening. Reconcile its previous effects, then propose a scoped successor explaining what needs fresh evidence. Keep independent work separate.",
        "retained_execution_unbound" | "completion_retained_execution_unbound" => "The earlier execution result could not be bound to this revision. Inspect current_nodes, the exact plan and the prior report. Reconcile any effects before proposing a scoped successor. Record what changed and why the earlier evidence no longer applies.",
        "plan_not_expected" => "A plan is accepted only while planning; end the turn and wait for the runtime.",
        "plan_outcomes_required" | "invalid_plan_outcome" => "List every required result of the original goal and the owner's messages in plan.outcomes, each with a unique id and a statement in the owner's terms.",
        "invalid_outcome_ready_action" => "For an early issue close, name one exact GitHub target, one distinct repair node in delivers, and bind at least one substantive verification command to its outcome. Each GitHub issue can appear only once.",
        "outcome_ready_action_target_changed" => "Keep the exact GitHub target previously accepted for this outcome. Use the existing owner scope decision to remove an unintended outcome.",
        "outcome_invalidation_replan_required" => "A running or dependent assignment still uses the targeted result. Use the ordinary planning path after those assignments settle.",
        "outcome_provider_unconfirmed" => "The issue closure still needs an exact GitHub confirmation. Inspect the retained issue action state in the current plan context.",
        "plan_outcome_uncovered" => "Every outcome needs a task that lists its id in delivers, or deferred with the reason a later plan delivers it.",
        "plan_outcome_deferral_conflict" => "An outcome a task delivers is not deferred; remove deferred, or remove the id from delivers.",
        "plan_carry_forward_unbound" => "A carried outcome must name an outcome that the latest independent review of the plan in force approved as delivered; the runtime binds the review's own report_ref to the id, so a stale or missing report_ref is corrected (task_get_context plan_summary.carry_forward_available lists the exact id and report_ref pairs). Remove the entry from plan.carried_outcomes and list the outcome in a task's delivers instead, or use an id and report_ref from that list.",
        "plan_carry_forward_conflict" => "An outcome is carried forward or delivered by a task, never both and not deferred as well; remove it from plan.carried_outcomes, or remove the id from delivers and deferred.",
        "plan_carry_forward_not_amendable" => "An amendment may keep or remove carried outcomes but never add one; remove the new entry, or revise the plan with plan_submit at a planning boundary.",
        "invalid_plan_carry_forward" => "Each plan.carried_outcomes entry has an outcome id of this plan and optionally the report_ref of the approving review (r_ and 12 lowercase hex characters; the runtime fills it); every id appears once.",
        "plan_outcome_deferral_reason_required" => "A deferred outcome needs a concrete reason.",
        "plan_outcome_verification_order" => "An outcome with after_verification=true must be deferred, the plan needs verification commands, verification_requires_outcomes must not list that outcome, and at least one outcome must be listed in tasks[].delivers so the checks verify current work. Move checks that require a deferred result to the phase that produces it.",
        "invalid_verification_outcomes" | "verification_outcomes_required" => "List each distinct outcome ID required as input to this phase's verification. Use an empty list for checks that need none of the outcomes.",
        "active_plan_verification_outcomes_locked" => "Keep the accepted verification prerequisites when amending pending work on this revision.",
        "plan_outcome_verification_pending" => "Keep this outcome deferred with after_verification=true until the current preparation phase passes independent review and verification.",
        "plan_outcome_unknown" => "A task's delivers names an id that plan.outcomes does not define; use only ids from plan.outcomes.",
        "plan_outcome_dropped" => "Keep every outcome of the plan in force with its exact id and statement (plan_summary.outcomes in task_get_context lists them verbatim), or send only its id and the runtime fills the recorded statement.",
        "plan_outcome_owner_source_required" => "Compare the proposed ids with plan_summary.outcomes in task_get_context. Keep every accepted id. Move added repair steps, prerequisite work and evidence into task objectives and verification for the existing outcomes. Replace references to those added ids with the outcomes they serve. Keep all required checks. For an omitted owner result, use a distinct verbatim excerpt from the goal, an owner message, answer or retained text attachment as its statement. Submit the corrected plan now.",
        "plan_outcome_statement_required" => "An outcome without a statement must name an outcome of the plan in force by its id (plan_summary.outcomes in task_get_context); give a new outcome its statement.",
        "verification_goal_commands_missing" => "The previous plan's approved stage did not meet the goal before its verification ran; keep its verification commands with their exact argv in this plan.",
        "final_outcomes_required" | "final_outcome_unknown" | "invalid_final_outcomes" => "Report every goal outcome of the accepted plan (plan_summary.outcomes in task_get_context) exactly once in outcomes with done or not_done; for a plan without outcomes, list the original goal's required results yourself.",
        "final_outcome_evidence_required" => "A done outcome names its evidence: a report id, a verified check or the delivered result.",
        "completion_goal_not_met" => "Nothing was recorded: an outcome of the goal is not done. Do not synthesize unfinished work. Continue with replan_request for a plan that delivers the remaining outcomes, or ask the owner with user_question_request when only the owner can decide.",
        "not_verified_not_a_check" => "not_verified lists only recorded checks and runtime limits that did not pass. Unfinished work is not a check gap: report it as a not_done outcome, and continue the work instead of synthesizing.",
        "owner_question_required" => "A decision only the owner can make blocks this work (capsule obstacles.owner_decisions). Ask it first with user_question_request: one question with concrete options. Plan the blocked work after the answer.",
        "verification_failed_check_missing" | "automatic_required_check_missing" => "Keep the unresolved verification commands in the repair plan with their exact argv. Assign the underlying code fix to a writing worker so the runtime can verify it again.",
        "verification_unchanged" => "Use the retained verification failure and routing detail. Assign a scoped diagnosis or repair, or ask for an owner decision if the available roles and tools cannot resolve the cause. The unchanged procedure cannot start another full run.",
        "verification_repair_not_expected" => "No verification repair is expected now; end the turn and wait for the runtime.",
        "unknown_model_hint" => "Use a model from list_route_options, or omit the model hint.",
        "worker_waiting_for_command" => "End this turn. Cortex will continue this assignment with the command outcome.",
        "worker_question_mediation_unavailable" => "The coordinator could not prepare a localized question. No owner question was opened. Rephrase the options clearly, or retain the decision as a blocker if the route is unavailable.",
        "worker_question_mediation_route_unavailable" => "No localization route was available. The runtime retained the original decision for the coordinator. Report that this decision blocks the assignment if you cannot proceed.",
        "worker_question_mediation_launch_failed" => "The localization engine process could not start. The runtime retained the original decision for the coordinator.",
        "worker_question_mediation_initialize_failed" => "The localization engine did not initialize. The runtime retained the original decision for the coordinator.",
        "worker_question_mediation_session_failed" => "The localization engine could not open a session. The runtime retained the original decision for the coordinator.",
        "worker_question_mediation_setup_failed" => "The localization engine could not prepare its read-only session. The runtime retained the original decision for the coordinator.",
        "worker_question_mediation_turn_failed" => "The localization engine did not complete its translation turn. The runtime retained the original decision for the coordinator.",
        "worker_question_mediation_invalid" => "Keep all original options in order, the recommended option, and the original question and option details when localizing the retained worker question.",
        "worker_question_mediation_invalid_translation" => "The localized output failed validation after a correction attempt. The runtime retained the original decision for the coordinator.",
        "worker_question_mediation_too_large" => "Shorten the question, labels and details, or split unrelated decisions. The combined localization payload exceeds 24 KiB.",
        "worker_waiting_for_external_job" => "End this turn. Cortex will continue this assignment with the observed status of the existing external job.",
        "external_job_wait_already_requested" => "A wait for this job is already active or its result is retained. End the turn if it is waiting; to read the retained outcome, retry the identical request.",
        "external_job_wait_requires_read_only_observer" => "The previous window for this job reached its deadline and was delivered. Only a read-only observer can open the next window; request a read-only observation route (replan) instead of retrying.",
        "long_sleep_command_refused" => "A command that only sleeps, or sleeps longer than 60 seconds, holds a worker for nothing. To wait for an existing job, use external_job_wait with its status file and run_id and end the turn; Cortex renews the window while the job runs and resumes you on its result. To run something long, give command_run its own timeout_seconds.",
        "nested_sandbox_unavailable" => "This host denies nested unprivileged sandbox startup (observed at service start), so a command that starts bubblewrap or unshare cannot run in a worker. Do not retry it. The plan's runtime verification owns checks that need a nested sandbox: report this check as not run with this blocker, or, for a host operation rather than a check, use a separate outside_command.",
        "external_job_path_refused" => "Choose a project-relative .json or .jsonl status file outside protected locations.",
        "command_wait_unsupported" => "This outside command was started without a supervised wait. Use its original outcome and do not launch it again just to wait.",
        "command_wait_already_requested" => "This command already has a retained wait. A new request cannot resume it again.",
        "worker_waiting_for_answer" => "A question from this assignment is still open. End the turn; the runtime resumes it with the answer.",
        "invalid_question_batch" | "invalid_question_form" => "Ask 1 to 8 self-contained questions, each with 2 to 8 distinct options.",
        "invalid_question_headline" => "Use one line of at most 240 characters for a question with a description.",
        "invalid_question_description" => "Supply a nonblank description. The headline, blank line and description together must fit in 4000 UTF-16 code units.",
        "technical_recovery_question_recommended" => "Set question.recommended to one of the action ids this recovery request admits, or omit it.",
        "technical_recovery_question_text" => "Use one nonblank line of at most 240 characters for question.text.",
        "technical_recovery_question_option_text" => "Each question.options[] label (and detail, when given) must be nonblank and at most 1000 characters.",
        "technical_recovery_question_duplicate_labels" => "Give each question.options[] entry a distinct label.",
        "consultation_same_approach" => "Explain the changed premise and concrete next step. For technical_delivery_scope, cite one exact facts.references entry. If a necessary input is missing, use the offered owner question about that input.",
        "question_recommendation_invalid" => "Set recommended to the 1-based position of one of this question's options.",
        "owner_decision_kind_required" => "No question was opened. An owner question needs owner_decision_kind (product_choice, spending, access, destructive_action, legal_safety or ambiguous_goal) and why_only_owner. If none fits, it is not the owner's decision: decide it yourself (or set decision_kind technical with your recommendation) and continue.",
        "owner_question_process_matter" => cortex_core::lifecycle::owner_gate::HINT,
        "file_missing" => "The path does not exist. Read the parent directory with project_read and use an existing path.",
        "symlink_refused" => "A path component is a symbolic link; Cortex file tools never follow links.",
        "regular_file_required" | "regular_unlinked_file_required" => "The path must be one regular file (not a directory or symbolic link). A hard-linked regular file is allowed: reads use its bytes and a write replaces the directory entry, never the shared inode.",
        "binary_file" => "This operation handles UTF-8 text without NUL bytes only.",
        "file_too_large" => "The file is larger than this tool returns.",
        "gateway_edit_not_found" => "An old_string did not match when Cortex applied the replacements in order. Nothing was changed. Use the returned current_read page or read the target with line_numbers=false, then rebuild the indicated replacement.",
        "gateway_edit_not_unique" => "An old_string matched more than once when Cortex applied the replacements in order. Nothing was changed. Use the current text to add surrounding context, or set replace_all if every match should change.",
        "gateway_edit_no_change" => "old_string and new_string are identical; nothing would change.",
        "invalid_edits" => "Each edit needs a non-empty old_string and a new_string.",
        "gateway_write_conflict" => "expected_sha256 must match the file's current bytes (or 'absent' for creation). Read the current file and rebuild the change.",
        "gateway_path_exists" => "A file or link already occupies this path; nothing was created. Choose another directory path.",
        "directory_required" => "The path is a directory; this operation deletes one regular file only.",
        "file_outcome_unknown" | "command_outcome_unknown" | "outside_outcome_unknown" | "project_effect_outcome_unknown" | "native_draft_write_outcome_unknown" => "An earlier identical request has no settled outcome. Do not repeat it. Inspect the current state and report the uncertainty.",
        "command_output_create_failed" => "The private output file could not be created before launch. No command was started by this attempt.",
        "metadata_only_requires_credential_file" => "For an ordinary file or directory omit metadata_only and property_names from project_read. Use metadata_only=true only for credential files.",
        "credential_review_metadata_required" => "Review credential files with project_read and metadata_only=true. Optional property_names checks presence only. Do not request values.",
        "unknown_command_ref" => "Use only an exact command reference returned on this channel. For historical citations, use read_report or explicitly authorized read_large_output pages. Do not probe other old references or relaunch to obtain a handle. Reconcile uncertain effects before continuing.",
        "invalid_source_ref" | "unknown_source_ref" => "Use the exact source_ref from this task's list_sources or the exact capsule constraint ID followed by :constraint. For owner_steering IDs, keep the steering: prefix. Refs from other tasks are not readable here. A runtime event id (for example the id of a handoff or verification event in the recovery context) is a correlation id, not a source_ref: read a report with read_report (report_id), a retained large output with read_large_output (large_output_id), and use the evidence references listed with that event.",
        "active_plan_routing_locked" => "For a targeted steer_plan amendment omit complexity, work_kind, provider, model and model_reason from upsert_tasks. Existing routing is retained; new tasks use automatic routing. For a full replacement retain every existing task's routing fields exactly and give a new task only model \"auto\" (no complexity, work_kind, provider or model_reason). To change routing, return to ordinary planning and use plan_submit; no live amendment was applied.",
        "invalid_plan_competencies" => "competencies is an array of at most 4 distinct ids from the advertised enum. Send [] only together with base_sufficiency_reason.",
        "plan_competencies_required" => "Every new or edited task states competencies: 1 to 4 ids from the advertised enum, or [] with a base_sufficiency_reason sentence.",
        "plan_base_sufficiency_reason_required" => "A task with competencies [] needs base_sufficiency_reason: one concrete sentence on why the base role alone suffices. Or select 1 to 4 competencies.",
        "invalid_plan_base_sufficiency_reason" => "base_sufficiency_reason is one nonblank sentence of at most 600 characters and only accompanies competencies.",
        "runtime_reserved_role" => "Review, verification and consultation roles belong to the runtime. Plan explorer for read-only investigation or general for implementation.",
        "unknown_worker_role" | "plan_requires_base_role" => "Use role explorer (read-only investigation) or general (implementation) and select competencies to specialize the work.",
        "verification_required" => "plan.verification needs 1 to 16 commands, each an argv array of literal strings. Send [] only for an answer plan or a read-only sprint planning task.",
        "verification_trivial_command" => "A verification command only prints, reads, lists or searches, so its exit status proves nothing. Use the project's documented check (test runner, build, linter, type checker), or test -f / grep -q.",
        "verification_compound_command" => "A verification command is one inline shell script that chains several checks (joined by &&, ;, | or ||), and one receipt verifies one check. List each check as its own argv in plan.verification, for example [[\"npx\",\"tsc\",\"--noEmit\"],[\"npx\",\"vitest\",\"run\"]]; setup (umask, cd, export, set) may stay in front of a single check, as [\"bash\",\"-c\",\"umask 022 && cargo test\"].",
        "invalid_review_policy" => "Use only the boolean intermediate in review_policy. Set it to true when any outcome declares ready_action. Final review remains mandatory for changes.",
        "invalid_plan_fields" => "Check plan_submit's advertised plan properties. Supply tasks, verification and outcomes. Omitted deliverable means changes. Use missing_piece only on the second answer plan for the same question.",
        "invalid_plan_size" => "plan.tasks needs 1 to 64 tasks.",
        "invalid_plan_node" => "Each task accepts only the advertised properties. model_reason goes only with model; read_only, test_first_baseline and isolate are booleans; model, role and objective are strings.",
        "invalid_typed_outputs" => "typed_outputs is an array of at most 16 {name, version, kind} entries with the advertised patterns.",
        "service_action_requires_verification" => "Keep the pending Finish outcome deferred with after_verification=true. Declare verification_requires_outcomes for the actual checks. Assign staged inspection and evidence to workers without including Finish in delivers or context.",
        "invalid_required_tools" => "List 1 to 16 distinct required Cortex tool names using lowercase letters, digits and underscores, or omit required_tools.",
        "worker_requires_write_access" => "An explorer, answer-plan worker or read_only node cannot write. Give authorized changes to a general writing node. Keep investigation read-only and use its report as input.",
        "worker_tool_unavailable" => "The execution channel cannot use this tool. Perform coordinator-only reads before dispatch and supply their facts via context or required_reports. Leave service-owned actions to the runtime.",
        "required_report_unavailable" => "Use the exact report_id and sha256 of one immutable report from this task, or use from_node for a direct dependency.",
        "required_report_section_unavailable" => "This section extends past the immutable report. Use a valid character range or omit section to require the whole report.",
        "model_reason_required" => "A non-auto model needs model_reason of 1 to 300 characters. Use model \"auto\" and omit model_reason unless the owner asked for that exact route.",
        "duplicate_or_invalid_node" => "Task ids are unique: a letter, then letters, digits, '_' or '-', at most 64 characters.",
        "invalid_node_objective" => "objective is 1 to 8000 Unicode code points. Shorten it without dropping requirements.",
        "worker_requires_coordinator_sprint_read" => "Read the sprint result as coordinator. Give the worker verified facts and source references in its objective, or name project files it can read within its assignment.",
        "invalid_assignment_scope" => "scope is 1 to 64 nonblank project-relative paths or globs per task.",
        "forbidden_assignment_scope" => "Scope entries are project-relative: no leading '/', backslash or '..' segment.",
        "invalid_dependencies" => "dependencies is an array of unique task ids of this plan; send [] for none.",
        "unknown_dependency" | "dependency_cycle" => "dependencies name only tasks of this plan and must not form a cycle.",
        "read_only_scope_not_writable" => "A read-only task lists only paths that already exist, or that an ordered writing task of this plan creates. Add that dependency or list existing inputs.",
        "active_plan_not_expected" => "The task is not executing a live plan right now; wait for the runtime instead of amending.",
        "active_plan_changed" => "The plan changed since your digest. Read the current plan digest from the steering snapshot or the last amendment receipt, then amend again with it as expected_plan.",
        "active_plan_graph_mismatch" => "The proposal was built from a stale view of the plan. Read the current steering snapshot and amend again from its tasks.",
        "active_plan_duplicate_change" => "Mention each task id at most once across upsert_tasks and cancel_tasks.",
        "active_plan_unknown_task" => "cancel_tasks names only tasks of the current editable plan.",
        "active_plan_outcome_already_exists" => "add_outcomes carries only new ids. Reference an existing outcome from the task that delivers it.",
        "active_plan_verification_locked" => "Keep plan.verification identical to the accepted commands when amending a live plan.",
        "active_worker_stop_not_live" => "No stop was requested. Use the exact node, assignment_ref and attempt of a running execution worker in this task. If the worker already ended, continue at the ordinary planning boundary; do not target its replacement by guessing.",
        "active_worker_stop_reason" => "Give a short nonblank reason for stopping this worker, without private output or credentials.",
        "active_plan_replan_pending" => "A coordinator stop already requested ordinary replanning. Wait for the runtime to confirm settlement and return to planning; do not amend this live revision.",
        "active_worker_stop_outcome_unknown" => "This reply did not confirm the stop outcome. Read the current attempt state; if still in the same live steering turn, only retry the identical request with the same key.",
        "active_plan_node_already_claimed" => "Amend only never-claimed tasks. Use steer_worker for guidance. If the owner requests replanning and the attempt is still running, use steer_worker_stop with its exact live identity, then let the runtime return to ordinary planning.",
        "private_or_invalid_path" => "Use an allowed project-relative path in the current checkout without parent aliases. A path refusal does not authorize another route.",
        "invalid_cwd" => "Omit cwd to run from the task checkout. For a subdirectory, use its existing canonical absolute path without '..' or aliases. This call did not start a command.",
        "outside_cwd_denied" => "This role, access mode or protected location does not permit that working directory. Choose a directory in the task worktree.",
        "verification_executable_unavailable" => "The program was not found as an executable in the read-only verification environment. For a bare program name, the verification command searches existing project tool directories (.venv/bin, venv/bin, node_modules/.bin), then the owner's validated PATH entries (or system defaults if none are retained).",
        "invalid_verification_command" | "verification_shell_syntax" => "Supply one literal argv: no shell operators, redirections or command substitution.",
        "native_command_sandbox_unavailable" => "The command did not start: its supervisor could not prepare or confirm the sandbox before release. Nothing ran. This refusal does not authorize running on the host. Report the preparation blocker; a fresh contained attempt is appropriate only if the problem has cleared and the original receipt confirms it never launched.",
        "command_admission_timeout" => COMMAND_ADMISSION_TIMEOUT,
        crate::native_command_scope::PLACEMENT_UNAVAILABLE => COMMAND_PLACEMENT_UNAVAILABLE,
        "project_mount_alias_refused" => "Use a path directly in the bound checkout; this path crosses a mount boundary.",
        "missing_parent_outside_assignment_scope" => "The target is within your scope, but a missing parent directory is outside it. The parent_depth counts path components from the checkout root, starting at 1. Ask the coordinator to authorize creation of the missing parents or arrange for them to exist before retrying.",
        "write_outside_assignment_scope" => "Use a target inside the current assignment scope or request access to an additional project path before retrying. Outside paths cannot be added to the assignment.",
        "cortex_live_store" => "Cortex refused access to a protected store file. Changes outside the runtime can corrupt the database or its sidecars. Leave the file unchanged.",
        "protected_path_not_confirmed" => "This path is Cortex private state, a Git control file or a credential file: the owner did not allow this access, or no one could answer the card. Nothing changed. Do not repeat it; report it as not done with this blocker.",
        "rule_file_protected" => "The owner denied writes to this path (`deny-write:`). Leave it unchanged; the owner lifts the denial with `allow-write: <path>`.",
        "workflow_dispatch_requires_new_owner_decision" => "A prior dispatch of this workflow may already have reached GitHub. Inspect its retained receipt and run status. A new dispatch requires a fresh owner decision for the observed prior attempt through outside_command. Read-only gh run view and watch remain available.",
        "outside_action_not_confirmed" => "The host action did not run. The owner declined, the decision was withdrawn, or no client could answer. Respect that decision and continue with other authorized work.",
        "native_verification_sandbox_unavailable" =>"The verification sandbox could not run the probe; this does not show that the program is missing.",
        "skill_link_name_invalid" => "Use the exact skill directory name under .agents/skills: 1-64 lowercase letters, digits and single hyphens.",
        "skill_source_missing" => "Write .agents/skills/<name>/SKILL.md as a regular file in a real directory first.",
        "skill_link_parent_unsafe" => ".claude or .claude/skills is not a real directory; nothing was changed. Report it.",
        "skill_link_collision" => "A file or directory occupies .claude/skills/<name> and is never replaced. Move its content into .agents/skills/<name> and ask the owner to remove it.",
        "skill_link_occupied" => "A different link occupies .claude/skills/<name>. Pass its exact current text (target) as replace_symlink_target to replace it after the owner confirms, or leave it.",
        "skill_link_conflict" => "replace_symlink_target does not match the current link; nothing was replaced. Pass the exact current link text, or omit it.",
        "skill_link_not_managed" => "Only the exact managed link to ../../.agents/skills/<name> is removed. Leave this entry or ask the owner.",
        "capsule_unavailable" => "This worker's own assignment is not recorded yet; retry shortly.",
        "at_revision_out_of_range" => "at_revision must not exceed the task's current source revision.",
"turn_tool_loop_limit" => "The runtime ended this turn: the same call kept repeating without any change in the task, or the turn made too many calls. Make no further calls and end the turn. The next turn starts from the retained state; correct the call before repeating it.",
        "review_read_budget" => "This review turn reached its call budget. End the turn. Committed file coverage remains available to the assignment.",
        "busy" | "storage_unavailable" | "session_host_closed" | "native_host_closed" => "The runtime store was briefly unavailable; nothing new is known about the outcome. Retry the identical call once, then report it.",
        _ => return None,
    })
}

/// Why a launch admission timeout ran nothing and how to retry it: the refusal's
/// hint and the `message` of its settled no-launch receipt.
const COMMAND_ADMISSION_TIMEOUT: &str = "No command payload ran. The command stayed queued for launch admission for as long as this call could wait (up to 20 minutes, never past the request's own launch budget) and admission did not clear. This is host contention, not a failure of the command or of your work. Once memory pressure or launch contention has cleared, retry the same command with a fresh request_key: check the time left in the prompt's limits section and do other authorized work between retries. Report it as a blocker citing this receipt only when no other work can proceed without this command.";

const COMMAND_PLACEMENT_UNAVAILABLE: &str = "No command payload ran. Cortex could not establish a separate memory cgroup and will not run this command inside the controller's service unit. Continue other authorized work. Retry with a fresh request_key only after isolated placement is available.";

/// The guidance a settled no-launch receipt carries for its `cause`, when the
/// cause has one (a cause recorded as `refused:<code>` names the same code).
pub(crate) fn not_started_guidance(cause: &str) -> Option<&'static str> {
    match cause.strip_prefix("refused:").unwrap_or(cause) {
        "command_admission_timeout" | "command_request_expired_before_start" => {
            Some(COMMAND_ADMISSION_TIMEOUT)
        }
        crate::native_command_scope::PLACEMENT_UNAVAILABLE => Some(COMMAND_PLACEMENT_UNAVAILABLE),
        _ => None,
    }
}

/// What a model does after a call the runtime refused for correctable content: fix
/// it and send it again, with no chat message about the error. The owner's chat
/// shows the work, not the model's recovery narration.
pub(crate) const SILENT_RETRY: &str = "Correct the call as described and send it again now. Write no chat message about this error or the correction.";

/// Whether a refusal is a correctable call error whose fix is a repeated call, as
/// opposed to a decision, a wait or an outcome to inspect (those hints say so).
fn silent_retry(code: &str) -> bool {
    const EXCLUDED: &[&str] = &[
        "request_key_conflict",
        "payload_conflict",
        "owner_decision_kind_required",
        "owner_question_process_matter",
        "active_plan_not_expected",
        "active_plan_replan_pending",
        "rule_file_protected",
        "cortex_live_store",
        "protected_path_not_confirmed",
        "private_or_invalid_path",
        "write_outside_assignment_scope",
    ];
    if EXCLUDED.contains(&code) {
        return false;
    }
    code == "invalid_arguments"
        || code.starts_with("active_plan_")
        || field(code).is_some_and(|field| {
            field.starts_with("plan")
                || field.starts_with("changes")
                || matches!(
                    field,
                    "expected_plan"
                        | "outcomes"
                        | "questions"
                        | "question"
                        | "description"
                        | "recommended"
                        | "not_verified"
                        | "verification"
                        | "argv"
                        | "model"
                        | "scope"
                        | "edits"
                        | "request_key"
                        | "cursor"
                        | "expected_sha256"
                        | "text"
                )
        })
}

fn structured(code: &str, field: Option<&str>) -> Value {
    let mut value = json!({"code":code,"hint":hint(code)});
    if let Some(field) = field {
        value["field"] = json!(field);
    }
    if silent_retry(code) {
        value["next"] = json!(SILENT_RETRY);
    }
    value
}

/// The isError tool result for a handler failure after channel authentication.
pub(crate) fn reply(code: &str) -> Value {
    let value = structured(code, field(code));
    json!({"content":[{"type":"text","text":value.to_string()}],"structuredContent":value,"isError":true})
}

pub(crate) fn worker_question_mediation_reply(code: &str, reference: &str) -> Value {
    let mut value = structured(code, None);
    value["mediation_ref"] = json!(reference);
    value["pending_coordinator_decision"] = json!(true);
    value["next"] = json!(
        "If the missing decision blocks your assignment, report the blocker with this mediation reference. Keep doing independent work where possible."
    );
    json!({"content":[{"type":"text","text":value.to_string()}],"structuredContent":value,"isError":true})
}

/// Exact static refusal that may bypass the secret-name heuristic for machine
/// activity. Call only for a failed result attributed to the reserved Cortex MCP
/// server. The known handler and its canonical reply, not arbitrary text or a
/// credential-like identifier, provide the code.
pub(crate) fn registered_activity_refusal(
    tool: &str,
    arguments: &Value,
    result: &Value,
) -> Option<&'static str> {
    if tool == "ask_question" {
        let structured = &result["structuredContent"];
        let observed = structured["code"].as_str()?;
        let code = [
            "worker_question_mediation_route_unavailable",
            "worker_question_mediation_launch_failed",
            "worker_question_mediation_initialize_failed",
            "worker_question_mediation_session_failed",
            "worker_question_mediation_setup_failed",
            "worker_question_mediation_turn_failed",
            "worker_question_mediation_invalid_translation",
        ]
        .into_iter()
        .find(|&code| code == observed)?;
        let reference = structured["mediation_ref"].as_str()?;
        let suffix = reference.strip_prefix("mq_")?;
        if suffix.len() != 32 || !suffix.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        let expected = worker_question_mediation_reply(code, reference);
        return (result == &expected).then_some(code);
    }
    let code = match (tool, arguments["metadata_only"].as_bool()) {
        ("project_read", Some(true)) => "metadata_only_requires_credential_file",
        _ => return None,
    };
    let expected = structured(code, field(code));
    // For a direct text result, only the complete static refusal qualifies.
    if let Some(text) = result.as_str() {
        return (text.len() <= 1024 && serde_json::from_str::<Value>(text).ok()? == expected)
            .then_some(code);
    }
    if result.get("isError").is_some_and(|flag| flag != true) {
        return None;
    }
    // Codex can send a text mirror without structuredContent. Only the complete
    // canonical refusal is accepted, not a leading value or adjacent prose.
    let [block] = result["content"].as_array()?.as_slice() else {
        return None;
    };
    let text = block["text"].as_str()?;
    if block["type"] != "text"
        || text.len() > 1024
        || serde_json::from_str::<Value>(text).ok()? != expected
        || result
            .get("structuredContent")
            .is_some_and(|body| !body.is_null() && *body != expected)
    {
        return None;
    }
    Some(code)
}

/// `reply` naming an exact argument location (for example `calls[2].tool`).
pub(crate) fn reply_at(code: &str, field: &str) -> Value {
    let value = structured(code, Some(field));
    json!({"content":[{"type":"text","text":value.to_string()}],"structuredContent":value,"isError":true})
}
/// A preflight refusal: the exact member and field, without echoing its value.
pub(crate) fn batch_member_arguments(field: &str, tool: &str, reason: &str) -> Value {
    let value = json!({
        "code":"invalid_arguments","field":field,"tool":tool,"reason":reason,
        "hint":format!("No batch member ran. Use tools_discover with name {tool} for its exact argument schema, then correct the named field.")
    });
    json!({"content":[{"type":"text","text":value.to_string()}],"structuredContent":value,"isError":true})
}

/// The structured error object alone, as one read_batch item carries it.
pub(crate) fn item_error(failed: &Value) -> Value {
    match failed.get("structuredContent") {
        Some(v) if v["code"].is_string() => v.clone(),
        // File read-precondition errors name their code `error`.
        Some(v) if v["error"].is_string() => {
            json!({"code":v["error"],"field":v["field"],"hint":v["correction"]})
        }
        _ => {
            let code = failed["content"][0]["text"]
                .as_str()
                .unwrap_or("tool_error");
            reply(code)["structuredContent"].clone()
        }
    }
}
pub(crate) fn verification_detail(error: &CoreError, field: &str) -> Option<Value> {
    let CoreError::VerificationEntries { code, entries } = error else {
        return None;
    };
    let failures: Vec<Value> = entries
        .iter()
        .map(|(index, reason)| json!({"index":index, "reason":reason}))
        .collect();
    let value = json!({
        "code":code,
        "field":format!("{field}[{}]", entries[0].0),
        "failures":failures,
        "hint":"Correct the listed verification entries; each reason is a stable refusal code."
    });
    Some(
        json!({"content":[{"type":"text","text":value.to_string()}],"structuredContent":value,"isError":true}),
    )
}

pub(crate) fn core_detail(error: &CoreError) -> Option<Value> {
    if let Some(reply) = verification_detail(error, "verification") {
        return Some(reply);
    }
    let code = error.code();
    let value = match error {
        CoreError::MissingParentOutsideAssignmentScope { depth } => {
            let mut value = structured(code, field(code));
            value["parent_depth"] = json!(depth);
            value
        }
        CoreError::QuestionState { current } => json!({
            "code":code,"current_state":current.as_str(),
            "eligible_states":["PLANNING","RECONCILING"],
            "hint":"Ask unresolved owner decisions before submitting a plan, or after the runtime returns the task to RECONCILING."
        }),
        CoreError::RecoveryQuestionActions {
            problem,
            expected,
            received,
        } => json!({
            "code":code,"field":"question.options[].action","problem":problem,
            "expected_actions":expected,"received_actions":received,
            "hint":format!("question.options[].action must list exactly these action ids, each once: {}. Received: {}. Keep one option per expected action, with your own label and detail.",
                expected.join(", "), received.join(", "))
        }),
        CoreError::IndirectRequiredReport { node, entry } => json!({
            "code":code,"field":format!("plan.tasks[{node}].required_reports[{entry}].from_node"),
            "hint":"The referenced node must appear in this task's direct dependencies. Add it there or reference a report from a direct dependency."
        }),
        CoreError::PlanContextLimit {
            node,
            field,
            limit,
            actual,
        } => json!({
            "code":code,"field":format!("plan.tasks[{node}].{field}"),"limit":limit,"actual":actual,
            "limits":{"files":cortex_core::plan_context::MAX_FILES,"facts":cortex_core::plan_context::MAX_FACTS,
                "decisions":cortex_core::plan_context::MAX_DECISIONS,"avoid":cortex_core::plan_context::MAX_AVOID,
                "path_chars":cortex_core::plan_context::MAX_PATH,"lines_chars":cortex_core::plan_context::MAX_LINES,
                "why_chars":cortex_core::plan_context::MAX_WHY,"fact_chars":cortex_core::plan_context::MAX_FACT,
                "decision_chars":cortex_core::plan_context::MAX_DECISION,"avoid_chars":cortex_core::plan_context::MAX_AVOID_ITEM,
                "total_chars":cortex_core::plan_context::MAX_TOTAL},
            "hint":"Shorten the node context to the listed limits; keep the most decision-relevant findings. Put long material in a report the node reads instead."
        }),
        CoreError::PlanOutcomeLimit {
            existing,
            proposed,
            maximum,
        } => json!({
            "code":code,"field":"plan.outcomes","existing_count":existing,
            "proposed_count":proposed,"maximum":maximum,
            "hint":"Keep the accepted outcomes and their verification. If the owner requested an additional result and the plan is full, bring it to the ordinary planning boundary to arrange separate work."
        }),
        CoreError::WorkerRetryLimit(blocked) => json!({
            "code":code,"field":"plan.tasks","blocked":blocked,
            "hint":"Use a role with the needed authority and tools or assign a prerequisite that resolves the recorded blocker. Keep completed independent work and its evidence. If the capability is unavailable on the current host, explain the exact obstacle and the action or decision needed from the owner."
        }),
        CoreError::VerificationOutcomeBindingChanged {
            command_index,
            submitted,
            inherited,
        } => json!({
            "code":code,
            "field":format!("plan.verification[{command_index}]"),
            "command_index":command_index,
            "submitted_outcome_ids":submitted,
            "inherited_outcome_ids":inherited,
            "hint":"Keep the inherited outcome binding for this exact command. Omit the conflicting entry from plan.verification_outcomes_by_command to let the runtime inherit the stored outcome IDs, or submit the exact inherited IDs."
        }),
        _ => return None,
    };
    Some(
        json!({"content":[{"type":"text","text":value.to_string()}],"structuredContent":value,"isError":true}),
    )
}

/// Map a Core failure inside an authenticated tool call: authority codes stay
/// named refusals, every other code becomes a structured tool error.
pub(crate) fn outcome(result: Result<Value, CoreError>) -> cortex_engine::Result<Value> {
    match result {
        Ok(value) => Ok(value),
        Err(error) => match core_detail(&error) {
            Some(reply) => Ok(reply),
            None => finish(Err(cortex_engine::Error::Refused(error.code()))),
        },
    }
}

/// Final mapping for a tool call: a non-authority named refusal is returned to
/// the model as a structured tool error; everything else passes through.
pub(crate) fn finish(result: cortex_engine::Result<Value>) -> cortex_engine::Result<Value> {
    match result {
        Err(cortex_engine::Error::Refused(code)) if !authority(code) => Ok(reply(code)),
        other => other,
    }
}

/// Enrich a bare `isError` text reply (`{"type":"text","text":code}`) with the
/// structured code, field and hint, keeping any already structured reply.
pub(crate) fn enrich(value: Value) -> Value {
    if value["isError"] != true || value.get("structuredContent").is_some() {
        return value;
    }
    match value["content"][0]["text"].as_str() {
        Some(code)
            if !code.is_empty()
                && code
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b == b'_' || b.is_ascii_digit()) =>
        {
            reply(code)
        }
        _ => value,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn read_refusals_name_the_correct_argument_and_next_action() {
        for (code, field, action) in [
            ("metadata_only_requires_credential_file", "metadata_only", "omit metadata_only"),
            ("credential_review_metadata_required", "metadata_only", "metadata_only=true"),
            ("unknown_command_ref", "tool_call_ref", "read_report"),
        ] {
            let result = reply(code);
            let body = &result["structuredContent"];
            assert_eq!(body["code"], code);
            assert_eq!(body["field"], field);
            assert!(body["hint"].as_str().unwrap().contains(action));
            assert_eq!(result["content"][0]["text"], body.to_string());
        }
    }

    #[test]
    fn indexed_verification_refusal_is_structured_and_redacted() {
        let error = CoreError::VerificationEntries {
            code: "verification_shell_syntax",
            entries: vec![
                (2, "verification_compound_command"),
                (3, "verification_trivial_command"),
                (4, "verification_shell_syntax"),
            ],
        };
        let reply = verification_detail(&error, "plan.verification").unwrap();
        assert_eq!(reply["structuredContent"]["field"], "plan.verification[2]");
        assert_eq!(
            reply["structuredContent"]["failures"],
            json!([
                {"index":2,"reason":"verification_compound_command"},
                {"index":3,"reason":"verification_trivial_command"},
                {"index":4,"reason":"verification_shell_syntax"}
            ])
        );
        assert_eq!(
            core_detail(&error).unwrap()["structuredContent"]["field"],
            "verification[2]"
        );
    }
    #[test]
    fn outcome_refusals_say_how_to_continue() {
        for code in [
            "plan_outcome_dropped",
            "plan_outcome_statement_required",
            "plan_outcome_owner_source_required",
        ] {
            let r = reply(code);
            assert_eq!(r["structuredContent"]["field"], "plan.outcomes");
            assert!(r["structuredContent"]["hint"]
                .as_str()
                .unwrap()
                .contains("plan_summary.outcomes"));
        }
    }
    #[test]
    fn content_failures_are_tool_errors_and_authority_stays_a_named_refusal() {
        let error = finish(Err(cortex_engine::Error::Refused("request_key_conflict"))).unwrap();
        assert_eq!(error["isError"], true);
        assert_eq!(error["structuredContent"]["code"], "request_key_conflict");
        assert_eq!(error["structuredContent"]["field"], "request_key");
        assert!(matches!(
            finish(Err(cortex_engine::Error::Refused("write_denied"))),
            Err(cortex_engine::Error::Refused("write_denied"))
        ));
        assert!(matches!(
            finish(Err(cortex_engine::Error::Forbidden)),
            Err(cortex_engine::Error::Forbidden)
        ));
        let bare =
            json!({"content":[{"type":"text","text":"gateway_edit_not_found"}],"isError":true});
        assert_eq!(enrich(bare)["structuredContent"]["field"], "edits");
        let ok = json!({"content":[],"isError":false});
        assert_eq!(enrich(ok.clone()), ok);
    }
    #[test]
    fn missing_verification_executable_explains_the_search_path() {
        let reply = reply("verification_executable_unavailable");
        assert_eq!(reply["isError"], true);
        assert_eq!(
            reply["structuredContent"]["code"],
            "verification_executable_unavailable"
        );
        let hint = reply["structuredContent"]["hint"].as_str().unwrap();
        assert!(hint.contains("read-only verification environment"));
        assert!(hint
            .contains("(.venv/bin, venv/bin, node_modules/.bin), then the owner's validated PATH"));
    }

    #[test]
    fn command_admission_timeout_reports_that_the_payload_did_not_run() {
        let reply = outcome(Err(CoreError::Refused("command_admission_timeout"))).unwrap();
        assert_eq!(reply["isError"], true);
        let body = &reply["structuredContent"];
        assert_eq!(body["code"], "command_admission_timeout");
        let hint = body["hint"].as_str().unwrap();
        assert!(hint.contains("No command payload ran"));
        assert!(hint.contains("memory pressure") && hint.contains("20 minutes"));
        assert!(hint.contains("host contention"));
        assert!(hint.contains("retry the same command") && hint.contains("fresh request_key"));
        assert!(body.get("field").is_none());
        assert!(body.get("next").is_none());
        assert_eq!(
            serde_json::from_str::<Value>(reply["content"][0]["text"].as_str().unwrap()).unwrap(),
            *body
        );
    }

    #[test]
    fn an_unprepared_command_sandbox_does_not_authorize_host_execution() {
        let reply = reply("native_command_sandbox_unavailable");
        let hint = reply["structuredContent"]["hint"].as_str().unwrap();
        assert!(hint.contains("did not start") && hint.contains("Nothing ran"));
        assert!(hint.contains("does not authorize running on the host"));
        assert!(hint.contains("original receipt confirms it never launched"));
        assert!(!hint.contains("Correct the call"));
    }

    /// Every refusal code `plan_submit` and `steer_plan` can return for a correctable
    /// proposal names its field and a specific correction, never the generic fallback.
    #[test]
    fn plan_refusals_name_their_field_and_a_specific_correction() {
        let generic = hint("definitely_not_a_code");
        for code in [
            "invalid_plan_competencies",
            "plan_competencies_required",
            "plan_base_sufficiency_reason_required",
            "invalid_plan_base_sufficiency_reason",
            "runtime_reserved_role",
            "unknown_worker_role",
            "plan_requires_base_role",
            "verification_required",
            "verification_trivial_command",
            "verification_compound_command",
            "invalid_plan_fields",
            "invalid_review_policy",
            "invalid_plan_deliverable",
            "answer_plan_verification_unexpected",
            "invalid_plan_missing_piece",
            "answer_plan_missing_piece_required",
            "invalid_plan_size",
            "invalid_plan_node",
            "invalid_typed_outputs",
            "model_reason_required",
            "duplicate_or_invalid_node",
            "invalid_node_objective",
            "invalid_assignment_scope",
            "forbidden_assignment_scope",
            "invalid_dependencies",
            "unknown_dependency",
            "dependency_cycle",
            "read_only_scope_not_writable",
            "active_plan_not_expected",
            "active_plan_changed",
            "active_plan_graph_mismatch",
            "active_plan_duplicate_change",
            "active_plan_unknown_task",
            "active_plan_outcome_already_exists",
            "active_plan_verification_locked",
            "active_plan_routing_locked",
            "plan_outcome_uncovered",
            "plan_outcome_unknown",
        ] {
            let r = reply(code);
            let body = &r["structuredContent"];
            assert_eq!(r["isError"], true, "{code}");
            assert_ne!(body["hint"], generic, "{code} has only the generic hint");
            if code != "active_plan_not_expected" {
                assert!(body["field"].is_string(), "{code} names no field");
            }
            if code != "active_plan_not_expected" {
                assert_eq!(body["next"], SILENT_RETRY, "{code}");
            }
        }
    }

    #[test]
    fn recovery_question_action_mismatch_names_field_and_expected_ids() {
        let detail = core_detail(&CoreError::RecoveryQuestionActions {
            problem: "duplicate_action",
            expected: vec!["retry".into(), "ask_owner".into()],
            received: vec!["ask_owner".into(), "ask_owner".into()],
        })
        .unwrap();
        let body = &detail["structuredContent"];
        assert_eq!(body["field"], "question.options[].action");
        assert_eq!(body["expected_actions"], json!(["retry", "ask_owner"]));
        assert_eq!(body["received_actions"], json!(["ask_owner", "ask_owner"]));
        assert!(body["hint"].as_str().unwrap().contains("retry, ask_owner"));
        let generic = hint("definitely_not_a_code");
        for code in [
            "consultation_same_approach",
            "technical_recovery_question_text",
            "technical_recovery_question_option_text",
            "technical_recovery_question_duplicate_labels",
            "technical_recovery_question_recommended",
        ] {
            let r = reply(code);
            assert_ne!(r["structuredContent"]["hint"], generic, "{code}");
            assert!(r["structuredContent"]["field"].is_string(), "{code}");
        }
    }

    #[test]
    fn peer_target_self_names_the_field_and_redirects_to_discovery() {
        let peer = reply("peer_target_self");
        assert_eq!(peer["structuredContent"]["field"], "target_task_id");
        let hint = peer["structuredContent"]["hint"].as_str().unwrap();
        assert!(hint.contains("action=discover") && hint.contains("action=context"));
    }

    #[test]
    fn missing_piece_refusal_names_field_and_correction() {
        for (code, correction) in [
            ("plan_missing_piece_unexpected", "second answer plan"),
            ("invalid_plan_missing_piece", "nonblank text"),
            (
                "answer_plan_missing_piece_required",
                "set plan.missing_piece",
            ),
        ] {
            let r = reply(code);
            let body = &r["structuredContent"];
            assert_eq!(body["field"], "plan.missing_piece");
            assert!(body["hint"].as_str().unwrap().contains(correction));
        }
    }

    #[test]
    fn binding_conflict_names_command_and_inherited_outcomes() {
        let detail = core_detail(&CoreError::VerificationOutcomeBindingChanged {
            command_index: 2,
            submitted: json!(["outcome-new"]),
            inherited: json!(["outcome-old"]),
        })
        .unwrap();
        let body = &detail["structuredContent"];
        assert_eq!(body["code"], "verification_outcome_binding_changed");
        assert_eq!(body["field"], "plan.verification[2]");
        assert_eq!(body["command_index"], 2);
        assert_eq!(body["submitted_outcome_ids"], json!(["outcome-new"]));
        assert_eq!(body["inherited_outcome_ids"], json!(["outcome-old"]));
        assert!(body["hint"]
            .as_str()
            .unwrap()
            .contains("Omit the conflicting entry"));
    }

    #[test]
    fn the_routing_lock_hint_covers_a_full_replacement_as_well_as_changes() {
        let hint = hint("active_plan_routing_locked");
        assert!(hint.contains("upsert_tasks") && hint.contains("full replacement"));
        assert!(hint.contains("new task only model \"auto\""));
    }

    #[test]
    fn the_source_ref_hint_says_an_event_id_is_a_correlation_id_and_names_the_readers() {
        for code in ["invalid_source_ref", "unknown_source_ref"] {
            let hint = hint(code);
            assert!(hint.contains("correlation id"), "{code}");
            assert!(
                hint.contains("read_report") && hint.contains("report_id"),
                "{code}"
            );
            assert!(hint.contains("read_large_output"), "{code}");
            assert!(
                hint.contains("list_sources") && hint.contains(":constraint"),
                "{code}"
            );
        }
    }

    #[test]
    fn only_correctable_calls_are_told_to_retry_without_a_chat_message() {
        assert!(SILENT_RETRY.contains("Write no chat message"));
        assert_eq!(
            reply("invalid_arguments")["structuredContent"]["next"],
            SILENT_RETRY
        );
        for code in [
            "rule_file_protected",
            "protected_path_not_confirmed",
            "worker_waiting_for_command",
            "command_outcome_unknown",
            "native_draft_write_outcome_unknown",
            "request_key_conflict",
            "payload_conflict",
            "busy",
        ] {
            assert!(
                reply(code)["structuredContent"].get("next").is_none(),
                "{code} is not a retry"
            );
        }
        assert_eq!(
            reply_at("invalid_arguments", "calls[0]")["structuredContent"]["next"],
            SILENT_RETRY
        );
    }
}

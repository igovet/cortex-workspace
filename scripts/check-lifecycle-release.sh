#!/usr/bin/env bash
# Internal test-fast step. The runner provides a private account, test target
# and GNU timeout around the entire sequence. Never call a package builder.
set -euo pipefail
umask 022
export LC_ALL=C CORTEX_REQUIRE_RESTART_JOURNEYS=1
: "${CARGO_TARGET_DIR:?run scripts/cortex-xtask.sh test-fast --only lifecycle}"
: "${CARGO_BUILD_BUILD_DIR:?run scripts/cortex-xtask.sh test-fast --only lifecycle}"
evidence=${CORTEX_LIFECYCLE_EVIDENCE-}
prior=${CORTEX_LIFECYCLE_CARGO_PASSES-}
unset CORTEX_LIFECYCLE_EVIDENCE
unset CORTEX_LIFECYCLE_CARGO_PASSES
if [[ -n $evidence || ! -f $prior ]]; then
    prior=
fi
results=()
bash docs/project/spec/check.sh --check-pins
receipt=$(mktemp -- "$HOME/lifecycle.XXXXXXXX")
trap 'rm -f -- "$receipt"' EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
run_tests() {
    cargo test --locked --offline --color never "$@" | tee "$receipt"
}
# Only the package runner requests a receipt. Keep the exact selectors and a
# digest of each checked stream, without publishing private raw test output.
record_pass() {
    if [[ -n $evidence ]]; then
        local hash
        hash=$(sha256sum < "$receipt")
        results+=("${hash%% *}  $*")
    fi
}
already_passed() {
    [[ -n $prior ]] && grep -Fxq -- "$1" "$prior"
}
# Cargo exits successfully even when a test was renamed and its filter
# matches nothing. Require each distinct name once and check the whole run.
exact_tests() {
    local package=$1 harness=$2
    shift 2
    local name
    local remaining=()
    for name in "$@"; do
        if ! already_passed "test $name"; then remaining+=("$name"); fi
    done
    if (( ${#remaining[@]} == 0 )); then return; fi
    set -- "${remaining[@]}"
    local args=(-p "$package")
    if [[ $harness == lib ]]; then args+=(--lib); else args+=(--test "$harness"); fi
    run_tests "${args[@]}" -- --exact --format pretty --color never --test-threads=1 "$@"
    awk -v names="$*" '
        BEGIN {
            n = split(names, tests, " ")
            for (i = 1; i <= n; i++) expected["test " tests[i] " ... ok"]++
        }
        /^running / { runs++; if ($0 != "running " n (n == 1 ? " test" : " tests")) bad++ }
        /^test result:/ {
            summaries++
            if (index($0, "test result: ok. " n " passed; 0 failed; 0 ignored; 0 measured;") != 1) bad++
            next
        }
        /^test / { observed[$0]++; count++ }
        END {
            for (line in expected) if (expected[line] != 1 || observed[line] != 1) {
                print "Missing or duplicate lifecycle result: " line > "/dev/stderr"
                bad++
            }
            exit !(n && runs == 1 && summaries == 1 && count == n && !bad)
        }
    ' "$receipt"
    record_pass "$package" "$harness" "$@"
}
scenario() {
    local harness=$1 feature=$2 selector=$3 witness=$4
    run_tests -p workspace-service --features "$feature" --test "$harness" -- "$selector"
    if [[ $(grep -Fxc -- "$witness" "$receipt") != 1 ]]; then
        echo "Missing or duplicate lifecycle result for $selector" >&2
        exit 1
    fi
    record_pass workspace-service "$harness" "$feature" "$selector" "$witness"
}

exact_tests cortex-core lib \
    lifecycle::transition::tests::review_queue_is_idempotent_and_protects_every_binding \
    lifecycle::transition::tests::obsolete_packet_is_retired_before_claim_or_deferred_to_final_review \
    lifecycle::transition::question::tests::restart_question_authority_and_batch_are_one_decision \
    lifecycle::transition::worker_retry::tests::exact_attempt_and_open_question_take_precedence_in_any_order \
    lifecycle::transition::worker_retry::tests::outside_receipt_requires_consistent_identity_and_settlement \
    lifecycle::transition::worker_retry::tests::restart_reverification_never_replays_commands_with_unknown_effects \
    workspace::control::coordinator_card_tests::a_retried_replacement_cannot_revive_a_stale_worker_question
exact_tests cortex-core lifecycle_differential task_lifecycle_matches_tlc_reference
exact_tests cortex-core transition_differential tlc_review_commands tlc_restart_questions_and_answers tlc_receipt_actions
exact_tests cortex-core node_review \
    upgraded_node_review_does_not_dispatch_twice_for_one_execution \
    cancelled_node_review_only_blocks_the_same_accepted_execution
exact_tests cortex-core outcome_delivery independent_issue_closure_resumes_only_the_executor_missing_a_check
exact_tests cortex-core orchestration_fixes worker_local_handoff_preserves_sibling_progress_and_old_revision
exact_tests cortex-core scheduler_parity \
    parallel_scope_request_checkpoints_only_the_caller_and_preserves_coordinator_input \
    parallel_scope_request_keeps_solo_worker_replan \
    parallel_worker_replan_preserves_independent_work_and_consultation \
    parallel_worker_replan_preserves_owner_obstacle_for_multiple_requesters
exact_tests cortex-core stall_dead_ends \
    exhausted_checkpoints_route_together_after_temporary_settlement \
    exhausted_infrastructure_can_reach_its_linked_consumer
exact_tests cortex-core phase_readiness \
    delayed_outcome_review_survives_owner_stop_and_wakes \
    runtime_edges_and_held_waits_filter_conflicts_and_wakes \
    scoped_review_reports_the_same_writer_that_blocks_claim
exact_tests cortex-core external_job_watch repeated_stale_wakes_switch_to_polling_until_a_change_or_deadline
exact_tests cortex-engine lib \
    schema::parallel_scope_request_describes_the_worker_checkpoint_only_on_execution
exact_tests cortex-core lifecycle_parity \
    retry_after_boot_preserves_the_orphaned_question_for_one_delivery \
    worker_answer_during_restart_gap_reaches_replacement_once \
    restarted_question_group_with_stale_member_is_not_partially_rebound \
    resume_after_claimed_command_delivers_recorded_exit_to_same_branch
exact_tests workspace-service lib \
    machine::sprint_materialize::tests::sprint_backfill_invalidates_stale_start_and_edit_exactly_once \
    native_results::refusal_limit_tests::native_submission_hands_two_exact_replacements_to_review_but_refuses_a_second_criterion \
    native_documents::required_read_tests::exact_required_read_survives_reopen_but_not_a_replacement_attempt \
    native_driver::restart_question_tests::exhausted_worker_closes_only_its_settled_attempt \
    native_driver::restart_question_tests::visual_failure_distinguishes_blocked_dependents_from_delayed_siblings \
    native_controls::resume_tests::parallel_exhaustion_holds_both_nodes_and_routes_once_at_idle \
    native_runtime::refill_tests::restarted_verification_delivers_one_coordinator_prompt \
    native_driver::restart_question_tests::worker_failure_drains_independent_ready_and_delayed_nodes \
    native_runtime::pump_tests::worker_local_failure_preserves_batch_and_stale_revision_stops_it \
    native_controls::resume_tests::technical_delivery_upgrade_waits_for_an_answer_before_one_relaunch \
    native_recovery::restart_tests::technical_delivery_upgrade_preserves_owner_pauses_and_recovery_barriers \
    native_driver::restart_question_tests::restart_question_waits_for_every_answer_then_rebinds_once \
    native_driver::restart_question_tests::restart_question_survives_a_failed_sibling_until_the_replacement_can_run \
    native_driver::restart_question_tests::restart_question_stale_or_nonquestion_wait_does_not_hold_retry \
    native_driver::restart_question_tests::restart_question_answer_does_not_clear_an_unknown_command_effect \
    native_commands::recovery_tests::restart_preserves_a_recorded_exit_and_rejects_duplicate_finishes
if [[ -z $prior ]]; then
    scenario native_desktop restart-census worker-question-restart-probe \
        'worker question restart journeys passed: question, question-batch, question-term, question-delayed-exit, question-fence'
else
    for journey in question question-batch question-term question-delayed-exit question-fence; do
        if ! already_passed "journey $journey"; then
            scenario native_desktop restart-census "worker-question-restart-probe=$journey" \
                "worker question restart journeys passed: $journey"
        fi
    done
fi
scenario native_desktop restart-census waits-restart-handoff-probe \
    'waits restart journey (waits-restart-handoff-probe) passed'
scenario native_desktop restart-census waits-restart-outage-probe \
    'waits restart journey (waits-restart-outage-probe) passed'
scenario native_sessions test-observations outside-restart \
    'outside restart: dispatch, intent, process, settlement, response and confirmation survived two restarts'
if [[ -n $evidence ]]; then
    set -o noclobber
    printf '%s\n' "${results[@]}" "lifecycle complete ${#results[@]}" > "$evidence"
fi

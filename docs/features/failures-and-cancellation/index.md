# Failures, cancellation, and disconnects

> Status: migrated from the former ACP reference. Statements were not re-verified line by line against source in this pass; claims without a source path are unverified until reviewed. The former Python runtime was removed on 2026-11-16: references to its modules and tests were dropped, and statements that cited them describe behavior carried from that implementation that has not been re-verified against the Rust runtime.

Scope: crash/uncertain-outcome handling without duplicate mutation, hidden
paid work, accidental rollback, or cleanup of user resources. It covers the
permission bridge and binding registry, capacity, delivery ledger, questions and steering, process identity and recovery, isolated workspaces, and the route-profile fallback denylist.

A worker that ends its turn after receiving a pending command reply or a `command_not_settled` refusal can receive up to two same-session follow-ups. Workspace waits for the supervised commands identified on that attempt and supplies their final receipts. This also covers a command that settles between the pending reply and the end of the turn. The command supervisor retains its original deadline. Missing terminal evidence blocks continuation.

`command_wait` can also read a settled command receipt on the same channel,
including a host command that ran without supervised waiting. It does not
launch or restart anything. A nonzero exit is a recorded exit; a timeout, stop
or signal is an incomplete command outcome. Both can be returned by a successful
wait. A live host command still requires supervised waiting to park a worker.

When retries are exhausted or the owner resumes, recovery can retire a delivery
to a confirmed exited worker whose channel has been revoked. Recovery still
requires evidence of the original command's settlement.

Unstarted `command_run` and `outside_command` calls have one 240-second
launch budget from receipt of the complete MCP frame, before the call waits
for the serial lane. Permission, admission and preparation do not renew it.
Cortex checks this budget at payload release and again immediately before
executing the payload. This is separate from the requested post-launch
execution timeout and from the shorter host admission wait.

An exact MCP cancellation or closure of the relay's request stream revokes
an uncommitted launch. The broker reads these signals even while it must
defer delivery of a later mutation. When the input queue fills, the broker
fences outstanding uncommitted command launches before pausing intake. The
refusal identifies the queue limit as `command_ingress_overloaded_before_start`.
The connection remains available for unrelated calls. A
client-local timeout that leaves the relay open and sends no cancellation is
not observable; the launch budget still applies. An expired request that
reached command settlement is recorded as not started, with cause
`command_request_expired_before_start`. A process already authorized for
release keeps its own execution deadline and receipt; transport loss is not
evidence that it had no effects. A delivered pending reply still refers to
the same supervised request and does not reset either deadline.

While a command waits (for host admission or an owner permission decision) the
broker keeps reading the connection. Later serial work (commands, `project_write`,
`project_edit`) is held in arrival order and starts only after the waiting
command settles; independent reads, including a `read_batch` whose members are
all unprotected relative project reads or other independent reads, are
answered meanwhile. A `project_write` or `project_edit` carries its own request
lifetime: an exact cancellation, an expired launch budget or the overload fence
reaching it before its first file effect is a terminal refusal
(`request_cancelled_before_effect`, `request_expired_before_effect`,
`request_overloaded_before_effect`) recorded under its request key, and the file
is not touched. A write that already committed keeps its terminal outcome, which
a repeat of the same request key returns. The owner permission wait for a
command observes the same cancellation and expiry: the open decision is
withdrawn (`request_cancelled`, `request_expired`) and the command settles
without launching. Owner permission checks for the original command are unchanged.

Loss of the initialized Cortex MCP connection during a Codex prompt is
recorded as `cortex_mcp_transport_closed` in the attempt's `prompt_failure`.
The bounded `mcp_transport_close` field identifies how the broker connection
ended, separately from the later ACP process shutdown.
Worker recovery uses the existing transport-failure retry and waits for
settlement and reconciliation of uncertain effects.

Host command receipts distinguish a deadline (`timeout`) from a process-wait
error (`wait_failed`). When the broker observes a signal ending the command,
it records `process_signalled` and the signal number. None of these outcomes
proves that the command had no effects; reconcile the receipt and current state
before considering another run.

## Closing a task with conflicting records

Workspace shows **Not confirmed** when its saved execution records disagree.
The owner can inspect them through **Open Diagnostics** or confirm **Close as
is…**. Only the close disposition is recorded: no work is repeated, no process
is stopped or resumed, and the conflicting evidence is kept. After restart,
the task still shows **Closed by you · Not verified**, not a decision waiting
for the owner. It is grouped under **Closed, not verified**, not **Done**, and
cannot unblock a dependent task. See [Workspace task execution](../../cortex-workspace/local-task-execution.md#recorded-data-and-pending-questions).

## 1. Failure classification

`engine.failure_classification.classify(kind, message=None, exit_code=None,
signal=None)` maps an observed `EngineTurnFailed.kind`/JSON-RPC error text
into one of eight closed classes: `engine_failure`, `transport_failure`,
`rate_limited`, `authorization_loss`, `provider_restriction`, `refusal`,
`cancellation`, `indeterminate`. Matching is bounded substring search over a
short, already-captured string — never a scan of raw engine stdout/stderr,
never a regex with backtracking risk. Unknown/ambiguous input is always
`indeterminate`, never guessed as `engine_failure`.

In the former runtime, `_process_new_events`'s
worker-prompt-failure path called `classify()` before considering a
fallback attempt; only `engine_failure` is
`is_fallback_eligible()`. `authorize_fallback`
independently refuses any class outside
`KNOWN_FALLBACK_ELIGIBLE_CLASSES` (only
`engine_failure`/`capacity_unavailable`), so a rate-limit/auth-loss/
provider-restriction reading of the same failure never reaches route/
consent evaluation at all — two independent gates, not one.

Note: a downstream engine's own transport EOF (`kind="transport_eof"`) is
classified `engine_failure`, not the new `transport_failure` class — this
codebase already raises exactly that kind for "the engine process itself
became unreachable", and the existing fallback tests depend on that
being fallback-eligible. `transport_failure` is reserved for ACP
host-connection-level markers (`broken_pipe`, `connection_reset`,
`writer_closed`) this codebase does not currently raise as an
`EngineTurnFailed` kind.

A worker's Cortex MCP channel is separate from its engine process. When the
brokered Cortex MCP server has already answered `tools/list` and then exits
nonzero on its own, the runtime reports
`mcp_server_crashed`. The running prompt turn is cancelled and fails as
`cortex_mcp_connection_failed:mcp_server_crashed`. That kind classifies as
`indeterminate`, so it is never fallback-eligible. It is recorded as
`assignment_failed` only when the assignment has no `worker_result` or
`worker_question`, and it never gets the same-session completion follow-up,
which could only ask for publication through the lost tools. The runtime's
bounded retry then opens a fresh attempt,
with a fresh server, only after it confirms the old attempt is absent. An
uncertain action receipt or the retry limit returns the node to the coordinator
instead. A clean exit (the engine closed its own client) and the runtime's own
release are not losses. Before this, the broker kept reporting `ready`, so a
worker whose Cortex calls then all failed with `Transport closed` could end its
turn and be recorded as `worker_ended_without_result`. The stdio server itself no longer
ends on a reply it cannot encode. A non-UTF-8 file name (decoded with
`surrogateescape`) is shown as U+FFFD. A reply that is not JSON becomes that
request's own `-32603` error, which directs only an exact retry.

An authenticated replacement relay starts a new server generation and discards
the previous generation's readiness and tool/schema receipt. A known failure
remains visible until a matching response to that replacement's actual
`tools/list` proves a complete list with the required publication tools and
object input schemas. An incomplete, malformed or paginated list fails closed
as `mcp_tools_incomplete`; merely connecting or answering `initialize` cannot
suppress the prompt watcher's named loss. Replies and exits from older
generations, or replies arriving after their server's exit, cannot alter current
readiness. A complete replacement creates fresh evidence; it does not authorize
replaying an uncertain action or bypassing attempt reconciliation.

Separately, `engine.failure_classification.route_failure(error)` decides
whether an engine's JSON-RPC error is about the route rather than the work.
It reads only the adapters' own structured `data` fields, never message text:
codex-acp 1.13.0's `codexErrorInfo` (`usageLimitExceeded`, `rateLimitExceeded`)
and claude-agent-acp 0.81.0's `errorKind` (`rate_limit`, `billing_error`,
`account_on_hold`, `model_not_found`). A worker turn refused this way fails
as `EngineTurnFailed("route_unavailable:<reason>")`. That classifies as
`rate_limited` or `provider_restriction`, so it is still never fallback-eligible,
and the route is recorded unavailable for automatic routing (see
[routing and fallback](../routing-and-fallback/index.md#automatic-worker-routing-unavailable-routes)).

### MCP tool errors

The native gateway reports every failed Cortex tool call by its stable code;
enforcement does not depend on how a failure is reported. After the channel is
authenticated, a handler failure is an `isError` tool result whose structured
content carries `code`, the offending `field` when known and a short corrective
`hint`, for example `request_key_conflict`, `gateway_write_conflict`,
`invalid_scope`, `synthesis_gaps_undisclosed`
(with the current gap names) or `pipeline_missing`. Authority failures stay
JSON-RPC `-32001` refusals named `authority_refused: <code>` with
`data: {code, retryable: false, hint}`: a channel that is no longer current, a
tool not offered to the role or stage (`tool_not_offered`), a read-only role,
an owner-protected path (`write_denied`) or a missing owner confirmation
(`deletion_not_confirmed`). `result_submit` keeps its own split between
correctable content refusals (tool errors) and named refusals. Arguments that do
not match the advertised schema are `-32602 invalid_arguments` with a pointer to
the live schema. Hints are fixed text; they never include another task's data, a
path outside the project or a credential.

The former Python MCP server distinguishes a typed portable failure from an unexpected storage
exception. Its portable envelope retains a bounded identifier code, `category`,
`retry_eligible` and `write_state`, with fixed, value-free guidance. It does not
copy exception remediation/details or arbitrary fields, which can contain local
paths or policy values. Route-policy migration, unsupported-version and malformed
policy errors have specific safe corrections.

`TaskMachine.submit_plan` checks authorization and the recorded key/payload before
reading current model policy. An exact accepted replay returns the stored result,
even if that policy is no longer available; a changed payload under that key is
rejected. The model preview is read-only and precedes plan writes in the same
transaction. A portable refusal there is marked `rejected` (except a declared
`indeterminate_write`); it records no accepted plan, nodes or request receipt.
`list_route_options` uses the same safe translation for its read-only failure.

A portable failure caught at an unknown stage is not proof of rollback:
`write_state=uncertain` and `retry_eligible=false` require reconciliation using
only the identical request and delivery key. Even a validation-category error can
occur while preparing a reply after commit. A raw storage/unknown exception still
returns conservative `storage_error`; that label alone does not prove a disk
outage or a commit outcome. Its public cause uses the exception class and a
standard errno reason, never the exception-owned reason or filename.

The former Python no-paid scenario exercised real
policy validation through dispatch and stdio, controlled precommit/commit/reply
faults, rollback, exact replay, key conflicts and concurrent identical requests.
It observes transaction state in disposable stores. It neither diagnoses an
earlier runtime nor injects faults into live tasks. See the
[scoped command](../../project/verification.md#plan-error-recovery).

## 2. Retry policy and reconciliation

`engine.retry_policy.decide(operation, attempt_number, reconciled=...)`
names which operations are safely repeatable
(`CAPACITY_RESERVATION`/`WORKER_SESSION_OPEN` — no prior external effect)
versus which require an explicit, positive `reconciled=True`
(`ENGINE_PROMPT_TURN`/`PUBLICATION` — may already have mutated externally).
Without reconciliation, `decide` always refuses retry
(`reconciliation_required_but_not_performed`); callers then record an
`indeterminate` outcome rather than ever claiming exactly-once.

Replacement requires evidence that superseded work has settled. The Rust recovery path preserves unsettled effects as unknown and uses durable attempt and request identities. See [native recovery](../../../crates/workspace-service/src/native_recovery.rs).

### Transient engine failures

- **Coordinator launch.** The native host makes one rapid second attempt only
  for a transport loss during configuration or access-mode setup before the
  session is bound, and only after the first attempt is confirmed exited. A
  final `coordinator_session_start_failed` follows the existing task recovery
  strategies, not a separate timed retry window. See
  [native session start failures](../recovery-and-replacement/index.md#native-session-start-failures).
- **Coordinator turn.** If the reply to a dispatched turn is lost after it
  advanced the task state or plan revision, or saved the final synthesis, the
  runtime continues from that checkpoint without replaying the turn.
  Otherwise `native_turn_outcome_unknown` continues on the current
  approach. Without real progress, the third identical interruption starts a cooldown;
  each recurrence schedules the next one. The first five waits are 5, 15, 30,
  60 and 60 minutes. On the sixth series, the runtime records the reason and
  hands the stop to the bounded technical recovery consultation instead of
  scheduling another infrastructure cooldown. A valid changed diagnosis resumes
  planning; an unavailable or repeated diagnosis stays owed with a bounded
  consultation cooldown across restart, without asking the owner to authorize
  another retry. Real progress such as a completed node or passed check resets the
  series; accepting a new plan by itself does not. On resumption, the runtime
  re-verifies uncertain effects rather than replaying the interrupted prompt.
  See [the task lifecycle](../task-lifecycle/index.md#no-stop-policy-and-the-strategy-ladder).
- **Workers.** In `retry_lost`, an assignment whose attempt ended for an
  infrastructure reason (see [Why a worker attempt ended](#why-a-worker-attempt-ended))
  is retried on the runtime's backoff. The `ASSIGNMENT_RETRIED` event records
  `failure_class`, the observed `ending`, `failed_at`, `retry_not_before` and
  `infrastructure_retry`. These retries never escalate the node, never take a
  rung of the strategy ladder and never end in `worker_retry_limit`: a streak
  longer than the 600 s window waits the longest ordinary delay (60 s), and a
  node lineage (the node and its review fixes, in every plan revision since the
  task was last reopened) has 6 ordinary infrastructure retries. After that the
  node waits on a growing delay (5 minutes, doubling up to one hour;
  `infrastructure_wait: true`, one `LOOP_BROKEN` with action
  `infrastructure_wait`) and is retried by the runtime when the delay ends,
  without a replan, or at once when the owner chooses Retry (`OWNER_RETRY_REQUESTED`
  ends every pending delay of the task). A route failure (`capacity_unavailable`) is bounded the same
  way. A full engine connection and a clearly typed temporary provider
  rate/quota refusal are not failures at all: the worker waits
  (`waiting_for_engine_capacity`, `waiting_for_provider_capacity`), is not
  retried or counted, and restarts on the same route; cancellation, pause and stop
  end the wait with nothing launched. Ambiguous, auth, billing and invalid-model
  errors keep the failure path above. An owner pause (`owner_paused`) is
  retried at once and not counted. A restart (`runtime_restart`) is retried at once
  too and never counts toward the lineage budget, but it has its own bound: the
  restarts of one node lineage since the task last made progress (`TASK_PROGRESS`),
  was reopened or the owner chose Retry are counted (`restart_retry` on
  `ASSIGNMENT_RETRIED`); after 3 the next restart waits like an exhausted lineage
  (`infrastructure_wait`, one `LOOP_BROKEN`), and after 2 such waits the runtime
  holds the exhausted node for a delivery decision. At a service stop
  the runtime records, once per running worker, what its retained copy changed and
  the engine session it held (`ASSIGNMENT_CHECKPOINT_RECORDED`, `engine_session`);
  the retry reports `observed_session: saved` when such a session is on record, and
  the replacement continues it with `session/load` only when the engine advertised
  `loadSession` and the route, checkout, role and instructions are unchanged (see
  `session_resume`), after the recorded command outcomes are reconciled; otherwise it
  starts fresh from the checkpoint. The service does not wait for a model turn to
  reach a safe point: a turn cannot be held inside the stop bound, so the stop ends
  it and the checkpoint carries what was recorded.

  **Independent work after a worker failure.** A worker that cannot use its
  route or visual evidence, or exhausts ordinary retries, can leave its own
  step failed while other branches continue. Core records `WORKER_FAILED`
  with `deferred_handoff` on the exact assignment. A delayed independent
  step keeps its retry time. The driver uses the original reason for recovery
  once independent work drains. Dependents still require a successful result.

  **Runtime decision after a persistent infrastructure failure.** When a worker node's
  infrastructure budget is spent (6 ordinary retries of a lineage, 6 route failures, or
  the restart cap) the runtime decides by itself and opens no owner question. It keeps
  retrying the node on the growing delay and records that decision once per series
  (`INFRASTRUCTURE_WAIT_DECIDED_BY_RUNTIME`, `decision: retry_on_growing_delay`); the
  task keeps its state and independent nodes run on. After three waits of 5, 10 and
  20 minutes (two waits for restarts), the next loss records
  `infrastructure_exhausted` on `ASSIGNMENT_RETRIED`. This holds the exact node in
  its current revision. Once independent work finishes and the runtime confirms
  process and command settlement, the driver submits the unfinished objective,
  failure class and prior attempts for a bounded delivery decision. The coordinator
  can propose a changed approach or ask for missing input or scope.
  Waiting for engine capacity (`capacity_unavailable`) is a process
  matter that is never paused: the node keeps waiting on the growing delay and the
  runtime records `CAPACITY_WAIT_DECIDED_BY_RUNTIME` (`decision: keep_waiting`) once per
  node lineage. A runtime question an earlier version left open in a store (any
  `runtime:infra:` key, including the former stall and dependency-no-progress questions)
  stays answerable: its answer is recorded as `INFRASTRUCTURE_QUESTION_ANSWERED`, the
  Workspace decision projection shows it `pending` with `decisions.answer` allowed in
  whatever non-terminal state the task kept, and it never outlives what it reports: the
  runtime marks it superseded and records `RUNTIME_QUESTION_WITHDRAWN` with the reason
  `plan_superseded`, `node_not_in_plan` or `condition_cleared` (its node completed, or
  the task made progress after a task-wide stall question). The check runs on
  `PLAN_ACCEPTED`, on every `TASK_PROGRESS`, in the stall sweep and once per store at
  service start. New questions require a coordinator or worker author. A model that
  lost the same node lineage twice is returned with its evidence to the coordinator.
  The approved next-build target lets the coordinator choose whether to retain the
  role, change the route or revise the assignment. Runtime enforces the remaining
  attempt bound and refuses an unchanged retry. A quality retry (`result_refused`,
  `degenerate_turn`, `indeterminate`) supplies evidence for that decision; it does
  not silently choose another model.
  `TaskMachine._ready_nodes` holds the node until its delay ends, with the
  scheduler wait reason `retry_backoff`. The chat shows that wait as a card
  titled `Retry N: <node> — the worker's engine failed`.

### When an engine declines a worker turn

For an execution worker, a settled ACP `refusal` stops automatic attempts
for that step. Codex ACP v1 can also send a safety warning as a standalone
text update and return `end_turn`. Cortex recognizes only exact enrolled
notices in the pinned adapter's anonymous warning format, on the active
request's session during its first prompt. On a later prompt the legacy
update has no turn ID: Cortex shows a possible warning without changing the
ordinary continuation decision. Tool output, ordinary assistant items, quoted
examples, split text and cancelled prompts do not qualify.

Workspace shows the runtime's fixed notice in the main conversation. The
text-only case does not confirm why the provider returned the warning.
Cortex does not send its completion nudge, retry the held step or switch
models to repeat it. Already running commands retain their receipts, and
unknown effects still need reconciliation. Unrelated ready steps may continue;
the coordinator receives the held step and the already recorded partial
evidence. The observation does not submit a worker result or pass any check.

### Why a worker attempt ended

The current Rust prompt boundary in `crates/workspace-service/src/native_sessions.rs`
retains a fixed initiating category for an unknown prompt outcome. Before managed
shutdown, `native_runtime/turns.rs` captures it as optional `ending.prompt_failure`:
`deadline`, `protocol`, `interrupted`, `rpc`, `provider_limit`, `io`, or `other`.
This is separate from the observed exit or signal and transport close; `interrupted`
can include an unanswered runtime cancellation, not just an observed close. The
category is diagnostic only: it neither establishes effects nor changes retry
eligibility. A partial writer change listing remains incomplete when the turn
outcome is unknown; reconcile uncertain effects before retrying.

When Workspace revokes a live worker channel during managed shutdown, the
authority monitor may close the transport before the shutdown call reaches
the engine. The settled attempt records `host_shutdown` for that race only
after revocation commits. An earlier `authority_refused` or another observed
close reason is preserved.

When a worker attempt ends without an accepted result, the runtime records why
(`ATTEMPT_ENDED`, and the attempt's `assignment_failed` event that `retry_lost`
classifies): how the turn ended (the model ended it, the engine process exited,
the owner stopped the worker, the service stopped, the task was interrupted,
or a turn error code), the engine's exit status or signal, whether it exited
before the host asked, the transport close reason, a runtime cancel of one of
its permission requests under the read-only rule, the results it had refused
(count and last code), and the last 400 characters of its already redacted
stderr tail. No credential, argument or output text is kept.

| Class | Recorded when | Kind |
| --- | --- | --- |
| `result_refused` | the model ended its turn after refused results and no accepted one | quality |
| `degenerate_turn` | the turn tripped the degenerate-turn watchdog | quality |
| `indeterminate` | the model ended its turn without submitting anything | quality |
| `worker_lost` | the process vanished without the model ending its turn, the only refusals were for checkout changes, or the last submission was refused because the checkout kept changing | infrastructure |
| `sandbox_unavailable` | the attempt's last command could not get a sandbox (`native_command_sandbox_unavailable`, `git_context_unavailable`) | infrastructure |
| `owner_paused` | the owner stopped the worker or paused the task | infrastructure |
| `runtime_restart` | the service stopped or restarted (including an engine the stop terminated before the service saw its own stop signal, and a worker start the stop cut short), or the driver was cancelled | infrastructure |
| `transport_failure` | the turn ended with an unknown outcome or a transport error | infrastructure |
| `engine_failure` | any other engine error, including a worker session start that failed with its process confirmed exited (`native_worker_start_failed`) | infrastructure |

For an assignment-local startup failure or a confirmed worker exit with unfinished
work, the runtime records the observed cause in the transaction that releases
capacity and marks the provision terminated. A concurrent scheduler retry sees
that cause. The runtime parks dependency and external job waits before checking
for an unfinished assignment. Parked waits and completed results stay intact.

The infrastructure classes are `engine_failure`, `transport_failure`,
`worker_lost`, `authorization_loss`, `capacity_unavailable`, `owner_paused`,
`runtime_restart`, `sandbox_unavailable` and `verifier_environment`. An attempt
with an accepted result records nothing. An interrupted attempt's end also
records who ended it (`origin`): `owner` for the owner's stop or pause,
`service_stop` for a service stop, and `runtime` when the runtime itself stopped
the batch (recovery or a changed plan).

A running command's receipt names who stopped it in the same way: the owner's
command stop records `owner_stopped`, a stop the runtime makes (automatic
recovery, an accepted result that supersedes the worker's uncited commands, a
coordinator's stop of the worker) records `runtime_stopped`, and a command
stopped because it lost its authority records `authority_changed`.

A store error inside a runtime transition (`storage_unavailable`) is none of
these. The driver retries the transition from the unchanged state after 1, 3
and 10 seconds. If it still fails, the task keeps its state (for example
VERIFYING after an approved review) with the blocker
`runtime_storage_transition_failed` and a `TASK_TRANSITION_HELD` event. Nothing
is classified, no continuation is recorded and the task does not go back to
planning.

### Repeated refusals inside one attempt

After an ordinary review encounters a recorded unstable revision, it can send
a blocker-only `INCOMPLETE` submission with a fresh request key and named
`not_covered` entries. The runtime keeps the report and the original instability
observation and returns control to the coordinator. Verification and completion
still need independently reviewed inputs. Findings, check claims and replacement
decisions continue through the ordinary revision guard.

A worker may correct a refused `result_submit` and submit again in the same
turn. When the same correctable refusal (the same code and the same named items)
reaches its second occurrence in one attempt, the runtime records the submission
instead, with what stays open disclosed, and records `LOOP_BROKEN` (kind
`result_refusal`). It never records a pass:

- A check without a blocker is recorded as not run or unverified with a runtime
  blocker; unread required predecessor reports (a review's) and unread required
  reports of an execution worker are disclosed as an `unverified` runtime limit
  (the result then carries the runtime-only `required_reports_waived` flag).
- A review whose parts stay uncovered, that returned INCOMPLETE without naming
  them, or that returned BLOCK without findings, is recorded INCOMPLETE with those
  parts not covered (dead end `other_role_work`) and an `unverified` limit.
- A failed check that stays open (`open_failed_check`, `omitted_failed_check`, an
  invalid retraction or supersession) makes an execution assignment failed, with
  the open check as its blocker (`other_role_work`; the omitted failed runs are
  cited as failed), and an approving review INCOMPLETE. A failed outcome without a
  dead end is recorded with one.

Stricter bounds stay: two refusals for missing report sections or unread changed
files, one repair offer for a failed check. A refusal for a checkout another
writer keeps changing (`review_project_revision_*`, `review_resubmit_required`),
a command that is still running (`command_not_settled`) and a malformed
submission are never relieved this way and never count toward this limit.

A correctable result refusal leaves the worker's running commands available on
the same channel and with the same references. Once the result commits, the
runtime stops any uncited commands still running on that attempt's channel.

### Native authentication loss

A positively classified native-account auth failure has a separate **one-shot,
same-route** recovery path. Cortex terminates the owned engine process and
requires observed absence before launching a replacement, allowing the native
CLI to re-read its own account state. Cortex neither reads/copies token values
nor calls a login, token-refresh, usage prompt or keepalive command.

- **Coordinator launch and turn:** the allowance is committed before teardown
  as a `task_events` progress event with kind `COORDINATOR_AUTH_RETRY`. Launch
  and turn share that fence, including after runtime recovery. Only a successful
  prompt records `COORDINATOR_AUTH_RECOVERED` and ends the episode; a successful
  open alone does not reset it. A second auth failure retains
  `COORDINATOR_AUTH_BLOCKED`, checked before another launch during recovery.
  An explicitly identified new user input may make one manual-login probe
  (`COORDINATOR_AUTH_PROBE`), without replenishing the automatic retry allowance.
- **Worker:** `retry_lost` reconciles action receipts, confirms process absence
  and revokes the old channel before making the node pending. The
  `ASSIGNMENT_RETRIED` event commits `auth_retry=true` with that state change.
  One allowance applies to a node/plan revision, including runtime restarts.
  The replacement pins the previous audited connection, engine, model and effort
  and still passes current dispatch authorization. Missing or no-longer-authorized
  route identity blocks rather than choosing another account.
- Both paths use the existing retry window/backoff. Auth replacement is not a
  quality retry and does not raise model tier or authorize fallback. Rate-limit
  and provider-restriction behavior is unchanged.
- A turn with observed prose/tools or changed coordinator state is not blindly
  replayed. Worker replay additionally requires an explicitly safe first-turn
  failure; an auth loss during a later continuation blocks. Unknown process exit
  or incomplete action receipts still block replacement.

If the replacement also loses authentication, Cortex stops automatic recovery
and shows `engine_authentication_required`, directing the user to
`claude /login` or `codex login` before resuming. Unsafe replay and an exhausted
retry window also stop visibly. There is no automatic alternate route or
escalation for this blocker. Restarting can repair stale in-memory account state;
it does not guarantee renewal of an expired or revoked native login.

### Native CLI login keepalive (removed)

The standalone login keepalive script and its optional `systemd --user` timer were Python-era tooling and were removed on 2026-11-16 without replacement. The runtime never performed a re-login on its own; a needed re-login is reported by the engine, and the owner re-authenticates the native CLI.

### Project scans outside the store's write lock

Some write transactions decide on an observed project revision: a review result binding, completion
and answer checks, verification credit, synthesis, the execution baseline and
the review waiver. Each one used to scan the project inside `BEGIN IMMEDIATE`;
synthesis scanned at least four times. SQLite's write lock covers the whole
database, so every other writer, including another chat's runtime on the same
project, failed with `database is locked` once its 15 s busy timeout ran out.
`TaskMachine` and `synthesis.complete` now scan once before the transaction
(`observed_project`,
`observation_snapshot`), and every capture of that root
inside the transaction returns that observation. The scan holds the
project-change lock (`.cortex/.project-mutation.lock`, shared) until the
transaction ends. A gateway file effect (`project_write`, `project_edit`,
`project_mkdir`, `project_delete`, `project_skill_link`) holds that lock
exclusively, so such an effect still cannot land between the scan and the
decision. Native engine tools were never excluded by either lock.

### Contended writes and transient lock errors

Scheduler and lifecycle writes run through `Store.immediate_write`: event append and claim, delivery and release marks, `return_to_coordinator`, coordinator turn start and end events, and assignment cancellation. It begins with `BEGIN IMMEDIATE`, so the busy timeout applies to the write lock itself. It retries a still-contended lock up to eight attempts, sleeping 20 ms and doubling up to 0.4 s between attempts. A read on the same connection before `BEGIN IMMEDIATE` can fail at once with `SQLITE_BUSY_SNAPSHOT` regardless of the timeout, so these writers never read before taking the lock. Their transaction bodies must be replayable, because they can run more than once, and they neither begin nor commit a transaction themselves.

The controller treats a storage-contention error (`database is locked` or `storage_busy`) raised during a turn as a transient failed pass. It waits from 0.5 s, doubling up to 10 s, on the turn's cancellation event, then resumes from durable state. The turn is not unwound, so running workers are not torn down for it. The controller re-raises the error after 900 s of contention, when the turn is cancelled, or when the host transport is lost. Contention met while reconciling results, completing the task or retrying a lost worker is re-raised as well, instead of becoming a `BLOCKED` stop or a coordinator return that cancels the siblings.

A coordinator prompt that returned normally is not a failed engine call, even when recording its turn end is contended. Its bookkeeping writes (the `COORDINATOR_TURN_ENDED` event, the authorization-recovered mark, the delivered mark for the claimed events and the context-delivery confirmation) sit outside the prompt's failure handler. On contention they retry in place with the same backoff and one shared 900 s allowance, and the failure handler's own release, turn-end and delivery writes do too. Re-entering the pass instead would prompt the coordinator again. When the allowance is spent, the turn is cancelled or the transport is lost, the error ends the turn without a re-entry; it never becomes `coordinator_prompt_failed`, a `BLOCKED` stop or a sibling cancellation.

### Coordinator strategy decisions

A repeated technical work failure uses the existing scoped recovery channel before automatic route escalation, senior consultation or reassignment. The coordinator proposes an offered strategy and a changed approach. The runtime records the exact decision, checks remaining attempts and unsettled effects, and advances through the existing continuation. A non-escalating proposal controls the first accepted replacement plan's worker routes; it grants no access and never certifies completion. Current loop history includes the coordinator's selected strategies, while keeping one failure observation per stop. The existing overall attempt bound remains in force.

### Obstacles: owner actions, decisions and waits

Failures are classified into access, owner decision, external outage and technical (see [task lifecycle](../task-lifecycle/index.md)). What each class does while the task runs, verified against `crates/cortex-core/src/lifecycle/obstacles.rs`, its tests (`crates/cortex-core/tests/obstacles.rs`) and `crates/workspace-service/src/native_runtime.rs`:

A settled `project_delete` request refused with `deletion_not_confirmed` is still
evidence that the worker attempted the operation. The blocker classifier counts
that retained refusal as attempted work for the assignment, but it does not
authorize deletion, mark the path changed, or convert the refusal into a pass.

- **Execution access, coordinator first.** A refused method retains its failed assignment and enters the existing scoped handoff (`access_requires_diagnosis`). The coordinator can choose a changed approach within current authority, record a need for ordinary replanning, or confirm why indispensable access has no authorized alternative. Confirmation opens the existing owner action. Unsettled commands hold every disposition; a retry keeps the original scope and independent completed work. A failed diagnosis falls through ordinary recovery rather than manufacturing an owner question. Earlier execution access waits receive the same diagnosis on recheck; closing that superseded wait records `access_granted: false`, never a successful access probe.
- **Owner decision, coordinator first.** The classification records `OWNER_DECISION_REQUIRED` and the durable `OWNER_DECISION_COORDINATOR_REQUIRED` trigger and parks the node. The idle obstacle wait and the live execution loop serve the trigger even after restart and while independent nodes run. The coordinator retries that node with `owner_decision_retry` or asks the owner with `user_question_request`. A failed, timed-out or decision-less turn records `OWNER_DECISION_CONSULTATION_UNRESOLVED` for ordinary recovery. An explicit owner's answer retries exactly the blocked node and stays attached to that assignment. [Owner decision blockers](../steering-and-questions/index.md#owner-decision-blockers)
- **Access on a review node.** A failed reviewer or incomplete review returns the evidence to the coordinator through technical recovery. The coordinator must preserve independent review and can ask the owner a structured question when the evidence establishes that only the owner can provide the necessary access. Existing review access waits remain valid.
- **Execution network failures.** The first unreachable supported endpoint or HTTP 5xx can use the node’s scoped handoff for this revision. The coordinator chooses a changed authorized approach, requests replanning, or explains why the endpoint is indispensable. An unavailable or interrupted coordinator leaves the runtime to schedule the original recheck. The same handoff is never replayed. A spent handoff, provider hold or rate limit keeps the ordinary wait and repeat limits.

A scoped handoff trigger remains pending until its exact failed assignment has no unreleased capacity reservation and its effects no longer block a claim. The runtime checks this before starting the coordinator turn, and Core checks it again when admitting the handoff channel and accepting a retry. If the assignment is still settling, the runtime waits and rechecks without spending a handoff turn; independent assignments can continue. If a handoff turn had already started before interruption, recovery records its existing fallback instead of replaying it.
- **Recheck schedule in the store.** The environment recheck of an open owner action is persisted as `OWNER_ACTION_RECHECK_SCHEDULED {id, attempt, next_check_at}` and read back by `claim_environment_rechecks_tx`, so the backoff survives a store reopen or service restart and a second claim at the same instant is empty. External waits keep `next_check_at` in `EXTERNAL_WAIT_STARTED` and `EXTERNAL_WAIT_RECHECKED`.
- **Terminal closure.** When a task is cancelled, completed or otherwise reaches a terminal state, every open owner action is closed with `OWNER_ACTION_RESOLVED {by: task_terminal, state}`, every open external wait with `EXTERNAL_WAIT_ENDED {reason: task_terminal}` and open `pending_questions` are cancelled. This grants no access and is never recorded as a successful probe; a later environment claim for a terminal task returns nothing.
- **No access card without a named service.** A missing-access claim that names no service, host or credential (for example a worker that could not obtain data) is classified `technical` (`blocker_missing_access_unnamed`) and stays in the task's own flow; an owner action always names a concrete service. An open owner action is shown inside its task's page (same card and actions) as well as in the floating stack, so Open task lands on it.
- **Service-side rechecks.** `recheck_obstacles` (`native_runtime.rs`) runs due external waits through `probe_external` and the claimed environment actions through one preflight, without any model call. Covered by no-paid tests with a stand-in listener (down, then up) and a private D-Bus bus; no live-engine timer for task or coordinator elapsed time was exercised.

## 3. Cancellation (`session/cancel`)

`session/cancel` interrupts the current turn, revokes current worker channels, terminates owned sessions and persists RECOVERING (paused: the next message continues the task; `/cortex-stop` closes it). When it pauses a non-terminal task, the turn ends with a localized `turn_paused` line saying so, plus `turn_paused_unknown_actions` with the number of worker actions this stop cut off mid-way (open receipts whose channel the stop revoked). A lone cancel pauses the task only after a 5-second grace window with no following prompt (`DEFAULT_HOST_CANCEL_GRACE_SECONDS`); other clients pause at once. A deferred pause cannot write its `turn_paused` line into the cancelled turn, so the runtime shows a `turn_paused_earlier` notice, with the cut-off action count, at the start of the next turn. If the deferred pause itself fails, a `host_cancel_pause_failed` progress event records it, because the task may still be running. A prompt that answers a question on the held session also resolves the hold as steering. The cancellation path records `TURN_INTERRUPTED`, not `USER_STEERING`; `turn_interrupted` classifies as `cancellation` even when an adapter prefixes it with `engine_error`, and a cancelled worker never enters fallback routing. A worker whose engine open was still queued, or still starting, when its node was cancelled ends with `attempt` or `channel_revoked`. That worker gets only its `assignment_cancelled` event, never an `assignment_failed` as well. Its runtime node is durably `cancelled` first. A later user prompt can resume planning from durable state. That RECOVERING pass cancels only the assignments that were live at the stop (reason `replanning`); the work graph keeps an attempt that is already failed with its first reason and records no `work_attempt_sync_failed` for the repeat. It does not cancel unrelated tasks.

`/cortex-stop` permanently marks the task CANCELLED before cleanup. It closes
pending questions, fences late publications and cancels capacity-queued opens.
A captured `/cortex-finish` command or the Finish answer to a runtime stop question an earlier version stored (the runtime asks none now; see the [no-stop policy](../task-lifecycle/index.md#no-stop-policy-and-the-strategy-ladder))
uses the same cancellation cleanup, but also records `USER_FORCE_FINISHED`
with unfinished work. It is terminal `CANCELLED`, never verified `COMPLETED`.
A worker opened concurrently with cancellation is closed before its first prompt.
Reservations release only on observed process absence. Unknown engine liveness
remains a blocker; a terminal event alone never proves process exit. Terminal card
updates are retained and replayed if the client disconnected before seeing them.

### Recovery cancels only live assignments

A coordinator return records each affected node's revision, identifier,
previous status and assignment reference. A pending step can have no
assignment yet. In that case the event records the step and gives recovery
no process to terminate for it. A named blocker explains the return. After
independent work drains, the current plan enters recovery and older
revisions retain their recorded state.

Every path that stops or replans live work records the live set in the same transaction that cancels the pending and running nodes: `session/cancel` interruption, `propose_replan`, `return_to_coordinator` and both stop-question branches. Each writes a `LIVE_ASSIGNMENTS_CANCELLED` event naming the assignment references it cancelled. The RECOVERING step reads the captures not yet settled, cancels and terminates exactly those assignments, and sweeps only the owned provisioning attempts whose idempotency keys match them. Completed and failed assignments, and any assignment an earlier recovery already settled, are not touched. A completed worker still settling its result is left to its own settlement.

A completed node whose isolated copy cannot be transferred yet is not a reason to stop live work. While another worker of the task still holds a worker slot, a transfer refused before any file changed leaves that copy bound, records `ASSIGNMENT_WORKTREE_INTEGRATION_DEFERRED` with the refusal as `reason` and the live assignment references as `waiting_for`, and the task keeps executing: the live workers continue, independent nodes can still be claimed, and the copy's dependents wait. Each later pass retries the transfer. Only when no other worker is live does an unchanged refusal take the ordinary stop route, so it never cancels a worker or raises a question about that worker's copy. A worker counts as live only while its node is still running in the current revision; a failed or completed one never holds a copy back. See [workspaces and integration](../workspaces-and-integration/index.md#assignment-level-worktree-custody).

A failed node is decided without waiting for a completed copy whose transfer only waits for a busy destination (the repository lock, an earlier sprint task that may touch the same paths, another task's writer). Once no worker of the task is live, the technical failure returns to the coordinator (`RETURNED_TO_COORDINATOR`, reason `worker_failed`) at once; the copy stays bound and transfers on a later pass. Only an owner disposition of a copy, unsettled custody evidence (`assignment_worktree_not_settled`) or the task's own interrupted transfer still holds the failure route. The same decision is taken by the first driver pass after a service start, so a task left executing with a failed node and a waiting copy recovers without owner action. The waiting transfer records `ASSIGNMENT_WORKTREE_INTEGRATION_DEFERRED`, so the wait is never silent. The coordinator's next plan is judged without a checkout question for that copy: the runtime keeps its transfer required (`ASSIGNMENT_WORKTREE_TRANSFER_KEPT`) and the failed node's own copy, which holds no accepted work, is kept separately unasked (`runtime_retained_unaccepted_checkout`); see [workspaces and integration](../workspaces-and-integration/index.md).

Recovery releases capacity only after it observes process settlement. The engine
authority monitor closes the transport on revocation. For an exact pending
worker reply after a committed result, it waits up to ten seconds while the
owner epoch, plan revision, attempt, session and checkout remain current.
Sessions with attached external MCP servers retain immediate termination.
Broker calls and permission checks still require a live channel. The active
prompt also supervises revocation and cancellation. A missing final reply
leaves the turn outcome unknown and cannot complete its write attribution.

The captures survive a restart in RECOVERING. The RECOVERING-to-PLANNING transaction writes `LIVE_CANCELLATIONS_SETTLED` for the captures it covered. If a live worker's termination is not confirmed, the task moves to BLOCKED with `replanning_worker_termination_unconfirmed`, and a later recovery rechecks the same captured attempts. A node cancelled by a stop recorded before captures existed is captured on its first recovery with reason `unrecorded` and handled the same way.

### Degenerate model turns

A model turn can stream unusable text instead of acting: replay its own prompt,
loop on the same words, or write tens of kilobytes without a tool call. The
runtime does not settle such a turn as an ordinary reply. Every agent message of
a coordinator or worker turn streams through a watchdog
(`degenerate` in `crates/workspace-service/src/native_sessions.rs`) with four
text rules, and the turn's tool calls and silence add three more:

| Rule | Trips when |
| --- | --- |
| `echo` | an agent message contains text only the runtime's own prompt carries: `Cortex retained-state recovery capsule`, `<system-reminder>` or `Runtime status:` |
| `repetition` | a message of at least 1,000 characters repeats 30 % or more of its 16-character windows (sampled every 4 characters) |
| `length` | one agent message reaches 16,000 characters with no tool call between its parts |
| `refusal` | a runtime-driven turn ends with the ACP `refusal` stop reason |
| `tool_loop` | the turn repeats one tool call without any change in the task: the same call (tool and arguments, apart from `request_key`) refused with the same code 4 times (16 for refusals that only say the world has not settled, such as `command_not_settled`, `review_resubmit_required`, `review_project_revision_changed`, `busy` and `storage_unavailable`), or returning the same result 12 times with no call new to the turn in between. Calls the gateway refuses against the advertised schema (`invalid_arguments`, `tool_not_offered`) count as refusals |
| `tool_calls` | one turn makes more than 400 tool calls (coordinator) or 2,000 (worker) |
| `silence` | a turn gets no engine update for 20 minutes while none of its tool calls is in flight (a long command in flight is not silence) |

The last three rules live in `crates/workspace-service/src/native_turn_guard.rs`
(`TurnLimits`: `REPEATED_REFUSAL_LIMIT`, `REPEATED_RESULT_LIMIT`,
`COORDINATOR_CALL_CEILING`, `WORKER_CALL_CEILING`, `SILENCE_LIMIT`), count per
turn (every new prompt starts the counts again) and need nothing but the calls the
runtime already receives on the channel and `session/cancel`. Their
`NATIVE_TURN_DEGENERATE` event adds the tool name and the count (`tool`, `count`;
the seconds of silence for `silence`), never arguments or text. After a trip every
further call of the turn is refused with `turn_tool_loop_limit` until the engine
answers the cancel. From the trip on the turn is handled exactly like any other
degenerate turn (below), so it counts as a turn without progress.

The bounds come from retained production sessions: the largest ordinary message
was 4,748 characters (one legitimate consultant message 13,121), the largest
ordinary repeated-window share 0.045, and none of the markers appeared in seven
days of ordinary agent text. Agent thoughts are not watched by the text rules, and a tool call only ends a message; the tool-call rules count calls, not text.

On a trip the runtime records `NATIVE_TURN_DEGENERATE` (channel, session, role,
the worker's node and plan revision, the rule, the engine message id, the message
size and, for `repetition`, the share; never the text), sends `session/cancel`
and gives the engine the same 25 seconds as a revoked worker before the turn
ends with its outcome unknown and the session is terminated. Agent text that
arrives after the trip is not added to the conversation. Recovery depends on the role.

- A coordinator turn that committed a plan, question or synthesis keeps that
  result. Otherwise the runtime retries once in a fresh session with the same
  role, route and prompt. A second failure records `native_turn_degenerate` and
  requests a [scoped coordinator decision](../task-lifecycle/index.md#no-stop-policy-and-the-strategy-ladder).
  The runtime excludes an unchanged repair and validates the proposed strategy
  against available routes and remaining attempts.
- A worker turn ends with its node still open and its session terminated.
  The scheduler reconciles the lost assignment under the worker retry policy.

Direct `SessionDriver::prompt` callers outside the
runtime's turn loop still see a `refusal` stop reason as an ordinary reply.

### Stopping one worker command

Stopping a brokered gateway command is distinct from task or assignment cancellation. Cortex stores the request and the runner terminates that command's process group. The worker receives a structured `stopped_by_user` outcome and the reason, while the assignment remains active; the worker is instructed to continue without rerunning the same command unchanged. The command activity is a failure (not a successful command or a cancelled worker). A durable request acknowledgement is not proof of termination: confirmed termination is recorded only after kill and wait, while a command that exited first is recorded as a missed stop. An unresolved started-command record after a runtime crash is not proof that its operating-system process is still alive.

### Close and Continue on a task with an unknown outcome

**Close task** commits the owner's cancellation at admission. If an earlier
attempt's process is still unconfirmed when the close finishes, the close is
reported done anyway (receipt `processesUnconfirmed: true`, and
`OWNER_TASK_RESOLVED` records `processes_unconfirmed`): the task is closed
whatever that process did, so the window closes the card. Nothing claims the
process exited; Delete keeps refusing `active_execution` until restart recovery
settles it (see [recovery](../recovery-and-replacement/index.md#native-attempts-left-unconfirmed-by-an-earlier-host)).

A paused task that a restart held with an unknown outcome (for example
`native_session_outcome_unknown`) refuses a desktop message as `task_paused`.
**Continue** resumes it as RECOVERING with that reason; when every owned
process is confirmed gone (Resume refuses `native_shutdown_unconfirmed`
otherwise) it then continues like an owner message: the coordinator is
relaunched to replan from the retained state, instead of the task silently
staying in RECOVERING with no driver.

### What bounds every wait

No coordinator state or wait is left to run without a bound or a visible owner
state. The runtime's own bounds, in the order a stuck task meets them:

| State or wait | What bounds it | Exit |
| --- | --- | --- |
| One coordinator or worker turn that acts without effect | `tool_loop`, `tool_calls` and `silence` above, and the text rules; every trip is a degenerate turn | the turn is cancelled, its evidence is recorded, and the coordinator chooses the next permitted action in the approved target |
| PLANNING, RECONCILING, RECOVERING (coordinator turns) | 3 `NATIVE_COORDINATOR_CONTINUED` turns since the last `PLAN_ACCEPTED`, `VERIFICATION_*`, `REPLAN_REQUEST_ACCEPTED`, owner answer, owner steering, `AUTOMATIC_RESUMED` or `OWNER_TASK_RESUMED`. The driver allows 128 runtime steps in all (`native_progress_limit`) | `coordinator_no_progress_limit` records the no-progress evidence and returns it to the coordinator for a changed decision; the runtime may pause only after its bounded safety limit |
| EXECUTING (waiting for workers) | each worker turn is bounded as above; a lost process ends the turn at once (transport close), a live but silent one after 20 minutes of silence; a slot or scope wait has the scheduler's 30-minute `scheduler_capacity_timeout` (not while the holder is observed alive) | the node and evidence return to the coordinator for a permitted replacement or changed plan |
| REVIEWING | reviewers are workers: the same bounds; a fix and review round ends on unchanged files or repeated findings (`review_no_progress`) | coordinator selection of a changed recovery strategy for a repeated work failure; the existing total budget and final consultation still bound the loop |
| VERIFYING | The runtime records the first ordinary test failure and returns it for diagnosis. QA chooses the diagnostic method. Environmental failures retain bounded rechecks, and deadline or memory signals permit one exclusive retry. A matching base comparison is evidence for the worker. | Stop ends a command. Repeated failures reach the loop guard. |
| WAITING_USER | the owner's question (its card and notification are the visible state); no model call while it is open | the owner's answer, Continue, close as is, or Stop |
| Obstacle holds (access, external outage) | an owner action card or the runtime's recheck at 1, 2, 5, 10 and then every 30 minutes, without model calls | resolved by the owner or the recheck; the owner can dismiss |
| Provider route, capacity and quota holds | a recorded hold with its own expiry or probe; a waiting worker shows `waiting_for_engine_capacity` | the hold ends by itself or the owner changes the route |
| Infrastructure interruptions | 3 identical interruptions pause with back-off; a sixth coordinator-turn series goes to the consultation | timed retries after 5, 15, 30, then 60 minutes. Exhausted consultation recovery enters the runtime's own pause |
| The runtime's own pause | bounded series of strategies used up (see below) | the owner's Resume or message; no model call while paused |
| Sprint impact check, revision review | a coordinator turn (bounded as above) and a mandatory independent review | the owner's Apply or Reject in Hybrid and Manual sprints |

What no runtime bound ends: a verification or worker command that is still
running (a hung command is visible as a running command; the owner's Stop ends it)
and an unanswered owner question (by design the task waits for the owner). The
engine's token use during one turn is reported only when the prompt ends, so no
per-turn token budget can be enforced; the call, repetition and silence bounds
stand in for it.

### The runtime's own pause

When coordinator recovery is exhausted, the runtime records the bounded failure
and gives its evidence to the task's coordinator through the authenticated
channel. A grounded changed approach can return to planning. An unavailable
route or an empty, invalid or repeated decision remains visible as unresolved
and may lead to the runtime's safety pause.
The fourth unavailable admission pauses the task with a report. A loop can
accept two distinct retry diagnoses before the next exhaustion pauses it.
The approved target leaves retry, wait, replan and consultation choices with
the coordinator. Runtime retains only the safety bounds and enforcement.
The following situations can pause the task with a recorded report
(`cortex_core::lifecycle::runtime_pause`). Before that it always tries its next
strategy through the existing transitions, with bounded totals:

| Situation | Strategies tried first | Pause |
| --- | --- | --- |
| A stop that took every rung of the strategy ladder (verification, review, goal, worker) | repair, escalated route, senior consultation, reassignment; then the technical recovery consultation, which may grant at most 2 retries with new guidance per loop (`CONSULTATION_RETRY_LIMIT`) | the consultation's bounded attempts (`CONSULTATION_ATTEMPT_LIMIT`) or the next exhaustion after 2 granted retries; the runtime pauses without an owner recovery question |
| The no-progress verification guard (`verification_no_progress`) | one changed strategy selected by the coordinator through technical consultation | when the same loop recurs or consultation attempts run out |
| The checkout observation reaches its path limit | technical recovery can recheck the bound checkout | the pause retains the revision and the stopped driver phase. Resume runs that phase's observation again |
| A verifier environment that keeps failing | the waits and retries described above, then the technical recovery consultation | as for the ladder |
| A dependency decision without progress | two coordinator decision turns, then one replan of the step | the next dead end of the same node |
| A stall (no driver, no recorded wait, nothing recorded for 10 minutes) | one technical stop (`task_stalled`) that hands the task to its coordinator | the next stall |

The pause records:

- `TASK_PAUSED_BY_RUNTIME` with the situation, the reason, the node, what was tried,
  what stays blocked, the evidence (for a ladder loop its key, count, the stop text and
  the consultation's assessment) and the plain-language message;
- a runtime notice in the task's conversation (`workspace_runtime_notice`, a system
  row) with the same message in the task's language;
- for a loop, `LOOP_BROKEN` with the action `runtime_pause`. A path-limit
  stop also keeps the revision-bound `retry_unblocked` continuation for the
  stopped phase. Other exhausted consultations return to planning on Resume;
- the pause itself through the same record an owner pause writes
  (`OWNER_TASK_PAUSED`, `initiator: runtime`, `runtimePause`): open waits are kept and
  Resume restores exactly the saved state.

Nothing runs while the task is paused: the service's safety tick settles a runtime-paused task like an owner pause, stopping its running commands and ending its driver and the workers it runs. The owner continues it by Resume or by sending
a message (a message resumes a paused task and is delivered as steering). Resume of a
runtime pause (`OWNER_TASK_RESUMED` with `runtime_pause`) is owner input: every loop
window, the infrastructure lineage and restart counts, the dependency replan and the
coordinator return and replan budgets start afresh, so the runtime gets one more
bounded round; for the no-progress guard it runs exactly one more cycle, while a
message is new steering and starts a new guard window.

### Continuing an interrupted worker

When a worker attempt ends for an infrastructure reason (an owner pause, a
service stop or restart, a vanished process, an engine or transport fault) and the
node is retried, the replacement continues the same work instead of starting over.
The runtime keeps the worker's isolated copy for `runtime_restart`, `owner_paused`
and `worker_lost` retries (after the predecessor's process, channel and capacity
are confirmed gone) and rebinds it to the replacement. The replacement's assignment
brief carries `recovery_checkpoint`, built only from recorded state:
`completed_commands` with their recorded exit or signal (never their output),
`unsettled_commands` that have no recorded outcome, the count of recorded file
operations, `reports_already_read`, a bounded summary of the changes in the kept
copy (`changes_in_your_copy`, from `ASSIGNMENT_CHECKPOINT_RECORDED`), the recorded
ending, and the rule not to rerun a command listed as completed only to learn its
outcome. A check the replacement cites in `result_submit` still needs a receipt of
its own attempt; an earlier attempt's reference is recorded unverified with
`evidence_gap: foreign_attempt`. A second
interruption keeps the earlier attempts' commands. A quality failure (a refused
result, a degenerate turn) carries no checkpoint.

When the engine supports it, the replacement also continues the predecessor's
engine session instead of starting a new one (see
[Continuing an engine session](#continuing-an-engine-session)); the checkpoint stays
the brief the continuation receives. Otherwise the checkpoint is a new session with
a runtime-built brief. Required reports must be read again by the replacement
attempt; the result check binds reads to one attempt.

### Continuing an engine session

A worker's context is most of its cost, so an execution attempt continues the saved
engine session (`session/load` on a new engine process) when its work continues,
instead of re-reading everything in a fresh one. Nothing is kept alive: the process
of the earlier attempt ends as before, and the engine reloads the session it saved.

**Capability.** The client sends `session/load` only when that engine process's
own `initialize` reply advertised `agentCapabilities.loadSession: true`. Bundled
`codex-acp` 2.6.0 and `claude-agent-acp` 0.107.0 advertise it (their adapters take
`sessionId`, `cwd` and `mcpServers`, and reply after replaying the history);
OpenCode is not assumed. An absent or false value means a fresh session; no engine
is hard-coded.

**What is recorded.** `NATIVE_SESSION_CONFIGURED` carries the engine session id,
engine, model, parameters, the working directory and checkout the session was
created in, the worker profile, whether it was read-only, the assignment, a
digest of its instructions (`instructions_sha256`) and a digest of its stable
instructions (`stable_instructions_sha256`): the same text without the node's
competency modules, which the plan selects per node.

**When a session is continued.** Only for an execution worker, in these cases, each
only when the saved session's engine, model, parameters, directory and checkout,
profile, access class and stable instructions digest all equal the new attempt's
(a session recorded without the stable digest compares the full one), and the
predecessor's channel is revoked:

- `retry_checkpoint`: the node is retried after an infrastructure interruption, in
  its kept copy; the `recovery_checkpoint` is the continuation prompt. When the
  retried predecessor never configured a session (a restart cut its start short),
  the session of the predecessor it was itself retried from after an
  infrastructure ending is continued instead, back through every such attempt;
- `review_repair`: the node is re-executed after its own independent review asked
  for changes; the findings in `node_review_repair` are the continuation prompt;
- `same_role_node`: the next node of the same plan revision overlaps the paths of a
  node whose session just completed;
- `dependency_node`: the holder of the latest completed execution node this node
  depends on, from this or any earlier plan revision (a replan keeps finished nodes,
  and their sessions stay with the assignment that ran them);
- `required_report_node`: the holder of the completed node whose report this node
  lists under `required_reports`;
- `prior_revision_node`: the holder of the same node id completed in an earlier
  revision, else of a node of the same role in the latest earlier revision that
  completed one.

The four node kinds share one context gate. The session's size is its engine's own
context occupancy: the `used` tokens of the last `usage_update` the engine streamed
in the session's latest turn that carried one (the last model request's tokens against
the window it reports as `size`), stored with that turn's usage record
(`contextUsed`, `contextSize`; `context_basis: reported`). It is at most 120,000
tokens and, against the engine's `size` (else the route's model catalogue
`context_window_tokens`, recorded in the route decision), small enough to leave the
new brief (12,000 tokens assumed) and a fifth of the window free (`context_too_large`
otherwise). The turn totals of a prompt reply (`totalTokens`, `cachedReadTokens`)
are never used as the size: they add every model request of the turn, so Codex
reports one context once per request. When the engine sent no occupancy and the
catalogue has the window, the size is estimated from what was delivered to the
session's attempts (four bytes a token), 56,000 tokens for the first recorded turn
(the engine's own prompt and that turn's tool output) and 11,000 for each later one
(`context_basis: estimated`; the constants are the medians of the stored reported
usage: first turn 69,800 uncached input plus output tokens against 13,700 delivered
tokens, later turns 10,900); with neither, the size is unknown and the session is not
continued (`context_unknown`). Every session that passes is a candidate, most
recently configured first, and the attempt continues the first one whose route,
checkout, role and stable instructions match it; only when none matches is the
newest candidate's mismatch recorded as the reason. Route selection prefers a route
that can continue such a session, never against the owner's rules
([warm session](../routing-and-fallback/index.md)).

The brief of a continued session adds `session_continuation`, saying that earlier
turns are history only and that its tools and channel are new. When the continued
session was configured with other competency modules, `session_continuation`
also carries this node's modules (`competency_modules`) and the path records
`competencies_changed`. A quality failure (refused result, degenerate turn) never
continues a session.

**One holder.** `NATIVE_SESSION_RESUME_CLAIMED` is written in the transaction that
decides the continuation, once per saved session and holder: two attempts never load
the same session, and an attempt that claimed one and failed does not offer it again.

**Replay never acts.** The engine replays the saved history as `session/update`
notifications ahead of its reply. The reader counts and drops them: they do not
reach the event stream, no permission request made during the load reaches the
policy (it is answered cancelled) and no command or tool call is made or re-run.
Recorded command outcomes stay authoritative. The new attempt has a new channel,
broker and relays supplied in the load request; the earlier channel is revoked, so
nothing in the replayed history can act.

**Fallback.** An unsupported capability, a changed route, a changed checkout, a
refused load or an unsuitable session starts a fresh session with the checkpoint.
A refused load (a JSON-RPC error reply) starts the fresh session in the same engine
process; a load that fails any other way (timeout, transport loss) is an ordinary
start failure and the start is not retried on the loaded session.

**Compact handoff.** A session refused only for its size (`context_too_large`) is
never loaded; neither is it a cold start. The new session is fresh on every engine
(Claude, Codex and OpenCode alike, independent of an adapter's own compaction) and
its first capsule is a compact handoff instead of the full capsule. The same applies
when a related session exists but cannot be continued (a changed route, checkout,
role or instructions, or a refused load). `NATIVE_SESSION_PATH` then carries
`seed: compact_handoff` and `handoff_from` (the assignment that held the related
session). The handoff carries the node (goal, scope, dependencies), its
dependencies' report ids and verdicts, the files changed so far and the last eight
receipts (writes with their path and digest, commands with their `tool_call_ref` and a
one-line outcome) of this node's earlier assignments and of `handoff_from`, open
findings (the node's review repair findings and the latest runtime verification
failure), open owner questions, unresolved commands, the owner's write denials and
rule-file protections, and the full capsule's revision and size. The full capsule
stays readable on demand with `read_capsule`, and the owner's constraints still
travel in the brief. Later prompts of the same context carry a short reference; an
observed engine compaction delivers the full capsule as before. A quality failure
or a node without a related session receives the full capsule.

**Measurement.** `NATIVE_SESSION_PATH` records, for each execution attempt, `path`
(`resumed` or `fresh`), `reason` (`resumed`, `no_candidate`, `load_unsupported`,
`route_changed`, `checkout_changed`, `role_changed`, `instructions_changed`,
`load_refused`, `quality_failure`, `session_already_continued`, `context_too_large`,
`context_unknown`, `predecessor_channel_active`, `no_saved_session`,
`startup_retry`), the `kind` and `from_assignment` when resumed, `seed` and
`handoff_from` for a compact handoff, whether the engine
advertised `loadSession`, and the counts of replayed updates and requests
(`replay_executed` is always 0). Each `NATIVE_ATTEMPT_DELIVERY` records the capsule's
bytes with its `kind` (`full`, `compact_handoff` or `reference`), and an attempt's
first delivery repeats its session path (`session_path`: `path`, `reason`, `kind`,
`seed`). The task's time breakdown (`counts.sessionsResumed`,
`sessionsFresh` and `freshReasons`, shown as "N of M sessions resumed") counts the
attempts by path and, for fresh ones, by reason; `counts.sessionsHandoff` counts the
fresh sessions seeded with a compact handoff and `counts.firstCapsules` totals the
count and bytes of worker attempts' first capsules per kind. `counts.capacityReasons` totals the
capacity waits of the runtime's resource admission per recorded reason
(`heavy_command_slot`, `memory_headroom`, ...) as a count and the time spent, so the
heavy-command slot share of "Waiting for capacity" is visible.

A service stop records the checkpoint of each running worker after the workers have
ended and before the store closes (`ASSIGNMENT_CHECKPOINT_RECORDED` with
`reason: service_stop`; bounded to 2 seconds, after which the replacement observes
its copy itself). `OWNER_TASK_PAUSED` and `OWNER_TASK_RESUMED` carry
`initiator`: `owner` (Workspace or the incoming client), `runtime` (a task created
paused) or `service_stop` (a pause recorded with a `service-stop:` or
`owner-upgrade-pause` key). Only an `owner` pause classes an attempt ending as
`owner_paused`; events from before the field was added count as the owner's.

### Service restarts

A service restart is infrastructure, never the model's failure. When recovery
finds a task that was planning, executing or reviewing, interrupted by the
restart or left with an unknown session or effect outcome, and every process it
owned is confirmed gone, the task resumes in the same state on the same rung of
the strategy ladder, without a continuation or a new plan revision
(`NATIVE_RECOVERY_RESUMED` with `restart_resume: true`):

- synchronous writes and calls the gone sessions left without a final receipt are settled once with
  outcome `unknown` (`settled_by: runtime_reverify`, `RUNTIME_UNCERTAINTY_RECORDED`);
- the host first checks all command receipts, including replies with an embedded
  command result. A command that may still run defers the whole reconciliation.
  Recovery keeps command receipts intact and records uncertain effects in pages
  of 32. A full page of commands does not hide a later write.
- each attempt the restart ended without a result is recorded as
  `runtime_restart`, so its node is retried at once, uncounted and not escalated;
  the retry carries those effects (`reverify`) and the fresh attempt is told to
  re-verify them from the files, Git state and receipts before redoing anything.

A task that resumes on the ordinary path records the same: each worker attempt of
the current plan revision whose process is settled while its node still runs and
for which the previous service instance recorded no ending (its start was cut
short, or the instance was killed before it recorded one) ended with that instance
(`runtime_restart`, `restart_reason: previous_service_ended`;
`NATIVE_RECOVERY_RESUMED` carries `lost_attempts`). An ending the previous instance
recorded is kept.

The service also recognises its own stop while it is still running. Engines run in
transient user scopes bound to the service unit (`BindsTo`, `After`), so a systemd
stop or restart of the service (a package upgrade included) terminates the engine
scopes first and signals the service only after they are gone. A worker whose engine
ended on a termination signal (`signal:15`, `exit:143`, SIGINT, SIGHUP or SIGKILL)
checks whether the user manager has queued a stop or restart of the service's own
unit (`systemctl --user list-jobs`) and waits for the service's stop signal (up to
30 seconds when the stop is queued, 3 seconds otherwise). When the stop is observed
the turn ends as the stop ends it (`native_service_stopped`, class
`runtime_restart`) instead of `worker_lost`: the route is not counted as lost
(`lost_routes` counts only non-interruption infrastructure losses), the lineage
budget is not spent, the node is retried at once on its route and the saved engine
session stays the `retry_checkpoint` candidate. A worker start the stop cut short
after it provisioned an attempt is recorded the same way (`ending.phase: start`).
An engine that ended any other way keeps its class.

Once orderly shutdown signals the runtime to stop, it claims no new wait
deliveries. A claim already made belongs to the old session and is not replayed.
Restart retires a claimed command wait as `command_continuation_interrupted`,
not as an unconfirmed answer. An unclaimed command wait also loses its old
delivery session, but is not marked as a claim. Both keep the exact command
reference and use the matching receipt to describe the outcome. A recorded exit
(including nonzero) stays an exit; incomplete or missing evidence does not
establish an exit or what changed.
If the command might still be running, recovery still waits for the existing
command reconciliation. Replacement work can inspect the retained outcome for
the same node and revision; it must verify uncertain effects before repeating
anything. An actual interrupted answer delivery retains its separate
[recovery protection](../recovery-and-replacement/index.md#worker-answer-deliveries-during-restart-recovery).

If a command lost its supervisor and process records, a single matching
`NATIVE_COMMAND_FINISHED` still rules out treating it as never launched.
Recovery preserves any recorded exit code with `complete: false` and
`outcome_not_recorded`. It leaves the receipt open if the finish appears
twice, its request identity conflicts, or several command requests share
the reference. Rechecking the same receipt never launches the command.

A command receipt that is still unsettled, a process that is not confirmed gone,
an open question or wait, an answer being delivered, a legacy start, a
verification or a desktop control keep their own recovery rules. When restarts
find the task at the same plan revision a fourth time without progress
(`boot_recovery` loop key; `LOOP_OBSERVED` from the second), the task pauses
instead (`AUTOMATIC_PAUSED`, `pause_kind: infrastructure`, `LOOP_BROKEN` with
action `infrastructure_pause`) for the runtime's own recheck, without a model
call. `NATIVE_RECOVERY_REQUIRED` is recorded once per restart burst: a restart
that finds the task held for the same reason in the same state, with nothing
recorded for it since, adds no event.

## Terminal resource cleanup

The native driver checks
durable terminal state in their exit paths and invoke task-owned teardown for
COMPLETED, FAILED and CANCELLED.
It does not call the task cancellation transition for successful or failed work.
Unexpected prompt exceptions run the same resource cleanup and propagate the
original failure; the persisted task remains available to fenced recovery.
Ordinary waiting, paused/recoverable or steering prompt returns are not terminal.

Cleanup first revokes channels of exactly its owned coordinator/worker attempts,
including queued and partial opens, then stops their engines. Revoked coordinators
cannot mint new worker channels while provisioning unwinds. Cached worker sessions
are matched to exact attempts, not a replacement's updated assignment row. Cleanup
drops stale coordinator/requester caches and records scope release only on observed
absence. Shutdown runs outside SQLite transactions and the general runtime lock;
a per-task resource lock serializes cleanup with replacement-turn admission.
Explicit-answer continuations adopt their current session before opening an engine;
answers that only wake an already-active worker do not take over that turn.
Old-connection EOF and stale turn generations cannot clean up replacement resources.
Repeated stop on a terminal task retries teardown without changing
its outcome. Unconfirmed cleanup retains reservations/quarantine and a
metadata-only `resource_cleanup` progress diagnostic; it is not successful exit
evidence.

When a submitted report revokes a worker channel, the transport can receive
the exact pending ACP reply within the existing grace period. A failed
assignment stays failed. Without an observed reply, the turn's file-change
observation remains incomplete.

`EngineProcess` retains the launched Linux session/group identity, waits for
active group members as well as its reaped leader, and escalates TERM to KILL
even when the leader exited first. Unreadable identity remains unknown and is not
signalled. The runtime cannot reap grandchildren whose OS parent is elsewhere;
zombies are inactive, and descendants that leave the owned group are outside this
observation. Brokers and terminal-bridge children keep their separate owned
shutdown paths. Partial-launch writer locks release only after confirmed exit.

Unexpected ACP prompt errors include exception class and source basename/line
in the error message as well as its data, since a host may discard data.
Exception messages, credentials and raw logs are excluded. This identifies the
observed failure, not the historical cause of a generic error.

## 4. Disconnect

The service shuts down the runtime and waits for its owned jobs. Evidence left after abrupt process loss is reconciled by the next writable project owner. A lost engine turn is not replayed. An interrupted verification is distinct: when its completed prefix is settled and valid, a replacement retains those receipts and runs the remaining suffix; incomplete or failed prefixes are not treated as passes. See [runtime shutdown](../../../crates/workspace-service/src/native_runtime.rs) and [native recovery](../../../crates/workspace-service/src/native_recovery.rs).

Rendered behavior after a plugin reload remains unverified on the current client.

## 5. Session worker capacity and stale-slot reclamation

A configured per-task worker ceiling applies across engines and connections.
The scheduler leaves dependency-ready nodes over that ceiling pending. Claimed
workers wait for memory headroom and an available slot on the chosen connection. Confirmed worker termination releases a reservation exactly
once; conditional reservation transitions prevent a late ambiguous-state update
from resurrecting a released slot. A slot is reclaimed only with evidence that
the worker is gone: the owning adapter observed its process exit, the durable
process registry reports the identity absent, or (when no process record exists)
the unrecorded reservation is older than one hour and is not currently opening.
An alive or unknown process remains reserved. Reclaims emit a safe
`capacity_reclaimed:<reservation_id>` diagnostic event. The scheduler retries
stale-capacity reclamation while pending work exists, and a queued open reclaims
eligible dead holders before waiting; unavailable evidence does not free a slot.

## 6. Owned-resource reaper

`engine.reaper.sweep(store, engine)` — two bounded, idempotent sweeps,
invoked once per project at first runtime use
(`ProductionOrchestratingRuntime._runtime_for_project`) and after a
disconnect:

- `sweep_capacity`: re-probes every `ambiguous` capacity reservation via
  the caller's `lookup_owned`/`terminate_owned` (process identity —
  pid + start ticks + boot id). Capacity is released only on a freshly
  confirmed absent; an `unknown` probe leaves the reservation exactly as
  ambiguous — never falsely released.
- `sweep_owned_workspaces`: removes only a Cortex-owned isolated snapshot
  workspace whose attempt reached terminal+integrated (or cancelled),
  mirroring `_cleanup_isolated_workspace_if_integrated`'s exact predicate.
  Never touches `project_root`.

Both are bounded (`limit`, default 200 rows) and never touch a process or
path this Cortex process (or a durable prior-process record) did not
itself launch/own.

## 7. Fault injection

> Historical test points from the retired runtime. Their equivalents in Rust have not been verified.

Fault-injection checkpoints `t028_*` (`_fault_injection.checkpoint`, same
env-var-gated `os._exit(137)` mechanism):
`t028_cancel_before_permission_invalidate`, `t028_disconnect_before_cancel`,
`t028_late_event_after_cancel`,
`t028_between_terminate_and_capacity_release`,
`t028_reaper_capacity_probed`/`t028_reaper_capacity_released`,
`t028_reaper_workspace_before_cleanup`,
`t028_cleanup_before_remove_owned_tree`.

## Tests

The former Python suites covered classification (including the rate-limit/auth-loss/provider-restriction non-eligibility assertions), retry policy, reaper capacity/workspace sweeps (confirmed-only release, bounded/idempotent, user-file non-interference), cancellation binding-invalidation forwarding, the transient-failure retry window (the policy itself, coordinator launch and turn retries with their chat lines, and the worker retry delay with its wait card), scans outside the write lock and the project-change lock, and the sandbox scan card and home-directory refusal. Those suites were removed on 2026-11-16 and their coverage was not re-verified in the Rust suites (`cortex-core` scheduler/retry tests and `workspace-service` tests); treat these statements as carried over.

## Known limitations

Live disconnect and kill-signal behavior against real engines remains unverified here. The next owner uses durable recovery evidence for work left by a crashed process.

Recovery dispatch excludes superseded and terminal delegation requests,
including results bound through the exact provisioning attempt. An old
request must never be provisioned under a replacement coordinator channel:
that changes its idempotency identity and creates an orphan worker. Such a
request records `recovery_worker_lost`; the coordinator can issue a fresh
explicit delegation.

## 5. Reload recovery limits

A plugin disconnect is transport state, not task completion or failure. `host_disconnected` preserves the exact identities that exist, runtime package version, available-history status and any open gateway receipts; recovery consults the persisted task state after restart. An action with an open receipt remains unknown and is not automatically repeated. Until reload recovery is qualified for the deployed version, apply plugin updates between active tasks. A host `SIGKILL` without `SIGTERM` still bypasses disconnect recording; a later reader then identifies the interrupted worker from its provably gone owning process instead, which needs a readable `/proc` (an unreadable identity leaves the worker's status unchanged). Native engine actions lack the retained gateway receipt that permits exact outcome reconciliation.

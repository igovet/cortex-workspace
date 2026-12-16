# Runtime completion and lifecycle

## Approved next-build ownership model

This section records the approved target for the next build. The current
implementation remains governed by the runtime ownership described in the
existing sections until the target is implemented and qualified.

The coordinator owns substantive orchestration choices, including strategy,
decomposition, worker allocation, technical recovery, review repair and the
decision to request another model turn. Workers independently complete their
assigned nodes within role, tool and scope boundaries. The reviewer remains
independent. Runtime owns enforcement and facts: permissions, tool admission,
process settlement, resource and write-conflict control, durable receipts,
uncertain-effect recovery, evidence binding, mandatory review and verification,
and safe completion.

The target requires a changed input or an explicit coordinator decision before
repeating work. It retains applicable completed results and limits re-review to
changed files and dependencies, while preserving all project-required checks.
Runtime may refuse an unsafe or unverifiable action, but it does not choose a
replacement strategy on behalf of the coordinator.

[Workspace task actions](../../cortex-workspace/SCREENS.md#task-actions) use the same runtime commands and lifecycle rules whether invoked from a row, a card, the task header or the command palette.

## Execution modes and review risk

See [adaptive orchestration](../orchestration/index.md#adaptive-orchestration) for Direct answers, reopened clarifications and plan depth, and [risk-based review](../orchestration/index.md#risk-based-review) for packet scope and cycle limits. A future Fast review exception remains an open decision. The existing independent-review obligation still applies. Node reviews of accepted nodes can run while sibling nodes execute; see [pipelined node review](../orchestration/index.md#pipelined-node-review). They never replace the final review.

## Worker scheduling

A plan can declare required tools for each worker. The service checks those
names against the execution channel before accepting a new or revised plan
and rechecks them on a role change. A worker with declared requirements keeps
its own node during automatic consolidation. The coordinator can correct
an unavailable tool during planning. Answer plans and read-only nodes cannot
require a writing tool. For a required report that already exists, an immutable
edition's byte count bounds the requested character range. A dependency can
still produce a new report later.

During an authenticated Finish handoff, the last outstanding outcome may
remain deferred while workers resolve conflicts or inspect the staged result.
For a staged checkout the runtime can restore a previously verified order
when the exact same pending outcome was reassigned to one worker. That
worker inspects the resolution read-only. Independent review, current
verification and the service's own Finish checks still apply.

For dependency-ready nodes within one task, the coordinator may provide an
explicit priority from 0 through 1,000,000. Lower values run first. Unhinted
nodes follow hinted nodes and then use the estimated remaining path as the
tie-breaker. A node's estimate is the median of up to 16
retained successful worker measurements in the same project store, matched by
role, work kind and complexity. When a graph has some measurements, an unmeasured
node uses the median of the estimates available for that graph. With no matching
measurements, the runtime uses the original longest-chain order. Equal priorities
keep the retained plan order. Workspace uses the claim order when two workers need
the same connection slot. A temporary store refusal while claiming the next ready
node delays that claim. Workers already running can finish and the owner can still
cancel them. The next claim rechecks the owner and current revision.
Measurements removed by task retention are no longer available.

Before pausing for a parked obstacle, Core checks the same current dependency
graph it uses to claim work. The check includes reviews of completed nodes
and respects pending dependency decisions. An unrelated access problem can
therefore leave an independent review running or ready to start.

The host environment variable `CORTEX_WORKER_LIMIT` can set a positive per-task
worker ceiling. Core applies a configured ceiling at claim and process
reservation. By default, worker concurrency depends on available memory and
connection capacity. Before reserving a connection slot, the first eligible
worker waits for host and cgroup memory headroom. It polls for recovery and
rechecks owner and assignment authority. Host-wide startup slots limit concurrent
engine initialization across local services. Each start refreshes the memory
sample. After pressure, a missing measurement that was available during the
hold interrupts the recovery interval. Workers already running can finish while a launch waits. An
observed quota usage of 95% or higher for the selected worker route reduces that
connection's admission limit to one. The connection limit applies when quota
observations are unavailable.
Existing connection limits are preserved. In Workspace Settings, use the
connection menu's **Maximum sessions…** action to change a stored limit.
Read-only assignments can share a checkout with writers. For overlapping edits,
Workspace checks the exact paths, checkout and current writer. Eligible workers
can edit tracked files in separate assignment worktrees; findings and required
checks apply to the integrated result. A file wait is reconsidered on the next
scheduling pass. In a dirty sprint checkout, the first writer can prepare in
isolation while an independent review holds the common destination. Its changes
apply only after the hold clears. [Workspace integration](../workspaces-and-integration/index.md)

Scheduling leaves model and route authorization in the routing policy. Token
cost is deferred until a comparable price source with a defined unit is available.
Route tiers and quota percentages do not provide a price. Prioritizing different
owner tasks would require a separate policy across tasks.

### Related checks and early checks

Node work and intermediate verification run only the checks related to the files
that changed; the complete required suite runs once, at the end of the task, and
nothing earlier replaces it. A check is related to a changed file when it names the
file or a directory holding it (the paths and scopes the plan declares), when a
`cargo ... -p <crate>` check names the owning crate or a crate that depends on it
through `path` (a Cargo check without `-p` covers every crate), when an
`npm`/`pnpm`/`yarn`/`npx`/`vitest`/`tsc` check runs in the package directory
(`--prefix`, `-C`, `--cwd`, or the checkout root) that holds the file, or when it names
a test file adjacent to the changed source. A check the runtime cannot classify is
always selected. When a changed file is covered by no check, or the changed files are
unknown or outside the checkout, every check is selected. The selection records each
check's reason, and every unselected check is reported as not run
(`unrelated_to_changes`), never as passed. When every changed file is documentation
(`.md` or below `docs/`), no code check is selected: only a check that names a changed
file or its directory runs, and the others are not run (`docs_only`). The final run
is always complete (`final_full_required`).

Only execution workers with write access start the early-check watcher. Reviewers,
explorers and workers on read-only nodes receive no corrective prompts from
checkout changes. On each scan that finds changes, the runtime checks the
assignment's current write scope, including newly granted paths. Only changes
within that scope start, postpone or cancel its checks. An unavailable scope
is recorded as `write_scope_unavailable` and schedules nothing. All observed
changes still count toward index freshness for the checkout. Each assignment
keeps its own results for review, and closing one channel leaves other
channels' checks and test hints intact.
While a writer edits its copy, the runtime also runs cheap checks of the touched
units in a separate confined process: `cargo check -p <crate>` and `npm --prefix <dir>
run typecheck` when the package declares a `typecheck` script. They start after the
in-scope files have been unchanged for 8 seconds. One
early check runs at a time across the service (`CORTEX_EARLY_CHECKS=0` turns them
off), and each launch passes the verification launch admission (memory-pressure wait,
budgeted low-CPU-weight slice). The next normal worker turn receives current failures grouped by unit.
These notes never interrupt an active turn. If the worker finishes first,
the early-check report remains available for review. Memory pressure delays launch
without using the execution deadline. A unit without a known cheap check, an
execution timeout or a cancelled run is reported as not run. Early checks are
never verification evidence. The early-check report (each check passed, failed or not
run with its reason, and which declared checks relate to the changed files) is part of
the packet of the node review, so the reviewer sees it. A cargo early check builds in
a persistent target of its own for that copy below the project's `.tmp/cache`
(`early-target/`), seeded once from the base checkout's idle target under the same rules
as worker copies and bounded by the cache eviction; it never uses the worker's `target`,
so the two never contend for Cargo's lock. Without such a target it builds in a cold
private one.

### Host memory and heavy commands

A kernel OOM kill of a child must not stop the service: both shipped user units set
`OOMPolicy=continue`. Both units also set `ManagedOOMPreference=omit` on
the controller cgroup. For ancestor memory-pressure monitoring, `systemd-oomd`
honors the setting when cgroup ownership and extended attributes allow it.
Supervised commands and unconfined native engine launches use separate transient scopes,
which remain eligible for eviction. In an installed controller unit, a native engine
launch or a heavy or unclassified brokered command cannot fall back into the controller
cgroup. This includes direct host calls and Auto host reroutes. Before releasing a
substantial command, the runtime confirms the supervisor is in a scope outside that
unit. Missing placement is a no-launch refusal; light commands and the standalone
fallback retain their existing memory checks. A runtime-run verification command is confined by Landlock in its own
`pre_exec`, which `systemd-run` cannot wrap, so it gets a budgeted transient *slice*
instead: the runtime asks the user manager for `cortexverify<service pid>x<n>.slice` with
`MemoryMax` (70% of RAM), `MemoryHigh`, no swap and a low CPU weight, and the child moves
itself into the slice's cgroup in `pre_exec` through a `cgroup.procs` descriptor opened
before the fork (a write to an open descriptor is not subject to the child's Landlock
ruleset). Every descendant stays in the slice. The memory granted to all active slices
together is capped at 80% of RAM (a slice never gets less than a 10% floor), so the
control service keeps headroom. When the kernel OOM-kills a process in the slice, the
command settles alone: its receipt says `failure: command_out_of_memory` (incomplete, with
the peak and the budget in stderr), the service keeps its PID, and the runtime treats it
as a host condition (`out_of_memory`: one rerun, then the environment wait) instead of
replanning the work. A userspace memory-pressure killer (`systemd-oomd`) sends SIGKILL
without setting the kernel OOM counter, and its own decision names the cgroup it acted on,
not the member that died. The host therefore offers no supported identity for the killed
process, and the runtime does not read the journal or attribute the signal: a direct child
reaped by SIGKILL without a kernel OOM counter stays a real `command_signalled` outcome,
and a deadline or owner stop keeps its own outcome, even while the host reports memory
pressure; a measured stall or a same-slice event does not say who sent the signal. Only the
kernel's own `memory.events` counter names an out-of-memory stop. The slice is bound to the
service unit, killed with `cgroup.kill`
and stopped when the command ends, and slices of a service that was killed are removed at
the next start. A failed cgroup join prevents exec. Without a budgeted slice, an installed
controller refuses heavy local verification rather than running it unbudgeted. Standalone
and light checks keep their direct fallback, as does shared verification whose actual
work runs in an independently memory-limited container. On Linux the runtime attempts
an `oom_score_adj` of at least 800
and above the service's adjustment where the 1000 ceiling permits, without lowering the
child's existing value. Missing procfs or denied adjustment does not block launch. This
is a preference, not a guarantee of the kernel's victim choice.

On SIGTERM or Ctrl-C the service first kills every budgeted slice (kernel writes only),
then runs the orderly stop under a 20-second bound (the units use `TimeoutStopSec=30s`);
what the bound does not finish is recovered from the store at the next start, so a slow
step can no longer hold the service until SIGKILL. The verification fence closes before
quiesce is acknowledged. A verification sequence checks the fence before recording
each command start and before spawning it. The service keeps observed receipts and
records an interruption for the exact run so recovery can reconcile it. At stop entry
every live runtime stops
admitting drivers, recovery jobs and followers, and the liveness, sprint and supervision
passes end; an activation that finishes opening during the stop starts no recovery. The
stop then runs bounded stages in order: remote tunnel, waiting activations (3 s), the
runtime drains of all projects together (their running drivers record their attempt end
as `native_service_stopped`, class `runtime_restart`; a job still running at the drain
deadline is aborted; the stop-time worker checkpoint keeps its own 2 s), then projection
readers, code language servers, voice and terminals. Each stage writes one line to the
service log, `workspace-service: shutdown stage=<name> outcome=<done|bound_reached>
stage_ms=<n> elapsed_ms=<n>`, plus one `jobs_drained=… jobs_aborted=… checkpoint=…` line
per project, so a slow stop names the stage that held it. The async runtime is then
released within 2 seconds, abandoning blocking threads that never return (a stalled read
or child wait, which previously kept the process alive after a finished stop), and a
watchdog thread exits the process with status 1 at 25 seconds (`outcome=forced_exit`)
should anything block every runtime thread.

Starting a new verification slice waits while the host reports memory pressure.
The verification checks for recovery every 250 ms and starts once admission
allows it. Cancellation or service shutdown can end the wait without starting
the command. Time spent waiting for memory is excluded from verification execution
deadlines, including the shared deadline for a Cargo build and test. The receipt
records a wait as `memory_wait` (`waited_ms` and the last `reason`).

Brokered commands use measured launch admission, not a permit held for the life
of a command. A direct-executable allowlist and read-only Git queries are light; other
executables and shells use the heavier reserve (see the classification below). Each launch reserves 128 MiB of startup memory for up to 250 ms.
Concurrent launches count these reservations against an 80% usage threshold
on the host and finite cgroup limits. A rejected launch releases its reservation. Already running work continues under pressure.

On Linux, command headroom is the smaller known value of kernel `MemAvailable`
(which already includes reclaimable cache) and finite `memory.max` minus current
usage at the destination and its relevant ancestors. The configured scope limit
is considered before creation and actual placement is checked when observable.
A sibling scope does not use the service-only leaf. Missing or malformed data is
unknown, not zero or an explicit unbounded maximum; known observations still
apply. Host and attributable cgroup PSI and the 80% threshold also
affect admission. High counter changes are diagnostics, not triggers; the kernel's
`MemoryHigh` throttling remains in force.

`CORTEX_MEMORY_CRITICAL_MIB` and `CORTEX_MEMORY_HEAVY_MIB` set the light
and heavy floors (defaults 512 and 1536 MiB, range 64–1,048,576 MiB; heavy is
at least critical). Light launches wait at full PSI 10% or some PSI 40%;
heavy/unknown launches at 5% or 20%. After pressure, the next sample with full PSI below 1%, some PSI below 5%
and sufficient headroom allows recovery. A queued command has a 20-minute admission budget
(`COMMAND_ADMISSION_BOUND`). Confirmed memory and aggregate CPU waits pause this budget.
The runtime records wait changes in `NATIVE_RESOURCE_WAITING` and keeps
checking cancellation and authority. A
model's command call keeps its own launch budget (about four minutes, below the
engine's tool-call timeout). A worker's command still queued one minute before that
budget runs out is parked instead of failing: the call answers `state: queued` with the
command's `tool_call_ref` (`NATIVE_COMMAND_QUEUED`, a queued receipt), the command keeps
its place until admission, cancellation or expiry of the remaining budget, and its settled
receipt reaches the worker through `command_wait` or the end-of-turn continuation, as
for any long command. A host request (`outside_command`, or a `command_run` rerouted to
the host) answers pending at the same point, marked `launch_state: queued` while nothing
has launched, and its receipt is delivered the same way. When a coordinator's
host request waits for memory or aggregate CPU capacity near the transport
deadline, the service returns a pending status and keeps the original request. The same live coordinator
attempt receives the result for that request key after admission. The service
checks the channel and ownership before delivery. A parked command that is never
admitted, or is stopped while queued, settles as `command_not_started` with its cause.
An explicit MCP cancellation received before the pending reply stops a parked
command that is still awaiting admission.
An expired launch budget records `command_request_expired_before_start` and an
explicit cancellation records `command_cancelled_before_start`. An admission
timeout receipt explains that nothing ran and how to retry after contention eases.
Waits can display the controlling measurement.

`CORTEX_RESOURCE_NAMESPACE` isolates shared admission for a separate service;
names use letters, digits, `.`, `-`, `_` and at most 64 characters. Invalid
or empty values are ignored. `CORTEX_HEAVY_COMMAND_LIMIT` and
`CORTEX_HEAVY_COMMAND_AUTO_MAX` no longer control brokered payloads. Engines,
sprint capacity, runtime-owned and shared verification retain their separate
protections. Engine launches use the heavy floor and the smaller known headroom
from host `MemAvailable` and the service cgroup hierarchy. The cgroup estimate
considers finite `memory.max` and `memory.high` and credits inactive file cache.
Engine launches resume on the first sufficient recovery sample. The separate
engine handshake limit still applies when configured. Observed memory and CPU waits extend the
start deadline by the time spent waiting. A slow handshake consumes its usual budget.
Runtime-owned verification commands are classified by what they run. `Light`
is a small set of low-footprint programs (`rg`, `grep`, `test`, `stat`, `wc`, hashing
tools and similar) and read-only Git queries (`status`, `diff`, `log`, `rev-parse`,
...). `Heavy` is real build and test work: compilers, `cargo`, `make`, package-manager
scripts (`npm run ...`, `npm test`, `pnpm`, `yarn`, `npx`), test runners, `docker` and
shells whose command string names one of them. Everything else, including `python3`
and `node` scripts, shell scripts and unknown programs, is `Standard`. Environment
wrappers (`env`, `time`, `timeout`, `nice`) are classified by the program they run.
Only `Heavy` work takes a heavy command slot; `Standard` work keeps the heavy memory
floor and the pressure gates but never queues for a slot, and `Light` work only needs
the critical floor. A slot is released as soon as the verification process has ended
(or the command is cancelled), before receipt assembly, the checkout observation and
the store writes.

The automatic slot count is the smaller of the available memory above the heavy floor
in 2 GiB units and the cores in pairs, capped by `CORTEX_HEAVY_COMMAND_AUTO_MAX` (default
six, at most eight), and is evaluated at every admission, so slots already held keep
running when it shrinks. A memory stall closes the budget to one slot (full PSI 1%, or
5% while 20 GiB is available); CPU pressure halves it from 25% and leaves one slot from
60%; a missing measurement leaves one. `CORTEX_HEAVY_COMMAND_LIMIT` fixes the count.
A waiting verification polls every 250 ms and records `NATIVE_RESOURCE_WAITING` with
`heavy_command_slot`, a detail such as "2 of 4 heavy command slots in use" and the
`slots_in_use` and `slots_offered` measurements. The task's time breakdown
(`counts.capacityReasons`) totals the waits and their time per reason, and the Work
details list shows the heavy-command slot waits.
Engine starts have no fixed handshake limit by default. Launch admission checks
aggregate host CPU usage across cores and memory headroom. At or above 80%
CPU usage, new launches wait for a reading below the threshold.
`CORTEX_ENGINE_START_SLOTS` (1 to 4) adds an explicit per-user limit. With
this limit, a session start that finds every slot taken
(`engine_start_slot`) asks again every 25 ms and rechecks its authority every 250 ms, so
it is not overtaken indefinitely by other starts that take a freed slot first. A queued
machine short text (task or sprint title, Git draft or the Auto classifier) can take
the shared host admission turn only after clearing its provider session and request
limits. A title or Git draft first waits for one of the service's two short-text
permits within the same deadline; a third waits in that queue instead of failing at
once, and reaching the deadline there returns `short_text_capacity_timeout`. The
separate Auto classifier takes no title/draft permit. While a text holds the turn
waiting for a slot or memory headroom, new ordinary starts that find the turn taken
queue behind it. The turn is released when admission finishes or the wait ends. A
running start is not preempted, and a text waiting for memory holds no start slot.
The permit, provider and host waits share one deadline of up to 120 seconds per
attempt; it does not restart between them, and the run has a separate budget. See
[short model texts](../../cortex-workspace/local-task-execution.md#short-model-texts).

Verification uses the bounded pressure wait described above. Background Git
fetch retains its separate one-fetch permit, host capacity checks and
per-repository lock.

Commands remain ordered in the serial lane. Eligible authenticated independent
reads can progress while a command waits; replies are reauthorized, and an
intervening serial barrier preserves order. Exact request cancellation and
authority changes can prevent a queued payload from launching. Admission is not
permission, containment or an OS limit. Sampling cannot prevent a workload or
another application from exhausting memory.

Where the user systemd manager supports the resource and lifetime properties,
ordinary engine processes start in separate scopes bound to the service. Their
Codex App Server and helpers inherit that engine scope. Launch arguments keep
literal dollar signs, and each payload retains its prepared environment.

### Recovery handoff, output ownership and waits

The no-stop recovery ladder also covers a worker failure whose next action belongs
to another role. The runtime parks the failed assignment and starts one scoped
handoff-coordinator attempt on a separately authenticated channel. The attempt is
bound to the current task revision and node; it cannot cancel unrelated work or
silently retry the same handoff. Review-created repairs can be retried under
the same rules. When essential writes exceed the failed node's authority, the
handoff records the reason and the required paths for the next planning turn.
If the handoff is unsupported, ends without its
required action, or fails repeatedly, the task returns to ordinary coordinator
recovery (or a durable terminal fallback) with the failure recorded.

Three distinct execution assignments with the same `other_role_work` obstacle
or `tool_unavailable` capability exhaust retries for that work on the same role,
write authority and scope. The count survives replans, amendments and scoped
handoffs. A scoped handoff must change the role, objective or scope before it can
retry an assignment. A retry limit refusal includes the node, role, scope, original blocker and report
reference so the coordinator can schedule feasible remaining work or explain
what input is needed. The ordinary retention checks still preserve completed
independent work across a worker-failure replan.

When `ASSIGNMENT_RETRIED` records a handoff for `other_role_work`, the scheduler
can rebind the previous worker’s ordinary isolated checkout to the replacement
on the same node and revision. The recorded handoff and current node must
retain the checkout’s exact declared scope. After the previous worker exits
and its commands settle, the scheduler verifies the checkpoint before
transferring the copy. Integration still waits for conflicting review holds.

If a publication attempt encounters a declared output owned by a different node, the runtime retains its name, version and kind with the assignment. On handoff it compares those identities to the current plan. A remaining mismatch returns the publication to the coordinator for replanning and retains the prior report.

Draft replacement is guarded separately from publication: the runtime checks
the exact owned, unpublished draft and its marker before opening the replacement
file, and records a refusal before any replacement effect. An uncertain prior
write remains unknown and is not replayed or certified automatically. A queue
hold for that result leaves unrelated independent work runnable; the held task
stays unresolved. Owner close-as-is keeps the reviewed result and its explicit
verification limits, without certifying the uncertain effect or changing the
owner's closure decision.

Typed plan outputs are bound to exactly one execution node before dispatch. A
single-node legacy plan can be read with inferred ownership, while ambiguous or
unknown ownership is refused. Review findings are similarly scope-checked: a
finding normally names existing plan nodes and non-empty paths within their declared scope;
the coordinator receives the findings and the proposed split of cross-cutting
findings across affected branches. After the coordinator authorizes that split,
a file a sibling branch owns is repaired by that branch's fix (each fix lists
only its own files and names the sibling fixes for the rest), and an unassignable
finding remains a coordinator recovery item: on a plan with several branches, a
finding whose file no current branch owns (for example after a replan removed its
branch) returns the review's findings to the coordinator (`review_findings_unowned`)
instead of a fix for every branch. A single-file repair backed by the review
packet’s verified last write from a removed node also goes to the coordinator
when only one branch remains and that branch does not own the file.

An evidence finding names a current execution result and specifies the missing
observation. When the coordinator chooses that evidence request, Cortex puts the execution node back into scheduling with the
original scope, the exact review action and references to its prior result and
the independent review. The previous result closed its channel, so this path
starts a read-only continuation under a fresh attempt, preserving the original
plan node and the task checkout. Independent branches keep their completed
results. The next independent review receives the continuation report.

Worker and task waits are persisted as typed records rather than inferred from a
screen: node, revision, assignment reference, reason, next actor, resume condition
and recheck time. On service restart the runtime reconstructs these records from
durable state. An [external job wait](../tool-discovery-and-read-batch/index.md#waiting-for-an-external-job)
keeps its deadline and persists its next probe even when an unchanged poll adds
no event. A claimed command wait stays distinct from a claimed owner
answer, even when the command outcome is unknown. The runtime keeps the
command reference for [restart reconciliation](../failures-and-cancellation/index.md#service-restarts)
rather than treating it as grounds for an answer-delivery replan. Unknown
effects are never replayed just because a session was reloaded.

> The lifecycle state machine and runtime synthesis are grounded in the Rust sources linked below. Detailed recovery and client behavior without a Rust source or versioned observation remains unverified.


Workspace's owner-only pause control additionally records a durable
`PAUSED` hold outside the model transition route. It saves the previous lifecycle
and pending question/worker-wait identities transactionally with public invalidation. Only
explicit owner Resume restores that state, checking the displayed version and owner
epoch; normal model transitions cannot leave the hold. Turn cancellation alone does
not create or remove it. A question orphaned during startup remains available when the scheduler replaces its worker in the same revision. Pending worker questions and runtime access decisions survive
service restart. The runtime fences the old worker and records a replacement continuation
with the saved decision; it does not revive the engine or transfer access grants.
Resume continues from the saved state: open and ready worker waits and pending
coordinator or worker questions stay answerable, and work that Pause interrupted
resumes through lost-worker retry or coordinator recovery. If Pause interrupts
delivery of a recorded command exit, the affected branch's replacement receives
that outcome in its recovery context. This includes nonzero exits and preserves
the current revision and other completed work. Resume never reruns that command.
It never interrupts,
cancels or replans, and never invents a user message or answer. Only explicit Retry
and an owner message to a waiting, held or reopened task replan at once; a message to
a working task interrupts nothing and reaches the coordinator at its next boundary
(see [steering](../steering-and-questions/index.md)). Stopping an individual worker still
cancels its wait. Cancelled and failed runs are not resumed through Resume.
For an eligible current result in Workspace Conversation, a question leaves
the execution settled. **Request changes…** explicitly starts rework while
the task is still open. To start a fresh planning cycle for closed work, including cancelled
and failed work, the owner uses Workspace's explicit
[Return for rework](../../cortex-workspace/local-task-execution.md#return-for-rework)
action. This preserves history without carrying the previous acceptance into
the new cycle. See [Workspace Stop and Resume](../../cortex-workspace/local-task-execution.md#task-stop-and-resume)
for the recovery actions and coverage.

To close a paused execution whose work finished outside Cortex, use
**Done outside the app…**. The confirmation names the process still waiting for
a confirmed exit. The close binds the displayed version and current execution,
rechecks exit evidence, and durably pauses the sprint queue before ending the
run. It records external completion without a Git commit. Files, past checks
and task history remain available.

The [task phase policy](../../../crates/cortex-core/src/lifecycle/transition/task.rs)
distinguishes ordinary progress from owner controls, saved question returns,
recovery and certification. Resume restores an active phase saved by Pause.
If a command outcome is unknown, Resume enters recovery first. A paused or
terminal phase cannot serve as a saved return point.

Planned work normally follows this path.

`CREATED → PLANNING → PLAN_READY → EXECUTING → REVIEWING → VERIFYING → RECONCILING → COMPLETED`.

Planned work that changed no project file skips REVIEWING:
`EXECUTING → VERIFYING`. The runtime allows that transition only with its own
`REVIEW_NOT_REQUIRED` event for the current plan revision. It records the event
after every node has completed, when the project observed then equals the
`EXECUTION_BASELINE` captured before the task's first planned work (since the
task was created or last reopened) or equals a project state an independent
reviewer approved. A revision that already has a reviewer, or a project that
cannot be observed, is always reviewed.

A failed verification is retained with its command identity, receipt, exit code,
and bounded diagnostic evidence, then returned to the coordinator. File paths in
the output are diagnostic hints; they do not automatically select a branch or
create a repair. The coordinator chooses diagnosis, repair, or another valid
plan, and the runtime enforces changed-input/no-progress rules and the required
review and verification gates (see
[failed verification routed by what failed](../orchestration/index.md#failed-verification-routed-by-what-failed)).

An informational answer before any plan or worker, and the answer composed from
the reports of an [answer plan](../orchestration/index.md#answer-plans), is
delivered and the task stays open: `PLANNING → WAITING_USER` with the blocker
`answer_delivered`, recorded with `ANSWER_SUBMITTED` and `TASK_ANSWERED` in one
transaction (see [answered tasks](../orchestration/index.md#answered-tasks)). The
task is not `ANSWER_READY` or `COMPLETED`: nothing is scheduled and the owner's
next message continues it. The answer cannot certify implementation or tests,
replace an existing plan, or skip required review, and it never schedules a
reviewer. An answer plan skips review, verification and synthesis because its
read-only workers change nothing: when the last node finishes the runtime
records `ANSWER_PLAN_FINISHED` and returns the task to the coordinator
(`EXECUTING → RECOVERING → PLANNING`). `ANSWER_READY → COMPLETED` remains for the
answers that close planned work (after an owner finish choice or steering of
verified work).

An answer released in the user's own words that closes planned work is certified
before it completes the task. The same holds for a final summary the coordinator
submits after a user message returned a verified revision to planning
(`RECONCILING → RECOVERING → PLANNING`); `synthesis_submit` is accepted only
while `RECONCILING`. If review or verification did not pass for that work,
the task ends `FAILED` with blocker `answer_not_certified:<gap>` and an
`ANSWER_NOT_CERTIFIED` event. The answer is still shown to the user.
An exact replay of a coordinator’s final synthesis acknowledges the saved result.
Changing a recorded outcome’s evidence or a disclosed limitation returns
`synthesis_conflict` and preserves the original publication.
Before recording a planned-work answer, the runtime applies the same unresolved
check assessment and disclosure guard as synthesis. An omitted gap or blank
blocker refuses the proposal without changing state. Accepted disclosures are
stored and shown in the answer's "Not verified" section; exact retries preserve
that content. A changed review binding also refuses the proposal while planning
and lets the coordinator propose a scoped plan with fresh verification.

The additive Rust host now serves coordinator reconciliation, synthesis and
certified released answers, verification-command repair, and budgeted
replan/scope/escalation proposals. Its exact supported checks and remaining
evidence boundaries are in [native runtime](../../project/native-runtime.md#context-rollover-and-reconciliation);
the Python-specific check-assessment and runtime-composition details below are
not a claim that every native domain is complete.

## Amending work during execution

A **Send now** steering turn can propose an amendment with `steer_plan` while
work is running. The runtime checks the plan digest and the current graph in
one transaction. The amendment can add nodes, update never-claimed nodes or explicitly cancel them. In a targeted
amendment, omitted steps stay unchanged. Only the full-plan form treats an
omitted unclaimed step as cancelled. Running,
completed and previously claimed nodes retain their assignments and results.
A stale plan, cycle, dangling dependency, graph above the node limit or
write-denied scope refuses the entire amendment. The scheduler continues to
serialize overlapping write scopes. Intake reports current lease contention
and warns when independent writers have overlapping or nested scopes. Plans
can designate test-only and observation nodes as read-only. Their checkout
commands run under read-only access and their scopes bind check inputs without
reserving write access.

An accepted amendment keeps the execution revision, existing outcomes and
verification commands. The normal independent-review and verification gates
apply to the amended work. The `PLAN_AMENDED` event and tool receipt identify
the added, changed and cancelled nodes. The retained `PLAN_ACCEPTED` event
continues to identify the execution revision. See
[live steering](../steering-and-questions/index.md) for owner message delivery.

## Close ready GitHub issues during execution

An owner can ask Cortex to close fixed issues as each one is verified. Each
managed issue has a plan outcome, a distinct repair step and its own bound
verification commands. Cortex checks the repair report, current source, scoped
independent review and retained command receipts for that issue. An outcome with
a missing check can stay pending while Cortex closes other confirmed issues.
The final review and verification of the full tree still run.

The issue must belong to the checkout's single GitHub origin. Cortex can
use a clear owner instruction for the current project's ready issues, including
an exact list of issue numbers. If the instruction is ambiguous, Cortex asks
for one-time approval of the exact issue through the existing permission
route. It reads the issue state from GitHub before attempting closure and
verifies the observed state after the command settles. An interrupted or
ambiguous attempt is reconciled with GitHub before another write can occur.

When an owner update changes an outcome's requirements, a steering amendment
can name the affected outcome and why its earlier evidence expired. Cortex
records the source input and retains the other outcomes' evidence. Affected
work with active dependents returns through ordinary planning.

## Generated Git text in Workspace

Commit and squash use bounded Git diffs and a file list to generate an editable
subject and body. Push uses bounded outgoing commit messages and statistics to
produce an editable summary. The same short model route as naming is used; Git
drafts do not copy task prose. A confirmed Push summary can prefill the PR
description, not its title. Without it, the PR draft uses local Git metadata.
Automatic close and branch-update commit messages omit task titles and branch
names. Owner-entered text is not translated.
This does not change the task title, lifecycle, or owner confirmation for Git
operations.

## Omitted worker checks

Plan submission and verification repair probe check-program availability in the real read-only verification sandbox before recording commands. Workers and coordinators can declare a check early through the availability preflight; this lookup never executes the proposed check and cannot count as passing evidence. It uses verification's final launch preparation and working directory; an incomplete sandbox/launch probe reports `check_preflight_unavailable`, not a missing executable. A wrapper without an inner program is refused as an incomplete command. Missing programs require isolated project-private tools or another executable approach, never sudo or system changes. If neither is possible, the responsible model must ask the owner immediately through its existing question route, not defer that decision to publication. New executable gap declarations with absent programs are refused while the worker channel remains active. Human-only judgements have no command and appear separately as **Check manually**, never as a pass or failure or an owner-acceptance blocker. Policy-prohibited checks stay explicitly not run. A skipped paid qualification outside the runtime verification plan, reported as unrequested with no attempt, can remain an informational note after current work is verified. When automatic acceptance is blocked, **Needs you** links to review actions and explicit closure in the task.

Before reconciliation synthesis, executable worker checks reported as `not_run`
receive one runtime verification attempt per exact check and observed source
revision. Matching final-verification evidence avoids duplicate execution. The
runtime retains technical launch/policy blockers without automatic retry or a
fabricated pass. Fresh successful executions close gaps only with current source,
publication, review and complete-output bindings. Workspace exposes the same
runner for identified owner reruns; see [local task execution](../../cortex-workspace/local-task-execution.md#archive-and-service-owned-work).
Workspace result facts list current skipped worker and runtime checks individually
as `not_run`, with the recorded blocker when available. These rows are not
rerun targets. Displaying them does not change review or acceptance requirements.

## The original goal decides completion

An owner store showed the gap: the coordinator narrowed its plan to
"preparation only, no push", the reviewer approved that stage while writing that it
was not approved for publication, verification ran, and the synthesis that began
"the push to GitHub was not done" completed the task with eleven not-verified items.
Every structural gate passed; none compared the result with the goal.

- **Plan outcomes.** `plan_submit` carries `plan.outcomes`: every required result of
  the original goal and of the owner's later messages, as an id and a statement.
  Each outcome is delivered by a task (`delivers`) or explicitly `deferred` with its
  reason (`plan_outcome_uncovered`, `plan_outcome_unknown`,
  `plan_outcome_deferral_reason_required`, `plan_outcome_deferral_conflict`). A
  deferred outcome stays owed. A deferral may additionally set
  `after_verification: true` when it has a reason and the plan declares
  verification commands. Independent review precedes runtime verification.
  Describe the work a reviewer can inspect before the command runs.
  For a resolved merge, this includes how the resolution preserves the
  relevant changes from each parent. The review packet identifies outcomes
  linked to scheduled checks without including their arguments in that list.
  Reviewers assess the work and leave the runtime checks pending. Only the
  runtime records the results of those checks. For a
  comparison, keep each measurement owed until the corresponding command
  produces evidence. A failed measurement can inform the next implementation
  while the required acceptance check remains pending.
  Reporting the check result in the final answer is
  part of normal completion. A separate phase is for work that still needs to
  happen after verification. A new plan with such a deferral lists the outcome IDs
  its verification commands require in `verification_requires_outcomes`. Tool
  preflights that need no outcomes use an empty list. The plan must also list at
  least one outcome in a task's `delivers`, since its checks verify the current
  phase's work. A violation is refused with `plan_outcome_verification_order`,
  and the reply names the failing `reason` (`after_verification_not_true`,
  `after_verification_not_deferred`, `after_verification_without_verification`,
  `deferred_outcome_required_by_verification` or `no_current_delivery`), the
  plan `field` to change, the `outcome_ids` involved and the correction. A check that needs the
  finished audio belongs in the phase that produces it. Admission rejects a
  required input that is scheduled after the check. Publication can be deferred
  until the local work passes its checks and still requires its usual authorization.
  An exact independent approval can then
  proceed to those checks; only a complete, non-truncated pass bound to that
  approval records `VERIFIED_OUTCOMES_PENDING` and returns planning to the
  coordinator specifically for the deferred outcomes. Their later execution
  still needs its ordinary consent, review and verification. An ordinary
  deferral remains an unmet outcome and the approval returns to planning without
  running verification. For accepted legacy plans without the versioned outcome
  contract, the runtime recognizes only explicit recorded deferrals when at
  least one other outcome was delivered and every remaining outcome was deferred;
  runtime-restored dropped outcomes and incomplete cases do not qualify. A replan,
  a steering amendment (`steer_plan`) or a
  continuation keeps every outcome of the plan in force with the same id and
  statement (`plan_outcome_dropped`). Owner messages and answers can add outcomes.
  Repairs, prerequisites and evidence belong in the tasks and verification for
  the existing outcomes. When one ordinary changes plan replaces another without
  fresh owner input, each new outcome must quote a distinct missed requirement
  verbatim from the goal, an owner message, an answer or a verified text attachment.
  A filename or source reference cannot stand in for the attachment's contents.
  On `plan_outcome_owner_source_required`, keep the accepted ids and move added
  repair work under the ids it serves, retaining all required checks. A corrected
  proposal can be submitted immediately. Investigation transitions, sprint
  planning and declared sprint contracts retain their own rules. A changed statement is refused like a
  dropped outcome, never recorded as a refinement. The coordinator always sees what it
  must carry: the recovery capsule and `task_get_context` list the outcomes of the
  plan in force verbatim (`plan_summary.outcomes`: id, statement and deferral
  reason), and the recovery, goal-not-met and reconciliation prompts point at them.
  An entry of only the id (plus `deferred` when no task delivers it) keeps that
  outcome and the runtime fills its recorded statement; an id-only entry that names
  no outcome of the plan in force is refused (`plan_outcome_statement_required`).
  The `plan_outcome_dropped` reply lists each missing outcome verbatim
  (`missing_outcomes`), so the coordinator corrects the plan in the same turn
  instead of stalling after a recovery or a new owner message. The outcomes never
  depend on a large read: a deferred `task_get_context` or `read_capsule` reply (and
  its `read_batch` item) keeps `state`, `revision` and `plan_outcomes` inline, an
  unchanged repeat read carries them too, and a coordinator prompt that only refers
  to an already delivered capsule repeats them compactly. After three identical
  `plan_outcome_dropped` refusals since the plan in force was accepted or the owner
  last spoke (`PLAN_OUTCOME_REFUSED`), the runtime accepts the plan with those
  outcomes kept itself: a reworded one gets its recorded statement back, a dropped
  one is added as deferred and marked `deferred_by: "runtime"` (shown in
  `plan_summary.outcomes`, kept while later plans still defer it, never taken from a
  plan), and `LOOP_BROKEN` (`kind` `plan_outcome_refusal`, `action`
  `outcomes_kept`) records it, so the task never spins on carrying outcomes. A
  runtime-deferred outcome is owed like any other: a final result that leaves it out
  or not done is refused (`final_outcomes_required`, `completion_goal_not_met`), so
  the task completes only when it is reported done, after the owner's answer to a
  question, or by the owner's close as is.
- **Repair plans carry approved outcomes forward.** A repair or follow-up plan
  does not have to list every earlier outcome in a task's `delivers`. The latest
  independent review of the plan in force, when it approved and reported an outcome
  delivered in its `goal_coverage`, makes that outcome available for carry-forward.
  The coordinator sees the exact pairs in `plan_summary.carry_forward_available` and
  in the `carry_forward_available` field of a `plan_outcome_uncovered` refusal, and
  names each in `plan.carried_outcomes` as `{id, report_ref}`. Acceptance binds every
  entry to the retained records by outcome id: the runtime replaces a stale, foreign
  or missing `report_ref` with the published report of the approving review, bound to
  its digest, because the id is unique among the approved deliveries. The review must
  be the latest completed review of the plan in force with verdict `APPROVE`; an id
  that review did not deliver is refused (`plan_carry_forward_unbound`), so nothing
  is carried on an absent or unpublished review. Outcomes the plan in force itself
  carried stay carryable, bound to their original approving review, until a review
  of the plan in force reports them not delivered or that review's report changes:
  a plan replaced before its own review finished no longer loses them. An
  outcome is carried, delivered by a task or deferred, never two of them
  (`plan_carry_forward_conflict`; a malformed entry is `invalid_plan_carry_forward`).
  The stored plan keeps the runtime's own record of each entry (`report_digest`,
  `review_node`, `plan_revision`). A carried outcome stays part of the goal: the new
  revision still needs its own independent review and the final verification, which
  judge every outcome, so carry-forward only removes the false delivery claims from a
  narrow repair node. A steering amendment keeps or releases carried outcomes (a task
  that starts delivering one releases it) and can never add one. A revision that has
  no completed approving review of its own offers nothing to carry.
- **Plan refusals name the item.** `plan_outcome_uncovered`, `plan_outcome_unknown`,
  `plan_outcome_deferral_conflict` and `plan_outcome_deferral_reason_required` reply
  with the items to fix: `uncovered` (outcomes no task delivers and the plan does not
  defer), `unknown_delivers` (task and id), `delivered_and_deferred`,
  `deferral_reason_missing` and `defined_outcome_ids`.
- **Required verification commands.** Unresolved failed checks and the commands of
  an approved stage that missed the goal (which never ran) are runtime-owned
  obligations of the next plan. The coordinator sees them verbatim beforehand in
  `plan_summary.required_verification` (`argv` and `reason` `failed_check` or
  `goal_not_met`), in the capsule, `task_get_context` (also in the deferred and
  unchanged-read forms and the `read_batch` item) and the recovery, goal-not-met and
  reconciliation prompts. A plan that leaves one out is never refused: the runtime
  appends each missing argv to the stored plan's `verification` (even beyond the
  16 a coordinator may send), records `PLAN_VERIFICATION_KEPT` and answers with
  `verification_kept_by_runtime`, so no refusal, loop or stall can arise from them.
  `verification_submit` keeps its own check (`automatic_required_check_missing`).
- **Owner retires owed checks and outcomes.** A model cannot waive an owed command, the
  owner can. A chat message of the owner (`USER_STEERING`, never a model-authored one)
  since the task was created or reopened that names a path argument of an owed command
  (exact path or its directory prefix, on token boundaries, for example
  `dist/old-gate`) together with a removal, refusal or substitution intent
  directed at that path (`удали`, `не используй`, `remove`, `don't use`, or
  `only the project's tests instead of` followed by the path) retires that
  command: it is not appended to the plan (`PLAN_VERIFICATION_RETIRED_BY_OWNER` with the
  owner event id, argv and matched token, reason `not_appended`), and a plan already
  carrying it loses it before verification runs (the same event with reason
  `unscheduled`, plus `VERIFICATION_REVISED`). The newest owner message that names the
  path decides, so a later message restoring it restores the obligation. A path the
  message does not name, a message without the intent, and peer checks are untouched.
  In `remove old.sh and keep new.sh`, only `old.sh` is a removal target.
  A negation, quoted instruction, question, conditional or ambiguous basename
  leaves the corresponding check in place. Quoting the path itself is allowed.
  The coordinator reads the retired commands in
  `plan_summary.verification_retired_by_owner`. For outcomes, the coordinator files a
  `scope_reduction` on `user_question_request` citing that owner message
  (`source_request`). When the latest instruction for the current plan
  unambiguously removes every proposed outcome, the
  runtime records `OWNER_SCOPE_REDUCTION_CONFIRMED` itself (`confirmed_by:
  owner_steering`, `owner_event`, quoted `owner_text`) and asks nothing, otherwise the
  owner is asked as before. Removing a check alone cannot exclude its outcome.
- **Review against the goal.** The review packet's `goal` holds the original goal
  verbatim (up to 12,000 characters, longer goals marked truncated with the
  capsule as source), the owner's messages and answers (newest 12) and the plan
  outcomes. An APPROVE answers every outcome in `goal_coverage`
  (`review_goal_coverage_required` otherwise). An approval that reports an outcome
  undelivered (`REVIEW_GOAL_NOT_MET`) runs no verification: the task returns to its
  coordinator on the first miss or when independent review finds fewer outstanding
  outcomes than before in this episode. A repeated miss without that reduction,
  or exhaustion of the direct return budget, triggers the strategy ladder. The next plan
  owes that plan's verification commands, which never ran (see "Required
  verification commands" below). The Workspace shows such a review as
  "Stage approved, goal not met" ("Этап одобрен, цель не достигнута"), and the
  verification lane reads "Will not run: changes needed" whenever the latest review
  sends the work back.
- **Workers.** An execution worker reports `objective_status` `complete` or
  `partial` with `remaining`; `partial` is accepted only at a dead end, as a failed
  assignment with its blocker (`objective_partial_blocker_required` otherwise, and
  the same session continues). A recorded partial node is not a success: the
  coordinator plans what remains.
- **Final result.** `synthesis_submit` and `answer_submit` report `outcomes`
  (`id`, `status` `done` or `not_done`, `evidence`). A synthesis with any outcome not
  done, missing or unknown is refused before anything is recorded. For each
  outcome reported done, the coordinator states the observed result and cites
  its retained report, verified check or delivered artifact. The refusal lists
  missing, unknown, duplicate and unfinished outcome IDs and IDs that still need
  evidence. The ids to report are always
  visible beforehand in `task_get_context` and the capsule (`plan_summary.outcomes`).
  From RECONCILING the only ways on are a replan, an owner question, or the
  owner's close as is. A direct answer may leave an outcome not done only after the
  owner answered a question asked after verification or a runtime stop question;
  the runtime then appends its own "Goal not fully met (owner's decision)" section.
  `not_verified` lists only recorded checks and runtime limits that did not pass;
  anything else is refused `not_verified_not_a_check`. `complete_tx` itself refuses
  `completion_goal_not_met` when a stored result omits an outcome or its
  evidence. Final acceptance identifies unfinished nodes, missing reports,
  unavailable review bindings and unresolved mandatory commands in the retained
  coordinator context. For command verification, Cortex rechecks the exact
  recorded receipts of a current pass carrying its owner epoch. The coordinator
  uses the gaps to continue the remaining work or seek an owner decision.
  The coordinator's synthesis reports the outcomes done only on
  the approving reviewer's full goal coverage; otherwise the coordinator reconciles.
- **Older plans.** A plan accepted before plans named outcomes still opens and
  progresses: its review needs no goal coverage, but the coordinator names the
  goal's outcomes itself in its next plan or final result; a final result recorded
  before this change on such a plan completes as before.

This is a runtime gate over model-reported outcomes: it makes an unmet goal
visible and blocks completing past it, but it cannot prove that a model judged an
outcome truthfully. The independent reviewer's `goal_coverage` is the second,
independent judgment.

## Runtime-composed synthesis

The production completion path no longer creates a task's final explanation from
worker summaries. The coordinator submits the synthesis after the runtime has
certified the review, verification and completion evidence. The runtime keeps
the composition helper for compatibility with historical stores and focused
library checks, but it is not an implicit production completion route.

The compatibility composition helper describes the evidence conditions that
were formerly used for a runtime-generated final text. Those conditions remain
useful as a safe preflight, but production completion requires an explicit
coordinator synthesis. All current plan nodes must be completed, independent
review must be APPROVE on the current digest, and the latest final verification
must pass on that digest with exact, unique runtime execution bindings and
complete retained output. Deferred checks
must be closed by the existing evidence rules; open not_run, unverified or failed
checks keep the coordinator path. A no-change review waiver is not eligible.
A plan whose execution nodes are all read-only roles (an investigation) is not
eligible either: its findings are not the change a task may ask for, so the
coordinator keeps the turn, and its capsule `investigation_only` note tells it to
ask the owner the decision the task requires or replan the implementation, and to
submit a final result only when the task asked for findings alone. When such a
result or a direct answer completes with no writing role, writer turn, write
request or native edit, the Automatic finish treats it as a no-op (nothing to
commit) instead of holding the sprint as unrecorded changes.

Pending owner input (including claimed but undelivered input), steering, questions,
consent, access waits, meaningful runtime proposals or ask_user_required prevents
composition. Repair paths and any replan in task history also prevent it. The
stored `review_cycle` counts the initial review as 1: a second review or
REVIEW_CHANGES_REQUESTED is a repair, not the initial review itself. Verification
failure/revision, reopened work and returns to the coordinator are conservative
fallbacks too.

The deterministic result starts with the submitted execution summaries and then
lists changed file paths when there are any. The task record identifies the
summaries as worker submissions. The runtime flattens their whitespace and
escapes Markdown punctuation. The task record and reports retain review prose,
report bodies and internal check records. The changed-files label follows the
selected English or Russian chat language. Summaries retain their submitted language.
Missing/blank summaries, summaries over 1,600 characters in total, or non-whitespace
control/format characters keep coordinator synthesis rather than discarding result
content or caveats. Filenames containing backticks, control/format characters or
Unicode line/paragraph separators also keep coordinator synthesis, so they cannot
escape the inline-code spans. Missing baseline metadata or final text over 48 KiB
falls back rather than truncating.

In the native runtime the changed-file list comes from a per-file content manifest
that the runtime retains with the first `EXECUTION_BASELINE` since the task was
created or last reopened (`attempt_revisions`, attempt `baseline:<task>`, phase
`execution_baseline`; the manifest belongs to that baseline's digest). The files whose
content differs from it at composition time are listed. A project too large for the
manifest (more than 20,000 files), a missing manifest or a baseline whose digest
differs keeps the coordinator. Git-ignored files are not deliverable: a changed or unobserved ignored-files digest neither keeps the coordinator nor adds them to the list, which covers every file Git would track or show. Only execution-stage results are quoted; review
summaries never are. Open owner questions, a repeated review (`review_cycle` other
than 1) and any `REVIEW_NOT_REQUIRED`, `VERIFICATION_REVISED`, `VERIFICATION_FAILED`,
`REVIEW_CHANGES_REQUESTED`, `REVIEW_LATE_FINDINGS`, `REPLAN_REQUEST_ACCEPTED`,
`RETURNED_TO_COORDINATOR` or `TASK_REOPENED` event keep the coordinator too.

A writing turn's change list is complete whenever the engine can no longer write when
it is taken: after the engine's reply (including its reply to a cancel), after an
observed engine exit, and after a turn the runtime itself cancelled (a revoked worker,
a tripped turn guard, owner guidance preemption) whose engine did not answer the
cancel. In that last case the runtime terminates the engine process, waits for its
observed exit and then lists the checkout against the turn baseline
(`changed_paths_source: listing_after_engine_exit`), so the review of that turn
requires its actual changed files rather than the whole checkout. Only a turn that
ended without a reply and without a confirmed engine exit stays `turn_outcome_unknown`.

A reviewer's packet lists its changed files from the same two manifests plus the
writes the task's sessions recorded (including writes under Git-ignored paths), with
`complete: true` whenever both manifests are trustworthy; changed Git-ignored files only
add an `ignored_files` note ("Build outputs and other git-ignored files changed; they are
not deliverable and are not listed."). Without a usable baseline manifest (for example a
baseline an earlier build observed while its ignored listing failed, which retained no
manifest) the packet is `complete: false` and lists the recorded writes and the paths the task's own commands and writing turns changed. That host
limit does not make approval impossible: the reviewer must still read every required listed
changed file completely in its current bytes (and paths outside its read scope still
count as missing), and an approval then records, in the review result and a
`REVIEW_CHANGE_SET_LIMITED` event, an `unverified` runtime check "Changes outside the
recorded writes" ("Changes made by commands outside the recorded writes could not be
listed; inspect the folder."; omitted when every command and writing turn of the task
kept a complete change record), or "Changed files beyond the review list" when more than
the 200 listed files changed (with complete attribution, only required files beyond the
list count). The final result must disclose it under Not verified; the
unlisted part is never recorded as reviewed.

When a retry replaces an assignment, the runtime can still attribute a shared
checkout observation to the original execution node. It matches the channel at
command or turn start to a unique earlier `ASSIGNMENT_CREATED` event for that
task. The node and revision identify the scope, including grants to the original
assignment. Adding sibling nodes preserves that evidence. A later handoff,
change or cancellation in that revision prevents this fallback. Without a
reliable scope the observation remains subject to the
[shared checkout review rules](../orchestration/index.md#review-of-the-tasks-own-changes).

Coordinator synthesis and COMPLETED commit in one transaction,
under the unchanged report-integrity/project-digest completion gates and confirmed
absence of worker sessions. Before attempting composition, the controller waits
up to ten seconds for live workers whose post-result settlement/teardown is
already owned by the adapter. The wait is outside any SQLite transaction, never
terminates an engine, and is interrupted by cancellation or transport loss.
Unknown liveness, enduring live work or deadline expiry retains the normal
fallback; confirmed absence only permits retrying all existing composition,
digest, input, review and verification gates. Engines without an owned-settlement
query do not wait. The live adapter's registry termination bookkeeping
uses the completion transaction's SQLite connection, never a second writer.
Liveness and cancellation are checked again after composition and integrity
checks; a now-live or unknown worker keeps coordinator reconciliation. An engine
without this transaction-safe liveness gate also retains the coordinator path.

A worker that publishes a report but ends its turn without `result_submit` gets
a runtime-recorded result for that report, keyed by the assignment rather than
the attempt. The finished-worker shutdown resolves that key to the attempt the
assignment provisioned and stops and releases its engine as for a submitted
result; a key with no provisioned attempt is never stopped under the key itself.
When completion after coordinator synthesis still finds a worker that is not
confirmed absent, the task stops with `workers_still_live_or_unknown`, a
continuation that waits for the host to settle each such worker (node id, role,
engine and observed liveness are in the runtime explanation, at most five, then
a count). It never includes message or report content.

An interrupted pre-commit attempt rolls back. On the next runtime start, a task
left in RECONCILING after VERIFICATION_PASSED retries these same gates: eligible
work completes through coordinator synthesis, otherwise it remains with the
coordinator. Committed synthesis is reused without another completion
event. Display uses
the existing ACP assistant-message path and retained pipeline, not a new host API:
on completion the stored coordinator synthesis from the coordinator's
`synthesis_submit` text with its "Not verified" list -- is sent as an assistant
message, and the chat ends on it: a completed task gets no closing label
("Завершено"/`Runtime: COMPLETED` were removed on the owner's request, 2026-10-22).
Only a failed, blocked or cancelled task ends with its label and blocker.
Once coordinator synthesis commits, the controller withholds later engine prose
for that turn (streamed deltas and final-only text), including paraphrases, rather
than displaying it alongside the stored synthesis. The commit, not a tool title or
callback ordering, establishes this boundary: synthesis leaves the task in
`RECONCILING` until completion checks finish. A rejected submission does not mute
text; an exact retry does not release it. Already accepted prose/redactor tails
still flush, so this is not semantic deduplication of earlier messages. A new
engine turn resets the display guard; completion and disclosure gates are unchanged.
A direct answer before any plan (and an answer to a follow-up that reopened a
completed or answered task) is accepted only when `answer_submit` carries
`informational: true` and an `informational_reason`. The answer that follows an
answer plan's finished workers needs no such signal. Having no plan and no writes is not that signal: without
it the runtime refuses with `direct_answer_informational_signal_required` and the task
stays in planning, where a request that asks for work is planned.
The `answer_submit`/`synthesis_submit` `text` descriptions and the coordinator's per-turn
language directive ask for plain, simple Markdown for an ordinary user: start with the
answer in one or two short sentences using everyday words and no internal jargon unless
the user used it, keep it brief, use a few short bullets only when helpful, and backticks
for paths or commands -- never one unbroken block; this is model guidance, not a
runtime-enforced format.
Automated tests cover emission and recovery, not rendered Desktop qualification.

Historical runtime-composed records remain readable, but new production completion requires the coordinator's `synthesis_submit`. See the [composition and reconciliation code](../../../crates/cortex-core/src/lifecycle/reconciliation.rs).

Additional states are BLOCKED, FAILED, CANCELLED, WAITING_USER and RECOVERING.
A direct EXECUTING → COMPLETED transition is rejected. Model-facing APIs do not
accept state transitions or task acceptance decisions.

After a terminal runtime decision, the native driver tears down
task-owned engines without changing that decision. Cleanup is outside completion
transactions; reservations still require observed absence. A waiting turn is not
terminal, and an unexpected prompt exception stops owned work without inventing
COMPLETED/FAILED/CANCELLED. See
[terminal cleanup](../failures-and-cancellation/index.md#terminal-resource-cleanup).

An explicit owner force-finish is **not** verified completion. `/cortex-finish`,
the **Finish** option of a runtime stop question an earlier version stored (by number, label, or its
stored or rendered English or Russian text) stops task-owned work and
leaves the task terminal `CANCELLED`, with a `USER_FORCE_FINISHED` event recording
the captured owner source, prior state, current revision, unfinished nodes, and
the fact that review, verification, and synthesis were not certified by this
decision. The runtime never inserts a passing review or verification event for
force-finish. Unlike ordinary coordinator planning, it does not require another
worker or a model acceptance decision; unlike `COMPLETED`, it makes no quality
claim about the deliverable.
The desktop treats this decision as the owner's close as is: the machine
presents a force-finished task with no saved disposition as closed as is and not
verified, so it leaves the Inbox, archives without a question (by Archive or
automatically) and settles its sprint dependency like any closed task. A saved
disposition always wins; nothing is certified.

During startup recovery, an answered close-as-is decision is reusable only when
it is the current task question at the same revision, its answer exactly matches
the offered close-as-is option, and no later steering, reopening, plan change or
answer supersedes it. The runtime applies that decision transactionally before
rechecking the project tree, records the owner resolution as uncertified, and
preserves unknown-process limitations. An explanatory legacy comment or an
ambiguous answer remains unresolved and cannot close the task automatically.

An Automatic sprint can return a completed result to the coordinator when the checkout has changed or an ordinary required check still needs work. The coordinator must publish a fresh result. A pending permission or a dispatched action with an unknown outcome requires separate resolution. An owner can give a paused Automatic sprint permission to finish an eligible result on its current branch. The service binds that decision to the exact version and digest and retains the outcomes of acknowledged checks.

When several Automatic tasks share one project folder, each is judged by its own
write set: another task's changes to other paths do not return it to review or
block its finish (see [workspaces and integration](../workspaces-and-integration/index.md)).

A queue hold of a task whose dispatched actions still have an unknown outcome is decided by that fact for every hold code. While only command receipts are unsettled, the runtime acts next ("Waiting for an unconfirmed command of this task to settle"): it re-settles such receipts by itself once nothing can still run them, and the hold is decided again; a command stays the runtime's to settle however long it takes (no time cap); only an unknown effect of a result the queue would finish (a write, an edit, a call that no continuation re-verified) goes to the owner. The owner's hold says in plain words that the outcome cannot be confirmed and offers only actions the service accepts in that state, always including Close as is; no agent repair, renewed attempts or automatic finish is offered. Confirming Close as is on that hold records each unknown receipt as settled with an unknown outcome (`settled_by: owner_close_as_is`) and an `OWNER_ACKNOWLEDGED_UNKNOWN_EFFECTS` event, never a success; a worker still being stopped refuses it. Closing a task with a run first checks the saved task's close without effect (`product.task` `close` with `preflight: true`) before the run records its resolution. See [sprint run modes](../../cortex-workspace/local-task-execution.md#sprint-run-modes).

### No-stop policy and the strategy ladder

Every task, manual or Automatic, uses the same recovery policy. Work failures
normally become an `AUTOMATIC_CONTINUATION` with recorded evidence and a grounded
recovery decision, enter RECOVERING
(`automatic_continuation_pending`), and resume with a fresh plan
(`AUTOMATIC_RESUMED`) once the host has settled the processes. Infrastructure
interruptions use the same rung and the waits described below. For coordinator consultation limits and what the runtime does
when consultation ends without progress, see
[Technical recovery decisions](#technical-recovery-decisions).
Other exhausted loops can use [the runtime’s own pause](../failures-and-cancellation/index.md#the-runtimes-own-pause)
with a recorded report. A driver that ends starts a follower for any owed continuation with
backoff (0.2 s doubling to 30 s), without the Workspace scheduler tick; the scheduler's safety tick also follows owed
continuations.

Technical work failures are grouped by a stop **fingerprint**: reason, classification, blocking items, failed checks and failed workers. Normalization prevents a new counter, timestamp, path spelling or revision from hiding the same failure.

The coordinator chooses how to address a review cycle limit on its first occurrence. The limit already reflects repeated work. One option is to change the plan on the same routes. Another is to request a senior opinion and assess it against the evidence. Both paths retain independent review and mandatory verification. Each decision counts toward the same six attempts for the failure.

Failure grouping and remedy comparison have different purposes. When checking a proposed remedy for repetition, Cortex preserves version numbers, case, paths, ports and identifiers. It ignores differences in spacing. For older masked fingerprints, it checks the original decision where available and refuses an ambiguous replay if that evidence is missing.

An ordinary first failure returns to planning for repair. Before a repeated work failure automatically changes routes, requests senior advice or reassigns work, the coordinator receives a scoped recovery decision with the retained evidence and available strategies. It chooses the approach and explains the failed assumption or new evidence and what will change. The runtime validates the exact current admission, offered choice, permissions, settled effects and remaining budget, then executes the selected continuation. A changed repair can be chosen again; an identical normalized strategy and guidance cannot obtain another retry. A genuine work decision uses the ordinary planning question route rather than asking the owner to approve internal recovery.

A strategy decision consumes one of the existing six attempts for an unchanged failure. A recorded choice does not establish execution or success. An exhausted review budget returns each new decision to the coordinator while attempts remain. The same decision channel carries outstanding goals when direct continuation is exhausted and matched command receipts when a memory-pressure failure recurs after an exclusive rerun. Infrastructure interruptions and unavailable routes retain their existing handling.

If an unknown command outcome prevents the runtime from applying a choice,
another consultation cannot resolve that outcome. After the cooldown Core
waits for process settlement and outstanding owner or worker input. It then
returns the retained uncertainty to planning once for that stop. This return
counts toward the same recovery budget. The coordinator must reconcile
the recorded effects before proposing work. The original decision and its
refusal stay in history. The runtime neither executes the refused strategy
nor repeats the command.

Available strategy proposals are:

1. `repair`: a fresh plan that repairs the recorded failure on the current routes;
2. `escalate_route`: the workers of the next plan revision run on escalated routes (a stronger tier among the models the owner lists for each node's kind of work, preferably the other engine than the failed attempt). Escalation is never task-wide: later revisions route normally, and outside that revision a worker escalates only when its own node failed its work (not for another role's work that the runtime bound to a coordinator handoff, an owner decision, missing access, or a failure the infrastructure caused, such as a command sandbox that could not be prepared; an `other_role_work` blocker the worker merely claims, or one the runtime derived itself because the turn ended without finishing or checks stayed unresolved (`blocker.derived`: `turn_not_finished`, `checks_unresolved`), is an ordinary failure of the node, takes no coordinator handoff and escalates), after a quality retry of its node in that revision, or for the fix of a second review cycle; a retry after an infrastructure failure (a lost session, a restart) keeps its normal tier (owner 2026-11-21: one escalation had put every later worker of a long task on the senior models);
3. `consult`: the senior consultant is requested (`AUTOMATIC_CONSULTATION_REQUESTED`) and its advice joins the next plan through the ordinary consultation node;
4. `reassign`: the failed work goes to another role or a different decomposition, and the coordinator moves to another qualified model when one exists (`NATIVE_COORDINATOR_ESCALATED`).

5. `targeted_repair` keeps the current revision when every file finding has an eligible owner. A request for missing evidence can accompany a file fix for the same producer. The coordinator explains the changed hypothesis and how to verify the repair. The runtime checks the original bindings again at resume. Unowned findings, independent evidence-only work and typed publication require another route.

Before technical recovery, each failed node and each review dead end or failed reviewer is classified from recorded evidence (`FAILURE_CLASSIFIED`; rules in `classify`, `crates/cortex-core/src/lifecycle/obstacles.rs`):
**access** (an explicit `missing_access` blocker, or a recognized access-related command reporting a missing login, credential or permission, such as HTTP 401/403 or a missing sudo password; ordinary test output is not access evidence; a `missing_access` claim from a worker that ran no failed command, met no refused request and quotes no login or permission error is technical instead, `blocker_missing_access_unattempted`, and the next attempt is told to try the action first) first returns an execution node to its coordinator through the scoped handoff for a changed authorized approach or ordinary replanning. Only a coordinator diagnosis that confirms indispensable owner access records one open `OWNER_ACTION_REQUIRED` `{id, kind: access, service, detail, node, revision}` per task and service and parks that execution node while unrelated nodes keep running; review access failures return to the coordinator through technical recovery for an authorized alternative or a structured owner question when necessary; `OWNER_ACTION_RESOLVED {id}`, or a later environment preflight that shows the login present (recorded as `OWNER_ACTION_RESOLVED` with `by: environment_recheck`), retries the node at once. The owner can dismiss an action even when the service is a registry hostname with no built-in login or probe.
**owner_decision** (an `owner_decision` dead end, or conflicting requirements) records `OWNER_DECISION_REQUIRED` and a durable `OWNER_DECISION_COORDINATOR_REQUIRED` trigger bound to the exact failed assignment, node and revision. It opens no owner question by itself: the node stays parked (dependents wait, unrelated nodes keep running) until the coordinator decides, either by retrying exactly that node with `owner_decision_retry` or by asking the owner with `user_question_request`; if that coordinator turn fails, times out or ends without a decision, the node stays parked and the runtime schedules another coordinator turn. See [owner decision blockers](../steering-and-questions/index.md#owner-decision-blockers). The owner's answer retries that node (a legacy idle plan can still fall back to an `AUTOMATIC_CONTINUATION` with strategy `ask_owner` that uses no rung); a plan is refused with `owner_question_required` until the coordinator asks only for legacy task-level decisions without an `assignment_ref`.
An execution node with an unused scoped handoff can take an authorized alternative before waiting for a network or server failure. A coordinator who confirms the wait puts the original endpoint on its ordinary recheck schedule. An unavailable handoff or a recurrence after that handoff returns for ordinary coordinator recovery. Rate limits go directly to bounded backoff.

A parked **external_outage** (DNS failure, refused or timed-out connection, 5xx or 429 from a named remote host; local hosts stay technical; only the service's built-in endpoints `api.github.com`, `github.com`, `api.openai.com`, `chatgpt.com` and `api.anthropic.com` over HTTPS port 443 qualify, so a destination inferred from failure text or arguments that is not on that list stays technical with an unsupported-recheck diagnostic and is never probed) records `EXTERNAL_WAIT_STARTED` and is rechecked by the runtime without model calls (TCP connect or HEAD) after 1, 2, 5, 10 and then every 30 minutes (`EXTERNAL_WAIT_RECHECKED`, `EXTERNAL_WAIT_ENDED`). Every recheck revalidates the exact host, port and scheme before DNS, refuses the whole answer if any address is private, loopback, link-local, unspecified or otherwise special-use, and connects to the checked address. The HEAD check is a fixed `-q` curl with an empty environment, no proxy, no redirects and no netrc, so the owner's configuration and credentials are never used; a DNS, connect, status, 429 or 5xx failure never marks the wait ready. When only parked access or outage work remains, the task pauses with `pause_kind: obstacle` and resumes the same plan when every obstacle has closed.
Everything else is **technical** and takes the ladder. Real progress is marked with `TASK_PROGRESS` `{kind: plan_accepted | node_completed | check_passed | review_passed | verification_passed, node}`; this is the signal a "no progress" notice is built on. The notifier records the start of the interval when a desktop notification is accepted. Further command starts, finishes and timer checks share that receipt. Review results of `REQUEST_CHANGES`, `INCOMPLETE` or `BLOCK` do not add progress markers, even if the review includes passing checks.

After the turn watchdog exhausts its retries, `native_turn_degenerate` requires a scoped coordinator decision. The runtime excludes an unchanged repair and any escalation that would reuse the same routes. A repeated review dead end also returns to the coordinator. Only a selected `consult` requests a senior consultant, and only a selected `reassign` requests a coordinator switch for this recovery. The runtime still checks route eligibility and process settlement. A coordinator that repeatedly submits no plan, result or question has two strategy decisions before bounded technical diagnosis.

The **loop guard** (`crates/cortex-core/src/lifecycle/loop_guard.rs`) records every sighting as `LOOP_OBSERVED {key, kind, node, count, rungs_used}`. Its count window starts at the owner's newest input that can change the situation (`TASK_REOPENED`, `USER_STEERING`, an owner Resume of an earlier version's cap, or an answer given while that key was the current loop) and never at `AUTOMATIC_RESUMED`, `PLAN_ACCEPTED` or a new plan revision, which every cycle passes through. A resumed continuation does not reset the host's relaunch spacing (counted per fingerprint) or the replan count after which a replan becomes a senior consultation (counted since the owner's last input) either. Once every rung was used for one fingerprint the loop is broken (`LOOP_BROKEN {key, kind, action, limits}`) instead of cycling again:

- a review whose remaining dead ends no strategy reached is put to the owner like any other broken loop (`ask_owner`, below); only the owner's `accept_unverified` answer (close those parts as is) lets a later INCOMPLETE review of the same dead end record them as disclosed `unverified` limits (`REVIEW_LIMIT_DISCLOSED`, `owner_authorized: true`) and continue to verification. A review whose dead ends are only items the owner already decided about is disclosed at once on that decision (`disclose`), without asking again. Before this, every runtime-exhausted review dead end was disclosed and verified without the owner;
- repeated technical failures that still need a decision go back to the same coordinator. The coordinator can choose a grounded recovery or request a bounded senior consultation. The runtime binds the coordinator's wording and option labels to the available actions for that failure. It does not open an owner question for retry, waiting or another internal recovery plan. Fixed option labels for genuine work decisions, access, consent and one-shot permission buttons are always English, whatever the task language; only the question body follows the task's language, and answers matching older Russian labels of questions already open in a store still resolve. When that budget runs out, [technical recovery](#technical-recovery-decisions) routes one final decision about delivery.

Repeated `goal_not_met` stops share one recovery budget even when different
outcomes remain open. When fewer outcomes remain unmet than at any earlier
stop since reopening or owner steering, Cortex tries the ordinary return
first. If that return is unavailable, including when all six ordinary returns
are spent, independent approval can earn **one extra return to planning per
owner input window** for delivery after verification. The latest `VERIFIED_OUTCOMES_PENDING`
in that window must reference a passing verification and its independent
approval. The earlier review must show the outcome as undelivered. Its ID and
statement must match the plan in force at the start of the window, or the first
accepted plan if there was none. The current plan must assign the outcome.
Its reviewer must be the first independent reviewer to approve delivery of
that outcome since its first verified deferral in this window. A regression
followed by another approval earns no additional return for that outcome.

The runtime records all qualifying IDs together in
`RETURNED_TO_COORDINATOR.verified_delivery`. Further approvals, new plans,
new IDs and repeated deferrals cannot renew this allowance. The extra return
counts toward the three returns per plan and leaves the six ordinary autonomous
returns and the shared recovery history intact. The remaining work still needs
review and verification.

The `runtime_recovery_decide` question must carry each action ID the active recovery request offers exactly once. When the IDs match as a set and only their order differs, the runtime accepts the question and stores the options in the offered order (each label and detail moves with its action; `recommended` names an action, not a position), because the order carries no meaning the author can change. Any other mismatch (`technical_recovery_question_actions`) names `question.options[].action`, the problem (`duplicate_action`, `unsupported_action` or `missing_action`), `expected_actions` and `received_actions`. Invalid text, labels, duplicate labels and an unsupported `recommended` have their own codes (`technical_recovery_question_text`, `_option_text`, `_duplicate_labels`, `_recommended`), each naming its field.


Infrastructure, host and owner interruptions take no rung or model escalation.
Starting at the third identical interruption without real progress, the runtime
records `AUTOMATIC_PAUSED {pause_kind: infrastructure}` and `LOOP_BROKEN` with
action `infrastructure_wait`, then resumes on the same approach after 5, 15, 30
and then 60 minutes per recurrence. For an already-running coordinator turn
interrupted with an unknown outcome, the sixth series instead records
a recovery consultation for the same coordinator with the recorded reason. For consultation limits and what follows, see
[Technical recovery decisions](#technical-recovery-decisions).
Verification is still required. The series survives restart and resets on real
progress, not on a newly accepted plan.
Worker retry and service restart policies are unchanged. See
[transient engine failures](../failures-and-cancellation/index.md#transient-engine-failures).

A review that failed only because another actor kept changing the checkout
waits on the runtime's timer and is then run again directly in REVIEWING, without
a coordinator turn or a rung. The continuation prompt carries the rung's
instruction and evidence. The coordinator itself asks the owner only about the
work. A pause an earlier version recorded for the owner (`continuation_cap`,
`owner_blocker`, `outcome_unknown`) is resumed by the runtime itself on an
escalated rung.

What remains: a route, connection, quota or authentication problem waits as `external_blocker` and the runtime resumes it by itself as soon as that route, or another qualified coordinator route, is usable; a session or command whose end the host has not yet confirmed is waited for until the host settles it with process evidence (the runtime's own wait, never an owner hold). Genuine safety refusals are unchanged: Cortex private state, credential and deletion consent in Guarded and Development, the owner's own Pause and Stop, and questions the coordinator asks about the work. One completion refusal is such a work decision: outside Automatic, a final result that replaced a failed mandatory check (`completion_dropped_failed_check`) stays RECONCILING on its verified revision and returns to its coordinator (`ASK_USER_REQUIRED`), which asks the owner whether to accept the replacement.

An effect whose outcome is unknown is never replayed blindly. When the continuation resumes and every owned session is confirmed gone, each write, edit, call or other synchronous effect without a complete receipt is settled with outcome `unknown` (`settled_by: runtime_reverify`) and listed in `RUNTIME_UNCERTAINTY_RECORDED` and in the coordinator's prompt, which re-verifies it from the files, Git state and receipts before redoing it. A command receipt that may still run is waited for until the host settles it (`native_command_outcome_pending`).

An INCOMPLETE review never leads to verification by itself. Its findings, cross-cutting ones included, are fixed first. Missing access or tools go to the coordinator with the outstanding evidence and observed route. Another independent review requires a changed approach that checks the relevant access. The runtime can continue required-file coverage in slices while the remaining count decreases (see [orchestration](../orchestration/index.md)). Only the owner's decision (an answered owner decision about the same parts, or `accept_unverified` on the runtime's loop question) turns them into disclosed unverified limits (`REVIEW_LIMIT_DISCLOSED`, `owner_authorized: true`) that the final result must disclose; only such a review binds verification and completion like an approval. A failed final check returns to planning for three direct repairs per rung of the ladder, then continues on the next rung; a failed required check is never dropped from a repair plan. A verification outcome caused by the verifier's environment is not a failed check: the runtime reruns it and otherwise waits (see **Verifier environment** below). A limit the runtime disclosed when it broke a loop (`LOOP_BROKEN.limits`, since the last reopen) is a gap of the final result, which must list it under Not verified even after a replan. Exhausting the replan budget does not schedule a consultant. The dedicated recovery strategy ladder can still request one after failures. Continuations never waive review or verification and grant no permission.

A task that an Automatic sprint started is bound at start to `AUTOMATIC_POLICY_BOUND`, a trusted host option that commands, plans and model tools cannot set. It adds the Automatic finish rules (attributable file-tool writes, failed checks kept in repair plans); the continuation itself follows the no-stop policy above for every task. See [sprint run modes](../../cortex-workspace/local-task-execution.md#sprint-run-modes).

The service records `planningSprintId` with the planning draft, so native task reads identify it even before the sprint links it as `planningTaskId`. This field is not sprint membership and does not start planning. Existing linked drafts without it continue to use the sprint's link. Workspace uses both signals to keep planners out of public task lists, including on the cached board, and shows planning history and recovery in one sprint Conversation.

A sprint's planning task is bound at Start to the runtime's sprint planning policy (`SPRINT_PLANNING_BOUND`), a trusted host option that commands, plans and model tools cannot set. The runtime refuses a plan with a writing role (`read_only_task_writer_refused`) and every project write of the task; its study plan may name no verification commands. Its coordinator submits the sprint plan with `sprint_plan_submit` at a coordinator turn (PLANNING or RECONCILING, no worker running). A large plan arrives in ordered parts (`SPRINT_PLAN_PART`; a first part discards an unfinished draft; the planning request directs the coordinator to submit large plans this way and refers to the tool's advertised limits); the final part validates the whole assembled plan (`SPRINT_PLAN_SUBMITTED`). The runtime refuses an unchanged plan, and schedules a mandatory independent plan review (`SPRINT_PLAN_REVIEW_SCHEDULED`) within the usual review-cycle budget, moving the task to REVIEWING. Structured findings in a sprint plan review identify a key from the exact submitted plan; findings in a sprint revision review identify a member or new key from the exact submitted changes. These proposal-level findings may have an empty file list; any listed paths must be safe relative paths. Findings record `SPRINT_PLAN_CHANGES_REQUESTED` and return the task to its coordinator under the bounded coordinator returns. A rejecting verdict remains rejecting at the review-cycle limit: its findings stay available for coordinator and delta review, and only approval bound to the newest submitted plan can satisfy sprint-plan verification. If the plan specifies auxiliary commands, their verified receipts are also required for that binding. Repeated findings, the round limit or exhausted returns continue it on the strategy ladder. The continuation after a round-limit stop (`AUTOMATIC_CONTINUATION` with reason `review_cycle_limit`, once resumed), or an owner answer to an earlier version's round-limit stop, gives the next submitted plan a fresh review budget. After approval the runtime verification passes only for the newest, approved plan (`VERIFICATION_PASSED` with `runtime: sprint_plan`); otherwise it records `SPRINT_PLAN_PENDING` and completion stays refused. The task then completes through the ordinary gate. A planning task that ends terminally is classified from recorded runtime evidence as owner stop, an evidenced limit or an unknown cause. The first Retry after a limit starts a replacement task that plans in small parts from the outset; if the replacement meets the same limit, the service recommends Change request and refuses another plain Retry. Unfinished parts are not carried into a replacement task. See [sprint planning limits](../../cortex-workspace/local-task-execution.md#sprint-planning-limits).

The first review rebind provides a bounded inline reread of required files
whose current bytes still lack coverage. The reviewer assesses those bytes and
submits a fresh verdict in the same attempt, with no new review cycle.

A sprint member's completion also waits for its sprint impact verdict. At each coordinator turn the service records the sprint's unstarted drafts (`SPRINT_MEMBER_BOUND`); an owner message delivered to the coordinator (`STEERING_DELIVERED`), an owner rework (`TASK_REOPENED` with origin `owner_rework`) or an owner answer (`USER_ANSWER_RECEIVED`, `WORKER_USER_ANSWER_RECEIVED`) while one of them is left records `SPRINT_IMPACT_CHECK_REQUIRED`. Completion is refused with `sprint_impact_pending` (named once as `SPRINT_IMPACT_PENDING`) and the coordinator's next turn records the verdict with `sprint_revision_submit` (`SPRINT_IMPACT_VERDICT`). Verdict `unchanged` resolves the check (`SPRINT_IMPACT_RESOLVED`); a revision is recorded (`SPRINT_REVISION_SUBMITTED`), reviewed by a fresh independent reviewer (`SPRINT_REVISION_REVIEW_SCHEDULED`, REVIEWING, then back to the PLANNING or RECONCILING state it came from with `SPRINT_REVISION_APPROVED` or `SPRINT_REVISION_CHANGES_REQUESTED`), and resolves the check once applied (`SPRINT_REVISION_APPLIED`) or handed to the owner (`SPRINT_REVISION_AWAITING_OWNER`). A refused apply (`SPRINT_REVISION_APPLY_REFUSED`) leaves the check open. The revision review is excluded from the task's own review binding, its review-not-required waiver and its change-review history. Sprint plan and revision reviews neither wait for active writers nor take a new checkout reservation. A sprint revision review preserves the task's existing reservation after the current revision passes host verification. Ordinary reviews without project changes to certify also do not need a reservation; change reviews, reviews with incomplete change evidence, and host verification still use a stable checkout. See [re-checking the sprint after an owner change](../../cortex-workspace/local-task-execution.md#re-checking-the-sprint-after-an-owner-change).

Only an immutable, attempt-owned report and its structured result close a node.
A reviewer, required whenever the project changed, submits APPROVE, REQUEST_CHANGES, BLOCK or INCOMPLETE. Every worker, a reviewer included, finishes its own assignment: `result_submit` refuses, correctably and before anything is published, a result that leaves something the worker can still do (an uncovered part without a dead-end blocker, an unread changed file the review packet marks required, that is a change of this task ([review of the task's own changes](../orchestration/index.md#review-of-the-tasks-own-changes)), or a required predecessor report of the review's round, a BLOCK without findings, a failure without its blocker), names each outstanding item in `missing`, and the same session continues on the same channel. The first refusal for open checks lists the check names, receipt references and what keeps them open. A worker inspects those receipts and reruns only when authorized and safe. If a rerun risks side effects or requires a decision outside the worker’s scope, the worker can immediately record failure with a concrete blocker and identify any unfinished work. The original checks and their evidence still govern verification. A turn that ends without a result is asked once more in the same session to finish. A reviewer submits INCOMPLETE only for parts blocked by a named dead end (`missing_access`, `owner_decision`, `other_role_work` or `tool_unavailable`). Missing tools and access return to the coordinator. An incomplete review needs an explicit owner decision to close an unreachable part as is ([no-stop policy](#no-stop-policy-and-the-strategy-ladder), [review outcomes](../orchestration/index.md)). A fix and review round continues only on progress: unchanged task files or the same findings again end the round once (`review_no_progress`) as a continuation that changes approach. The runtime asks no stop question of its own; an earlier version's stored stop question still answers and relaunches the coordinator. Changes produce
fix nodes and another review, within the [review cycle budget](#execution-modes-and-review-risk). The review packet presents findings and eligible repair assignments to the coordinator. It may authorize a scoped repair for a displayed current owner through `runtime_recovery_decide`, or choose a repair through a revised plan. The runtime validates the review binding, files, scope, and remaining budget before scheduling; it creates a General writing assignment for an authorized file repair and derives the applicable competencies and inherited route from the files and current owner. A finding that requests only missing execution evidence can be addressed through a read-only assignment. Structured review findings confine fixes to the
named plan tasks when the runtime can verify them. With no findings and multiple
implementers, the runtime first returns to the coordinator to plan the remedy
while its return budget remains ([coordinator return budget](../orchestration/index.md#coordinator-return-budget)); otherwise unconfinable or absent findings give
every original plan task a fix
(see [targeted review fixes](../orchestration/index.md#targeted-review-fixes)). Verification is a
runtime command observation, independent of model review. Nonzero exit, incomplete
output or project drift prevents a passing verification event. Ordinary host checks
retain the observed exit against the active review. Their checkout observations
cannot establish what the command read, even when both observations agree.
[Offline container checks](../../project/shared-verification.md) can retain an
exact source digest because Cargo reads directly from a read-only snapshot of
the complete observed checkout, including dependencies outside the review scope. A failed verification
records, per failed command, a bounded excerpt of what failed (`diagnostics`: failing
steps, panics with their next lines, assertion values, compiler errors and test
failures; at most 40 lines and 4,000 characters each), and the coordinator's and
workers' capsule carries it as `verification_failure` until a later verification
passes. The full verifier output stays the runtime's own record, which no worker
channel can read; before this, each failed verification cost a plan revision that only
rediscovered the failing test (owner store 2026-11-22). After a command exits, its
output streams may take up to 30 seconds to reach their end before the output counts as
unavailable (one second had turned a passing command under host load into an unknown
outcome, 2026-11-21). A dropped failed
verification command remains an obligation across later repairs; an unrelated
worker answer cannot acknowledge it. If a planned-work answer reaches
`ANSWER_READY` without satisfying this gate, `close_answer` ends it `FAILED`
with `answer_not_certified:completion_dropped_failed_check`, not a crash loop or
verified completion.

**Verifier environment.** A verification command whose outcome comes from the
verifier's environment rather than the reviewed work
(`verifier_environment`, `crates/cortex-core/src/lifecycle/completion.rs`) is
not a failed check. That covers a run that never completed (its output did not
reach its end, its launch or sandbox failed, or something outside killed it before
the verifier's own 20-minute deadline), exit 126 or 127 (the program could not be
executed or was not found), a full disk or exceeded quota, a TypeScript emit
failure with a write-permission diagnostic, and a refused loopback connection
when a worker passed the identical command on the same checkout. Direct generated
output to the verifier's invocation scratch (`TMPDIR`) for arbitrary commands.
A complete TypeScript emit denial confined to `dist` for exactly `npm run build`
or `npm --prefix DIR run build` triggers one retry of the same argv with a private
source copy and writable `dist`. The current checkout must match the complete
preflight source witness. The independent Landlock rules keep the live checkout
and copied source read-only. Installed `node_modules` contents are ambient
inputs under the usual host profile. If the private copy or cleanup cannot be
confirmed, the outcome stays unverified and the coordinator reviews the stop.
The receipt retains the original live outcome and a bounded diagnostic for
an observed emit denial. An unexplained nonzero exit goes to repair even when a worker previously passed. The runtime reruns the
identical command once itself, with no model call (`VERIFICATION_RERUN {revision,
argv, reason}`), and the rerun's outcome counts. If the rerun fails the same
environmental way, the task stays VERIFYING as the runtime's own wait
(`VERIFICATION_ENVIRONMENT_WAIT {revision, argv, reason, receipts, attempt,
retry_after_s}`): no replan, no ladder rung, no model call, nothing recorded as
passed. Transient environmental failures use timed rechecks. When two complete
receipts show the same TypeScript output permission error for the same command,
reviewed inputs and checkout, the runtime can ask for a different verification
approach immediately. A supported npm build can retry in a private copy with a
writable output directory. A genuine failed test already observed in that run
returns to repair with the environmental diagnostic and all outstanding checks.
For transient failures the runtime runs the verification again after 1, 2, 5 and 10 minutes
(`LOOP_OBSERVED` with kind `verifier_environment` from the second wait); both
receipts of each attempt stay in the retained output as diagnostics. If the
10-minute recheck still fails the same environmental way, the runtime asks the
task's coordinator to decide how to recover. The exact incomplete verification
commands are retained. The owner sees a question in the task's language if the
coordinator explicitly requests one. For review and verification stops, the
coordinator receives the retained failure, findings, and report references for
the current revision. The published question uses the coordinator's wording
and carries the actions that remain available for that stop.
When no current branch owns a defect’s files and the reviewer lacks a
verified historical repair reference,
the `review_findings_scope` refusal tells the reviewer to keep the defect as a finding with
`cross_cutting: true`; the runtime then retains the complete finding and, on a plan
with several branches, returns the findings to the coordinator to replan
(`review_findings_unowned`) instead of fixing every branch; the same applies after
the bounded correction window. The runtime keeps a bounded copy of the repair findings (node, files,
fix) of a scope-refused review submission with the refusal record. When the accepted
resubmission of the same attempt no longer covers one of those files by any finding,
the runtime carries the dropped finding forward as a `cross_cutting` finding and
records a `Review finding carried forward` runtime limit on the result, so a defect
never survives only in the review summary. Retry now or later lets the
coordinator resubmit the same verification, whose rechecks start again; another
approach lets it change the verification procedure with `verification_submit`
(for example a check that needs a loopback service the verifier sandbox cannot
reach); accepting records the command as an `unverified` limit (`LOOP_BROKEN`
action `accept_unverified`) that the final result lists under Not verified and
that no longer holds completion, never a pass. When the owner accepted every
verification command of the plan, the coordinator submits an empty procedure: the
plan keeps no command, nothing runs, no `VERIFICATION_PASSED` is recorded
(`VERIFICATION_REVISED` names them in `accepted_unverified`), and the task
completes on the approving review's unchanged binding with every accepted command
under Not verified, an explicit owner decision like Close as is. With any other
command left an empty procedure is refused (`verification_required`). The same
question is asked again only after the chosen answer was tried and its rechecks failed the same way; it
names its attempt number. Exceeding the verifier's own deadline
(`command_timeout`), output past the retained limit, a signal, an owner stop and a
nonzero exits with complete check results stay failures. A fatal configuration
open refusal with a complete diagnostic enters the environment rerun and wait
flow, keeps the check unresolved and retains a redacted diagnostic. A
wall-clock limit (exit 124 or 137, the verifier's deadline, a `test-fast` stage at
its limit) or a test that failed only on a timing deadline is rerun once by itself
first. Only a repeat failure is recorded. A recorded product failure is
presented to the coordinator with its retained evidence; matching output paths
do not trigger automatic branch repair. The coordinator chooses the diagnostic
or repair plan, subject to runtime scope and no-progress checks (see
[failed verification routed by what failed](../orchestration/index.md#failed-verification-routed-by-what-failed)). A plan's launcher prefix
(`timeout 900 cargo ...`, `env -C dir node ...`) is checked at plan acceptance on
the same search path for both the launcher and the program it runs, so a program
the verifier would not find is reported then (`verification_executable_unavailable`).

A verification run that started and never finished (a restart mid-run) is
settled with outcome `unknown` (`settled_by: runtime_reverify`, recorded as
`VERIFICATION_RERUN` with reason `outcome_unknown`) and verification runs again;
it no longer refuses every later verification of the revision. A run during which
the reviewed bytes changed is settled the same way and binds a fresh review,
whether or not its exit was observed. Every `VERIFICATION_FAILED` carries a
`failure_key` (each failing command's argv, exit code and a digest of its
normalized output tail), equal for the same failure on any run, which the strategy
ladder uses to recognize a repeated failure; it also carries `failure_scenarios`, the
failing test or stable marker per command, and the second failure of one scenario owes a
read-only diagnosis before another fix (see
[repeated failing scenario](../orchestration/index.md#repeated-failing-scenario-diagnosis-before-the-next-fix)).
After a [failure returned for diagnosis](../orchestration/index.md#failed-verification-routed-by-what-failed),
`verification_submit` refuses even the first unchanged resubmission with
`verification_unchanged`. A new plan or review alone cannot establish changed
inputs. The runtime's bounded exclusive rerun takes place before this handoff.

**No-progress guard for a repeating failure.** After each `VERIFICATION_FAILED` the runtime compares the
failure with the earlier failed verifications since the owner's last input (a reopen,
steering, a renewed automatic budget or an answer to a question). It never uses the
`failure_key`, which changes with every plan. The guard fires when (`same_state`) an
earlier failure had the same failing commands and failure scenarios and the same
observed checkout digest, which stops ordinary replanning at the second failure, or when
(`cycle_cap`) five consecutive failures share the same commands and scenarios whatever
the digest did (a snapshot the runtime could not take, or only the task's own probe
files changing), or (`set_cycle`) six consecutive failures drew on only two or three
failure signatures that each repeat (two failing checks alternating, A,B,A,B,A,B).
The guard compares exact argument lists, preserving argument boundaries,
whitespace and empty arguments. A check without arguments has a separate
identity based on its name. Two commands can look identical in the pause
message and still count as different checks.
An answer resets the window only when it can change something: an answer to the
guard's own question (except "Try once more"), free text (the owner's own words), or a
typed retry choice. Picking one of the offered options of an ordinary question does not.
A failure that requires diagnosis gets that cycle first. The guard remains
armed for the next failure. When it fires, the runtime records
`VERIFICATION_NO_PROGRESS` with the rule, commands, digests and cycle count.
The `verification_no_progress` stop requests one change of strategy through a
coordinator consultation.
It can propose reassignment, a senior consultation or an available route
escalation. The decision must identify a changed approach and passes through
the authenticated recovery channel before planning resumes.

If the same loop recurs after that decision, or consultation attempts run out,
the runtime pauses with a report. It creates no question asking the owner to
choose a retry. Planning can still request an indispensable work decision.
An owner message with new information starts a new comparison window.

**Pending input at completion.** Owner messages and clarifications that the former
runtime stored as `task_events` rows are listed in every coordinator's
retained-state capsule but were never marked consumed, so one could hold
completion with `completion_pending_input` indefinitely (owner store: a message from
2026-10-05 held a task through three passed verifications). Such a row that a later
coordinator turn carried (a plan accepted, a coordinator continuation, a synthesis
or a replan after it) is marked consumed (`runtime:recovery_capsule`) at
completion. When input still holds completion (an open question or wait, an owner
message not yet applied or delivered, or a former runtime's message no coordinator
has carried yet), the runtime records `COMPLETION_INPUT_PENDING {items}` naming
each item and returns to the coordinator, whose next turn delivers it, instead of
stopping into the strategy ladder.

Every not_run or unverified worker check carries its blocker; result_submit rejects
one without it. A passed claim the runtime could not verify is recorded unverified
with the runtime's blocker and `evidence_gap` (see
[check evidence](../orchestration/index.md#check-evidence)), so it is a gap here too. A
failed check fails its node unless an exact later rerun of the same command in
the same attempt closed it (exact argv/cwd may cross between `command_run` and
`outside_command`; same-operation profiles must still match); the failure stays in the result as history with
`closed_by` (see
[check history](../orchestration/index.md#check-history-and-current-outcome)). An eligible own-probe syntax, regex or statically proven literal-expectation error can instead be retracted; project test/lint/build and runtime-verification failures cannot. A literal-expectation correction changes only one expected literal in a bounded self-contained data probe, with no product calls or imports. The failure remains as history with `retracted_by`, the check is `retracted` rather than passed, and it does not fail the node. Synthesis is refused while a retained not_run or unverified check
of the current plan revision is neither closed under the
[exact-command or command-less compatibility rules](../orchestration/index.md#check-history-and-current-outcome)
nor listed in synthesis not_verified with its blocker. A worker command receipt
closes a declared-command gap only with identical argv, the task working tree as
its effective cwd, and a read-only, task-mode writer, or Guarded (`restricted`) profile; a
`development`-profile receipt cannot close it once the task is Guarded.
Runtime final verification
can close a declared-command gap only with identical argv, complete exit-0
execution and untruncated runtime-owned evidence bound to both the gap author's
runtime-observed publication or review digest and the current reviewed project
digest, regardless of execution order. Its durable `closed_by` is rederived during recovery and
synthesis; it never upgrades the worker's original disclosure to a claimed pass.
The runtime renders that list into the synthesis as "Not verified" (its heading and
"blocker" label follow the task's turn language, e.g. "Не проверено"/"причина" for
Russian; item, its optional description and blocker stay the coordinator's own text).
Each `not_verified` item carries its `item` (for a retained worker check, the exact
check name, kept unchanged by language because gap matching depends on this exact
spelling), an optional `description`, and a `blocker`; the advertised schema asks the
coordinator to write `blocker`, and `description` whenever `item` is such an exact
check name, in the task's selected chat language. When `description` is nonblank the
rendered line shows only that description, without appending the raw check name
(e.g. "Проверка в приложении — причина: Владелец не разрешил платную проверку.").
The unchanged `item` remains in structured evidence for gap matching, not in the
displayed line. Otherwise the line renders `item` directly, unchanged, which is how an older
coordinator call without `description` still renders exactly as before. Each blocker
must name the concrete condition that prevented the check; "not run", "out of scope"
or "not requested" alone is insufficient. A documented policy requiring an
explicit owner request can be a concrete blocker when the missing request is
named (for example, "paid live check not requested by the owner", or its
equivalent written in the task's selected chat language). An Automatic sprint takes
a not-run check outside the verification plan whose blocker starts with that phrase
(or the Russian "платная живая проверка не запрошена владельцем"), optionally
followed by more detail, as an informational note rather than an owner hold.
An explicit live or listening requirement in the admitted goal or current plan
keeps its skipped check open, including a manual requirement with no command.
An older report's offline-only disclosure can also be informational when
both the admitted goal and current plan require offline testing and documenting
a live procedure, and no later owner instruction needs reconciliation.

Workspace result facts expose current skipped checks individually in `result.checks`
with outcome `not_run` and the recorded reason in `detail`; technical or policy
rows also provide `technicalReason` where applicable. Accept and Finish show
these as **Not run**, not as passing evidence. Displaying an unrequested paid
qualification does not add it to the verification plan or change acceptance rules.
The result keeps the reason for an informational skip and marks the row
`blocking: false`, so a separate acceptance hold does not ask to waive it.
A limitation the runtime itself disclosed (`source: "runtime"`: unread files, an
earlier failed check, an owner-accepted gap) is never read as a policy restriction
from the words of its explanation; it is a manual note that an Automatic sprint
accepts with the result, never as passed (owner store 2026-11-22: "after repeated
coverage refusals" matched a policy word and held the sprint for the owner). An
INCOMPLETE review whose unreachable parts were disclosed as limits
(`review_limit_disclosed`) counts as the approving review for acceptance, as it did
for the runtime's own verification; its limits stay notes. Without that disclosure an
INCOMPLETE review is not approved. The runtime discloses such parts only on the
owner's decision (`review_limit_owner_authorized`); completion refuses an INCOMPLETE
review disclosed without it.

For coordinator-submitted synthesis and direct answers, structured `not_verified`
is the sole source of the runtime's disclosure section. Items with the same blocker
render as one line (`check one; check two — Blocker: …`); the structured list keeps
every item (one device limit was listed about ten times in one answer, 2026-10-22). When that list is nonempty,
the runtime refuses an authored disclosure heading
in `text` with `synthesis_disclosure_in_text`, before storing or delivering the
answer. The caller must move gap disclosures into the structured list and keep
unrelated context elsewhere in the text; the runtime does not silently delete a
section that might contain unique information. Corrected submissions can retry
without a failed proposal changing state or claiming an answer delivery key.

The heading guard recognizes canonical and common alternate English/Russian
labels, including "What was not verified", "Unverified checks" and "Что не
проверено", regardless of the selected language. ATX and setext headings,
emphasis, trailing colons/closing hashes and case variations are recognized;
fenced/indented code and quoted examples are left alone. This is a bounded
structural guard, not a claim to detect arbitrary semantic repetition in prose.
All structured items, exact gap names and blockers remain intact and are rendered
once. Runtime-composed synthesis is separate and only runs after all verification
gaps are closed. Existing saved history is not rewritten.

The final gate checks the current plan, completed nodes, the final approving review
(or the revision's `REVIEW_NOT_REQUIRED` record), a latest verification event
that passed (a later failure supersedes an earlier pass) with its exact
verification revision matching that review's or record's project digest, report content digests, synthesis and absence of live worker
sessions. A report removed or changed after publication, or a project changed during
synthesis, blocks completion. Chat text is never parsed as an acceptance signal.

The project observation behind those digests never follows a link and never fails
because of what the project contains. A symlink is recorded by its target string (a
symlinked directory is one entry; nothing behind it is read). A submodule or nested
repository is recorded with the commit its checkout is at (`uninitialised` when it is not
checked out). Every regular file of the deliverable content (tracked and untracked
non-ignored files, nested checkouts included) is hashed in full by streaming, together
with its mode, so restoring an mtime cannot hide an edit. Generous safety bounds (4 GiB per
file, 8 GiB in total, five minutes) apply; a file past a bound is recorded by size, mtime
and mode with a marker, sets `metadata_only`, `cap_reached` and `incomplete`, and denies
the waiver. A fifo, socket or device cannot be hashed and does the same. Only genuinely
unreadable content (permission denied, a file that changes while it is read, an unlisted
or private path) refuses, with an explicit `project_unobservable_*` reason, never a silent
pass. Git-ignored files are not part of the delivered result: they are covered by a second,
metadata-only digest (type, mode, size, mtime, link target; no content), including the ignored
files of nested checkouts. The waivers require that digest to equal the baseline's, so an
unchanged `target/` or `node_modules/` still gets the waiver, while a changed, added or
removed ignored file, or an ignored set that could not be observed, denies it and the review
runs. The ignored digest is computed over Git's sorted listing without a name limit (the
metadata pass is bounded by the same five minutes). An ignored entry that vanishes after the
listing is recorded by name as missing. If an ignored entry's metadata cannot be read, the
ignored digest is unobserved. An unobserved ignored digest only denies the waivers: it never makes the
deliverable observation `incomplete` or its per-file manifest unusable. An equal
ignored digest compares only those metadata fields; it does not prove that the
ignored file contents are equal. Each Git listing the
observation uses (paths, index, ignored directories, ignored files) keeps up to 256 MiB and
two minutes, and a listing past the byte bound is never cut short into a smaller project:
the ignored-files listing then leaves the ignored digest unobserved, and any other listing
refuses with `project_unobservable_too_many_paths` (a nested checkout's is recorded as
unobserved and sets `incomplete`). A project folder in no Git repository is walked
instead, and more than 300,000 entries refuses the same way. An explicit
`Set up Git` answer on a path-limit question authorizes one runtime-owned action
before the recheck:
the service runs `git init` in the verified folder when it is in no repository, appends
anchored rules for generated folders (`node_modules`, `target`, `.venv`, `venv`,
`__pycache__`, `.tox`, `.pytest_cache`, `.mypy_cache`, `.gradle`, `.next`, `.nuxt`,
`.cache`, and `build` or `dist` holding at least 1,000 entries) to the repository's
`info/exclude` (no tracked file changes, so no `.gitignore` is written), and observes
the folder again. Heavy folders are decided by rule too, never by another question:
a directory the project's `.gitignore` already matches needs no rule (Git decides; it
is also not counted toward its parent's size), and any other directory that holds no
tracked file, no nested checkout and at least 20,000 entries over all levels
(`HEAVY_FOLDER`) is ignored the same way, as the smallest such directory (a parent only
when its remaining content is that large; the project folder itself never). The action records `PROJECT_GIT_SETUP` once per stop (`stop_event`,
`initialized`, `ignored`, `heavy`, `gitignored`, or `reason` when it failed), so a repeated request changes
nothing and a failed setup continues to the re-check, which asks again with a fresh
count. A folder inside another repository gets no rules (`skipped`). The observation also covers the dirty state of
every submodule and nested repository (tracked changes, untracked files; recursively to four
levels) and empty directories, which Git does not track. A nested checkout that cannot be
observed sets `incomplete`. The `EXECUTION_BASELINE` receipt records `metadata_only`,
`cap_reached` and `incomplete`; a metadata-only or incomplete observation never supports
either `REVIEW_NOT_REQUIRED` waiver. It also records the observed project checkout's
resolved Git commit as `head`, whether attached or detached. `head` is null for an
unborn branch or a plain folder; a nested checkout's commit does not replace it.

The host defers the initial inventory when all execution nodes in the current revision
have read-only authority. The baseline records `kind: deferred_read_only` and
`incomplete: true` without a revision digest. An authenticated read-only worker can
read its inputs and publish a report. A newly added writing assignment waits for an
observed baseline before dispatch. Approved outside commands and explicitly uncontained MCP servers also require an
observation before launch because they run with the owner's host permissions. The deferred receipt
remains in history and cannot establish a no-change waiver. If the bounded path
limit stops the driver, a coordinator retry reobserves the bound checkout.
If recovery pauses, Resume restores the same execution, review, verification
or reconciliation phase and rechecks the observation through its ordinary
driver, including when it stopped at plan readiness or answer readiness. The
runtime checks process exits and settles uncertain effects before continuing.
Another path-limit refusal records a fresh stop for that phase. Git setup still
requires the owner's authorization.

### Technical recovery decisions

The same task's coordinator reviews the retained context at a technical recovery
boundary. Its authenticated channel can record one decision for the exact
admission. Cortex follows a supported recovery action through the ordinary
planning or runtime verification path. The coordinator can assign the remaining
work through the next plan. This applies to the first work failure. A failed
work attempt or review round does not change model routing. If independent
workers are still active, the runtime records the stop against the current
owner and plan and waits for their results and process settlement. It resolves
uncertain effects before retrying and preserves completed results and
outstanding checks. A resource interruption with settled effects can resume the
same phase when its original route becomes available.

Coordinator no-progress, interrupted-turn and missing-plan recovery offers a
grounded retry through that channel. It cannot ask the owner to authorize retry,
waiting or another plan for the original request. A different authenticated
diagnosis is a new planning input, without supplying completion credit or removing
any outcome, review or failed check. Existing unanswered runtime-loop questions
about these failures, including coordinator-authored cards, are retired only
when they match the current revision and exact continuation. Their evidence goes
back to recovery; ordinary work questions and answered decisions are preserved.
If a route is unavailable, the turn is interrupted, no valid decision arrives
or the proposed approach repeats, Cortex schedules another consultation with
delays of one, two and four minutes. The fourth unsuccessful consultation,
or exhaustion of the allowed recovery strategies, ends the retry loop.
On ordinary exhaustion, Cortex records `LOOP_BROKEN` and stages a delivery
decision. It also stages one if planning resumed at the consultation step and
at least one coordinator continuation ended without an accepted plan or other
recorded progress. A pending planning wait or an intervening owner or runtime
continuation prevents that dead-end decision. The task enters `WAITING_USER`
while the authenticated coordinator prepares the decision; this does not mean
the owner has been shown a question.

- Once per owner input window, the coordinator can cite an exact retained
  reference, explain what changed and propose a different available approach.
  A repeated proposal is refused. The accepted approach returns to ordinary
  planning through the existing continuation. It preserves completed work,
  all outstanding checks and independent review. An unchanged verification
  failure that already tripped the no-progress guard cannot take this route.
- Otherwise the coordinator asks for a concrete missing input, access boundary
  or clarification of the required result. The choices concern the work.
  Neither an option nor a free-text answer authorizes a privileged action.
- If the coordinator cannot respond, four bounded authoring attempts include
  delays of one, two and four minutes. Restart cannot replenish this allowance.
  Cortex then lists the unfinished outcomes and opens a free-text request
  under its own name (`RUNTIME_DELIVERY_INPUT_REQUESTED`). Both forms of
  answer return to planning and record a coordinator relaunch; neither grants
  consent, waives checks or authorizes a retry.
- Startup can convert an older runtime pause for `goal_not_met` into that
  same input request without launching a model. The saved pause must still
  identify the exact planning revision and recorded unmet outcomes. An owner
  pause, newer steering, an open question, unsettled work or an unknown effect
  prevents this conversion.

Pending cancellations or unsettled effects instead cause an obstacle pause:
process exits and effects must be reconciled before planning resumes. A
checkout path-limit observation bound to the current revision and a resumable
phase also triggers an obstacle pause. When no reconciliation is needed, the
runtime rechecks the checkout before re-entering the recorded phase. Host
capacity and provider waits retain their existing runtime rechecks.

A plain project folder, in no Git repository at all, runs the same lifecycle (execution
baseline, worker change lists, review packet, verification, completion and acceptance) on
an observation made without Git. It is chosen when Git itself answers "not a git
repository" and the folder holds no `.git` entry, or when the fixed Git executable is
absent and neither the folder nor any ancestor has a `.git` entry. Git checkouts are
observed by Git, not by the plain walk; a repository Git cannot read (damaged, locked,
owned by another user or untrusted) stays refused with `project_revision_unavailable`. The plain observation walks the folder without following
links: every non-directory entry is deliverable content hashed exactly as above (there are
no ignore rules without a repository, so nothing is ignored and the ignored digest covers
an empty set), the private stores (`.cortex`, `.cortex-dev`, and at the top
`.cortex-dev-owner.json` and `.cortex-workspace-dev.json`) are skipped, a directory holding
a `.git` entry is a nested checkout observed as above, and empty directories count. Its
digest is domain-separated from any repository's. An unreadable directory refuses with
`project_unobservable_unreadable_content`, and more than 300,000 walked entries (or
100,000 files) refuses with `project_unobservable_too_many_paths`; the walk never returns a
partial listing. When either refusal, or `project_revision_unavailable`, stops a task, the
recorded continuation names that cause.

A task never has two drivers: installing a driver for a task cancels and awaits any
prior one, and every exit path of a worker turn in a concurrent batch signals the
siblings. A worker question leaves the task Executing (only the asking worker
waits). A worker without an engine session reference cannot open a question; the
request is refused instead of stopping sibling workers. An incoming prompt on a paused task is refused
without any commit while an owned process is unconfirmed, exactly as Resume is.

State, graph and events survive process loss. Retry requires observed engine
absence and no uncertain action receipt. Review binds the project digest from
dispatch through verdict publication, verification and completion; a
`REVIEW_NOT_REQUIRED` record binds its observed digest the same way. See
[verification status](../../project/verification.md) for automated recovery test coverage.
No unsupported reconnect or absent observation is treated as successful recovery.

### Liveness invariant

An active task always has a live attempt (its driver: coordinator, worker, reviewer or
verification) or a recorded wait with a concrete waker: an open owner question or
permission, an owner action, a continuation the runtime owes, or the pause. A task in
`EXECUTING`, `REVIEWING`, `VERIFYING` or `RECONCILING` that has neither is a runtime
fault, not a wait. A project's service looks for it every 15 seconds and when a project
opens, so a restart finds the same task again from the store alone. A task whose last
recorded event is older than 45 seconds, whose process holds no driver, no Pull driver
and no archive fence, and that has no open owner question, owner action or owed
continuation is handed to its coordinator through the ordinary technical stop
`liveness_<reason>` and its continuation. The reason names the graph fact found:
`ready_node_unassigned`, `assignment_not_started`, `running_node_without_worker`,
`dependency_never_settles`, `failed_node_unhandled`,
`execution_finished_without_transition`, `review_without_reviewer`,
`verification_without_runner` or `reconciliation_without_coordinator`. Each recovery records
`TASK_LIVENESS_RECOVERY` with the reason, the attempt, the idle time and a compact graph
state (ready, running, blocked, failed and completed nodes) that the coordinator reads from its
capsule. Repeats without progress in between are spaced 90 s, 180 s, 360 s and so on up to
30 minutes, and the count restarts at the first real progress event (an attempt delivered,
a worker result, an accepted plan, a review start, a passed verification, an owner answer or
steering). From the fourth recovery the task shows an owner-visible reason and a wait named
`no_live_attempt` with the owner as next actor; the runtime keeps recovering at the longest
gap. A refused stop is recorded and spaced by the same backoff. Sprint planning tasks and
tasks in `RECOVERING`, `WAITING_USER` or `PAUSED` are not covered because their recorded
owner (the continuation, the question, the owner) already names who acts next.

### Scheduling watchdog

The liveness check only sees a task whose process holds no driver. A driver that is
installed but missed its wake, and a planning task left without one, are found by the
per-task scheduling watchdog in the same pass. A task in `PLANNING`, `EXECUTING`,
`REVIEWING` or `VERIFYING` qualifies when this process runs no turn for it (a turn counts
from before its engine start, so engine-slot and command-admission waits inside it are
live), no supervised command and no runtime verification, and the store names no wait:
no runtime blocker or hold, no open owner question, owner action or decision, no external
wait, no open or checkpointed worker wait, no write-lease wait
(`NATIVE_WRITE_CONFLICT_WAITING`) and no completed copy whose files wait for a named,
still-active holder (`waiting_on` in its latest `ASSIGNMENT_WORKTREE_INTEGRATION_DEFERRED`;
see [workspaces and integration](../workspaces-and-integration/index.md)). When such a task recorded nothing for 3 minutes the
watchdog re-runs the existing scheduling decision and records `TASK_SCHEDULING_WATCHDOG`
(action, attempt, idle time, graph state): a driven task is woken first (`wake`, the
driver re-reads its step); a driver that a wake did not move is cancelled and the task
resumed through the ordinary resume path (`restart_driver`, at most 30 s for the driver to
end; a driver that does not end is left alone and logged); a task without a driver is
resumed (`resume`). A driverless task that breaks the liveness invariant stays with the
liveness recovery. Repeats without progress are spaced 6, 12, 24 and then 30 minutes. The
watchdog's own record is not activity for the liveness and stall checks.

A recorded write wait keeps the task quiet only while the same blocker still
holds the relevant scope under the scheduler's admission rules. The watchdog
rechecks the holding at most 30 seconds apart. A released or replaced holding
can wake the driver before the ordinary idle grace. The driver rechecks admission
before it claims anything. A parked dependency whose producer has no active
assignment is checked against the current plan and accepted results.

After three minutes of either wait the watchdog records
`TASK_SCHEDULING_WAIT_STALE` once for the source wait event. The task card shows
the blocking step or file holding, who must act when known, and the elapsed
wait on the current read. This report does not count towards task progress.
The coordinator's next capsule or short reference includes the current
blocker, elapsed seconds and next step. It omits the notice as soon as the
holder releases the reservation or the dependency has an accepted result.
The card shows independent work during the wait when a current assignment has
an observed delivery, an unsettled turn, and no registered wait of its own.

A coordinator or handoff session (coordinator, active steering, owner decision, peer
coordination, handoff, dependency handoff or shared conflict) that does not start within
10 minutes of its connection-slot and provider-hold waits (engine admission and handshake)
ends with `turn_start_timeout` and is started once more on the same route
(`NATIVE_TURN_START_RETRIED`); a second miss ends the turn as a failed start, which the
driver's ordinary stop and continuation handle.

### Interrupted turns continue by themselves

An interrupted turn (an engine exit, a service restart, a stalled driver or another
runtime-side interrupt) never leaves the task waiting for the owner. A task in
`RECOVERING` with no owed continuation, no runtime hold or paused continuation, no open
owner question or owner action, every owned process settled and no driver, turn or
command in this process is continued by the runtime after a 20-second grace, through the
same transition as the owner's Continue: unknown-outcome effects are recorded as
settled-unknown (`settled_by: runtime_continue`, never as success; the next coordinator
re-verifies them), `TURN_INTERRUPTED` marks the boundary and the coordinator is relaunched
from the retained state. When this happened three times within 30 minutes, the next
interruption takes the next rung of the strategy ladder instead (replan, then an
escalated or fallback route) through the ordinary stop `turn_interrupted_repeatedly` and
its continuation. Each decision records `TASK_INTERRUPTION_CONTINUED` (action `continue`
or `escalate`, reason, repeat count). Only an explicit owner Stop or Pause, a real owner
question or an owner action leaves the task waiting.

### Dead ends never loop

The runtime does not admit the same recovery guidance again. For coordinator recovery, see
[Technical recovery decisions](#technical-recovery-decisions). The dependency and
stall paths below hand observed dead ends to the coordinator.

- **Empty dependency decisions.** Each dependency decision turn has a 10-minute budget of
  its own, counted from prompt delivery and shown to the coordinator in the turn's `limits`
  section; the route's 30-second deadline bounds only single engine protocol requests, not
  the turn. A parked dependency wait whose coordinator ended two turns (the first and its
  one repair) on the same decision snapshot without deciding gets no third turn, however
  long it has been. The runtime records `DEPENDENCY_NO_PROGRESS` once for that snapshot
  after independent workers and ready work have drained. A live driver rechecks
  after process and command settlement. When several waits have exhausted their
  turns, a single `RETURNED_TO_COORDINATOR` with reason `dependency_no_progress`
  names the first parked node in `handoff` and carries its checkpoint in
  `dependency`. The `dependencies` list records each exhausted wait, node,
  snapshot, turn count and checkpoint. A consumer waiting on a blocked
  prerequisite can follow it into recovery. An unrelated wait with a decision
  still available takes priority. The revision's unfinished waits and nodes
  are cancelled as for any return, and the planning coordinator adds the step the
  checkpoint needs, for example a repair outside the parked worker's scope, keeping
  retained independent results. When the runtime already replanned a dependency dead end
  of the same node since the owner's last answer, message or Resume of a runtime pause, or
  the coordinator return budget is spent, it requests a delivery decision with
  the unfinished node, checkpoint, snapshot and turn count. The coordinator sees
  any absent checkpoint details in the retained observation. A checkpoint's
  description of a tool refusal does not authorize relaunching the worker.
  Resume rechecks the existing decision before starting another turn.
- **Stall watchdog.** A task in `PLANNING`, `EXECUTING` or `RECOVERING` whose process holds
  no driver, that records nothing for 10 minutes (`CORTEX_STALL_SECS` overrides), shows no
  open question and has no recorded wait records `STALL_DETECTED`. The first stall since
  the owner's last input uses the ordinary technical stop `task_stalled`
  (`action: technical_stop`) to hand the task to its coordinator. A repeated or
  refused stop requests a coordinator delivery decision (`action: delivery_decision`)
  with the observed idle time, graph, unfinished steps and any stop refusal.
  Both routes wait for process termination, known command effects and
  cancellation settlement. A live write-access wait, a future retry deadline
  or another registered wait takes precedence. An explicit Pause remains in
  effect until the owner resumes.
- **Host commands and a shared file.** A task whose assignment holds only a proposal scope
  for a shared file may still run host commands (a build beside a shared ledger). Only a
  write to the shared file itself is proposal-only: the runtime captures the file before the
  command, and if it differs afterwards restores it and returns
  `shared_file_write_reverted` so the worker sends the edit with `shared_file_coordination`.
  Direct `outside_write` to the shared file stays refused.

Until progress resumes, the task's status shows the reason and who acts next ("No worker
was running (a ready step had no assignment). The coordinator is taking over.") with the
warning `task_without_live_attempt`, instead of an unexplained Working.

### Web UI presentation notes

- A paused task keeps the pause icon in the sidebar and is not counted in the project's Needs you badge; only a real question or permission shows the question icon.
- A tool row with no command, path or report shows the tool name after its icon in the conversation, worker activity and work details; the name is hidden visually only when a target is shown.
- Hover highlights in the work-details evidence lists are inset from the separator lines, a worker activity view never adds a second dock scrollbar, and report dialogs allow text selection and copying.
- The task plan is shown with the conversation, not in Work details: a Plan button in the bar just above the composer reads its progress (`done/total`, with `Plan rN, X of Y done` as its accessible name) and never covers a message or the Latest control. It opens a list of the steps with their state; a step opens a dialog with its whole objective, scope, dependencies (named by step number), state, role and, once finished, the worker's result. The service sends each plan node's full objective, scope and dependencies (no preview clip), and the dialog body scrolls and allows selection and copying. The plan expansion in the feed opens the same dialog.
- In Work details, Current workers is always the last block, below the folds and any write denials, so a running command appearing or ending under a worker does not move the content above it.

### Owner answers to an Automatic loop question

The owner's answer settles the runtime's loop question once: the question is answered, never listed as open again, and the same unchanged stop is not asked again under a new id. While a worker delegation or capacity reservation of the task is still live, the runtime keeps the answer and the continuation it owes, applies it by itself once those workers settle (the host retries on every capacity change), and the card shows the answer as received and queued. The answer is never dropped and never needs a second press.

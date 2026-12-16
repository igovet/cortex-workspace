# Architecture overview

Cortex is the Cortex Workspace: native desktop and Android apps over the local `workspace-service` runtime. The service runs its own project-bound runtime with a [private home store](storage.md#where-the-database-lives-and-how-it-moves) per project and channel and starts Codex or Claude ACP engines, or the optional OpenCode v2 engine, as outgoing sessions. Models propose work and interpret evidence; the runtime owns lifecycle, dependency scheduling, rights, routing, independent review, verification and completion. The current security contract is [SECURITY.md](../../SECURITY.md).

The product contains no Python. The Python runtime (`src/`), its tests, `.venv` and the Python helper scripts were removed on 2026-11-16. The workspace service has only the native Rust execution host: it has no legacy child, no helper scripts, and no `CORTEX_WORKSPACE_NATIVE=0` emergency opt-out. Build, packaging and setup tooling is Rust (`cortex-xtask`, `cortex-owner-tools`).

## Approved next-build responsibility boundary

The following boundary is approved for the next build and is a target until its
implementation and release checks are complete. It does not change the current
runtime contract by itself. The coordinator remains responsible for task
strategy, decomposition, worker selection, recovery choices, review findings,
and the decision to request another model turn. Workers solve their assigned
work within their declared role, tools and scope. The independent reviewer
continues to provide the required independent assessment.

The runtime remains responsible for tool admission, permissions, process
settlement, resource and write-conflict control, durable state, receipts,
recovery of uncertain effects, evidence binding, required review and
verification gates, and completion safety. It may refuse an unsafe action and
may report a typed obstacle, but it must not silently turn a technical failure
into a different model strategy or owner request. A retry requires changed
evidence or an explicitly recorded coordinator decision. Completed independent
work remains applicable when a later repair affects a narrower scope.

The target preserves the existing role model and the mandatory independent
review. It reduces automatic plan fusion, repair routing, review cycling and
failure classification to runtime safety checks plus coordinator decisions.
The target is a planned change, not a release claim. See the [orchestration
responsibility boundary](../features/orchestration/index.md#responsibility-boundary).

## Crates

- `crates/cortex-core` owns the store, lifecycle, scheduler, routing, recovery
  context and report publication. Each logical project and channel has a
  private store with transactional state and outbox records. Workspace stores
  compact relational state in one durable SQLite database (format 14) and the
  conversation history in an append-only `history.index` file beside it. Core
  also reads format-12 SQLite stores read-only and migrates format 11, 12 and 13
  stores to 14. Draft, report and pipeline publication uses file intents and
  request receipts.
  [Core storage](storage.md#rust-core-storage-domain)
- `crates/cortex-engine`: outgoing engine sessions, the brokered MCP gateway, permission policy, tool schema catalogue (`schema::catalogue`), and the `cortex-mcp-relay` relay.
- `crates/workspace-service`: the window-independent native execution host (`native_*` modules), configuration readers and the owner/maintenance machine tools.
- `crates/workspace-protocol`: the Workspace wire contract; its schema is `crates/workspace-protocol/schema/workspace.json`.
- `crates/workspace-remote`: embedded remote access over `iroh` (host and client halves, pairing links, paired-device registry, tunnel); the host runs inside the Workspace service and is off by default. `crates/workspace-service/src/remote.rs` and `remote_policy.rs` hold its owner-only methods and the closed allowlist of what a paired device may call.
- `crates/workspace-client`: the machine-service bridge and request allowlist shared by the desktop shell and the Android app (`apps/cortex-workspace-android`).
- `crates/workspace-client-core`: UI-free state, navigation, persistence, view models and background transport for the native Workspace clients.
- `crates/workspace-slint-ui`: the shared Slint UI (`.slint` sources and Rust glue) of the native Workspace clients; it selects no Slint backend or renderer. `apps/cortex-workspace-slint-desktop` is the native desktop binary (winit backend) and `apps/cortex-workspace-slint-android` the Android `cdylib` with `android_main` (a plain library on the Linux host). They are built in parallel with the Tauri clients until every screen is ported (ADR 0015 in `docs/cortex-workspace/adr/`).
- `crates/cortex-owner-tools`: the owner tools binary (settings API, automatic setup, setup commands, task timings, project-store administration, uninstall).
- `crates/cortex-xtask`: generators, package stamp, pins check, bounded test runner, build driver and the installed real-input gate (`scripts/cortex-xtask.sh`).

On startup, both [native Slint shells](../cortex-workspace/architecture.md#native-slint-client-startup)
open the client core's persistent state separately from Tauri. Desktop uses the
authenticated Linux service socket; Android uses only its own saved pairing and
stays `Unpaired` without one. They do not select a project, task, sprint or execution.
The core reads machine-level data and updates its store off the UI thread; the
shells dispatch changes to the Slint event loop and own shutdown.

## Native host

Ordinary worker commands use host-visible, mode-specific mounts and share the
host network with every command view. Automatic verification uses the
host-visible read-only profile; its commands also run with the host network.
The explicitly selected shared container verifier instead runs its pinned
container with `--network=none` and a read-only source snapshot. Neither route
is a general jail for native engine processes.
A writing worker can request a host command directly. The runtime can also route an eligible
privilege request before sandbox launch, or reroute once when the command
supervisor proves the payload never started. Both routes use `outside_command`
consent: Guarded and Development ask the owner; Auto decides automatically.
Started runs and runs whose launch is uncertain are not replayed on the host.
See [the command backend](native-runtime.md#brokered-command-namespace-backend).

Workspace sprint planning is a read-only Core task execution bound to the
sprint planning policy. Its plan arrives through the runtime-validated
`sprint_plan_submit` tool and an independent review. Retained events record
draft growth and accepted plan versions for the coordinator continuation budget.
See [Sprint planning limits](../cortex-workspace/local-task-execution.md#sprint-planning-limits).

<a name="rust-core-migration"></a>

The desktop service selects the Rust Core for native-owned projects. It hosts one reusable, read-only Core projection provider per opened logical project/channel for desktop task pages, detail/state and filtered history. `native.query` reads those projections directly; a committed-outbox tail feeds the Core EventStream and the native desktop subscription. Small task upserts/removals update the UI without rereading the task list. The same service retains a reusable native draft writer and acquires a cooperative Core owner lease before starting a project controller. Plain `tasks.create` writes go directly to Core; attachment-bearing creates, legacy decisions, results, configuration and unsupported execution controls refuse or use their existing adapters.

`workspace-service::native_sessions` composes Core-owned channels, outgoing coordinator/worker sessions, the MCP broker and the default-deny permission policy. Worker questions, informational coordinator answers, validated plan intake and execution/review inline report/results are implemented in its narrowed catalogue. Publication runs on the owned writer lane with a durable full-payload binding; report file integrity is observed before the result/event/receipt transaction. The host embeds generated canonical coordinator/worker instructions and role-scoped skill/reference data (see `crates/cortex-xtask` `generate-instructions`); its Codex supplement is derived from the served tool schemas. The trusted `bind_workspace` hook binds an existing native task/epoch to a saved desktop draft and logical display session atomically. Public ACP messages and minimal tool activity use that session's existing history/outbox path, with real child attempt/session checks and no thoughts or raw tool inputs/outputs; a tool call keeps its kind, locations and a bounded, credential-redacted selection of its input (path, command, query, skill or report reference, and a non-private edit's text and diff).

Core [execution](../../crates/cortex-core/src/lifecycle/execution.rs) settles review and reserves assignments. Both a full pass and a refill use the same [worker recovery](../../crates/cortex-core/src/lifecycle/worker_recovery.rs), [admission checks](../../crates/cortex-core/src/lifecycle/admission.rs) and scheduler. A refill returns only new reservations. A repair enters execution again before its first claim so pending input can change what runs.

Format 14 orders every commit through SQLite's write lock. History pages
append to `history.index` and sync in the commit hook before the new roots
commit. Independent live text and eligible worker tool activity publish typed
rows in task-scoped batches; mixed display batches and ordered barriers still
use the shared commit ordering. Eligible plain owner commands can be recorded
during an independent display or task-bound SQL batch. The project writer
applies the durable command records under the current lease and checkout
binding before they enter the normal draft or steering flow.
[Storage and commit order](storage.md#workspace-format-14)

A coordinator with a confirmed delivery cursor receives new facts through
the [continuation path](../../crates/cortex-core/src/coordinator_delta.rs).
An explicit pause stays in force until Resume. An idle active conversation
can continue when no driver, live attempt, unresolved command or other wait
owns the next action. Reports that arrive during an active turn remain beyond
the current delivery boundary.

The [phase decision](../../crates/cortex-core/src/lifecycle/completion/phase.rs)
records a coordinator request to start review or verification without
replacing the plan. The driver validates that request against the live graph
before consuming it. The runtime still owns admission, permissions, required
independence and the final evidence checks.

The host obtains checkout observations outside the write transaction and runs bounded read-only verification commands. The [driver](../../crates/workspace-service/src/native_driver.rs) passes observations to Core lifecycle transactions and returns a typed [DriverStep](../../crates/cortex-core/src/lifecycle/driver_step.rs) to the [runtime](../../crates/workspace-service/src/native_runtime.rs). The step distinguishes dispatch, waiting, further observation, shared-conflict handling, rechecking, coordinator continuation, hold and stop. The [JSON view](../../crates/workspace-service/src/native_step_view.rs) serves callers of the public advance operations. It cannot be submitted as a decision.

A wait carries its reason, task or revision scope, next actor, wake signal and any earlier retry deadline. Before reading the graph, the runtime registers for task, capacity and dependency notifications. The selected wait always listens for task notifications and can also listen for capacity changes or dependency notifications according to its reason. Stop and cancellation can interrupt the wait. The timer uses the earlier of the polling interval and the retry deadline when a retry is pending.

If another task needs a waiting writer's shared checkout files, the native
runtime checks earlier effects at the end of the turn and retires the session.
Only confirmed shutdown releases its reservation. An answer makes the step
eligible for normal admission and the new brief links to the original answers.
The scheduling watchdog rechecks write admission and records a stale wait
once per source event when it persists for three minutes. The diagnostic
preserves the waiting step and any known holder. The watchdog also surfaces
stalled parked dependencies without active producers. Confirmed release
wakes the scheduler through the ordinary admission path.

Automatic continuation can reconcile an earlier provisioned session after
checking its retained owner epoch, channel, assignment and reservation, the
absence of a running driver and project engine, and the command outcomes.
An unresolved eligible exit produces a delay diagnostic after 15 seconds
and continues through background rechecks.
[Worker recovery](../features/recovery-and-replacement/index.md)

An immediate `Recheck` sends the runtime through queued owner input before it asks the driver for another step. For consecutive immediate rechecks, the runtime compares the reason and revision in the decision together with the stored task phase, revision and latest event ID, read in one snapshot. An identical consecutive value returns `native_driver_progress_limit`. A wait or another decision ends that chain. Coordinator continuation separately rechecks ownership, phase and revision after route lookup, before recording a coordinator turn.

The host assembles evidence from the checkout, retained reports and command output, and worker exit records. In `ANSWER_READY` or `RECONCILING`, Core's `finish_tx` rechecks ownership, phase and revision before applying pending owner input or refreshing verification. It checks required outputs and release gates before certifying the result against the evidence bound to review and verification. When Core returns synthesis for publication, the host writes it to the task's native ACP transcripts in the same transaction as the result and its state transition.

Native permission asks are cancelled with a retained diagnostic. The host confirms the route and model against observed ACP options. For a project-folder Start, admission commits the draft binding, runtime task/epoch, saved input, receipt and outbox before engine dispatch. A separate-worktree Start first records a durable intent, provisions under the logical repository lock, and commits the verified checkout binding with runtime admission before dispatch. Exact retries do not replay effects. A draft's saved model/effort/mode/language settings are qualified through the same per-task route as its coordinator turns before admission; an unavailable model or unsupported effort refuses with its own code before any effect. For separate worktrees, native sessions, brokered operations, review and verification resolve the authenticated checkout from Core; config, scheduling ownership and storage still belong to the logical project. See [separate worktrees](../cortex-workspace/local-task-execution.md#separate-worktrees).

`cortex-core::strategy` selects orchestration depth, review policy and relevant
memory from retained evidence. Core lifecycle transactions own plan and review
events, custody and the gates. The host's `native_driver` advances runtime state.
A task-local lease prevents duplicate verification. The scheduler protects the verifier's checkout from conflicting writes and can assign work in a separate checkout while the command runs. The verifier checks the current owner, plan revision, review or owner decision, checkout binding and observed inputs before applying a result.

Its `verification` and `sprints` modules handle command verification and the sprint
queue. The `native_runtime` controller composes admission, endpoint rechecks, route
qualification and engine turns in its `admission`, `external_probe`, `routes` and
`turns` modules. Those modules consume policy through the same runtime path for
every Workspace task.

The engine reader keeps protocol notifications in order through a bounded FIFO.
When its 256-event queue fills, the reader applies backpressure instead of
dropped-event shutdown; it never coalesces distinct updates. Cancellation uses
the independent writer path, and process-exit observation does not depend on
free queue capacity. A reserved terminal slot lets transport closure be
reported after queued events drain.

Native-owned desktop controls enter the same host through the service handlers. A per-project control lane serializes receipt admission, task-local pump interruption, observed process settlement and fresh continuation. Stop is resumable Pause; Resume continues the retained task where it was paused (preserved questions and worker waits stay answerable; interrupted work resumes through lost-worker retry or coordinator recovery) and never replans. Explicit Retry, and a message to a task that waits for the owner, is held or was reopened, replan with a fresh coordinator after settlement; a message to a working task settles and interrupts nothing and reaches the coordinator at its next boundary (`cortex_core::lifecycle::steering`). An admitted control that never reaches its finish receipt is closed as an explicit unknown outcome (`native_control_outcome_unknown`, bound to the task revision) that Retry clears and that later restarts do not raise again. Question answers continue the bound waiting worker. Confirmed owner resolution closes without certifying unfinished work. Worker guidance uses an eight-entry assignment-local queue, a confirmed ACP cancel/reply boundary and the same worker session; worker stop revokes only its assignment. Verifier commands retain owned cancellation handles, start/finish events and exact references; owner reruns use stored argv, current result identity/digest and the same sandbox, and a separate command-stop lane stays responsive during a rerun. Service restart resumes settled checkpoints through the same driver; unsettled session/control/verification effects retain unknown-outcome blockers without replay, while paused state and questions/waits are preserved.

Complete report/tool coverage, production route/instruction qualification, permissions and live engine-session reattachment remain incomplete; offline executable/configuration qualification is not live account evidence. A canonical project with recoverable Python-era tasks opens for writing through the Workspace service: it uses the owner fences and recovery, a busy owner is refused, and unsettled effects are not replayed. See [opening Python-era projects](format-migration.md#opening-python-era-projects).


[Core effect assessment](../../crates/cortex-core/src/lifecycle/effects.rs)
reads command and synchronous receipts through one query scoped to the
task, claim, exact attempt or issuing channel. SQLite orders row identifiers
and streams each receipt once. The [receipt rules](../../crates/cortex-core/src/lifecycle/transition/worker_retry.rs)
distinguish process settlement from outcome confirmation. Each caller chooses
a purpose and receives a clear, historical or blocked verdict. Boot checks
process settlement. Recovery and projections exclude previously recorded
uncertainty only for proven retired commands. When the receipt assessment
identifies such historical commands, Core requires a new checkout review
for the current plan even if its files match a prior approval or baseline.
That review permits a fresh verification while preserving the original
unknown command outcome. Completion uses the start of
independent review as the evidence cutoff and separately validates the
approval and verification. Replay still requires a known outcome. The
[cross-restart tests](../../crates/cortex-core/tests/effect_lifecycle.rs)
exercise these decisions on the same receipts.

For a repeated technical work failure, the coordinator proposes a recovery strategy through its existing scoped decision channel. Core validates the offered strategy, exact continuation/admission/revision and remaining attempts, then executes the normal continuation. Model proposals grant no delegation, permission or acceptance authority.

Runtime strategy, bounded fact memory, graph amendment and worker scheduling use the same Core ownership and evidence boundaries. See [execution modes and review risk](../features/task-lifecycle/index.md#execution-modes-and-review-risk), [amending work](../features/task-lifecycle/index.md#amending-work-during-execution), [fact memory](../features/knowledge-routing/index.md#source-backed-fact-memory) and [worker scheduling](../features/task-lifecycle/index.md#worker-scheduling).

Core calls `lifecycle::transition::task::decide` for task creation and
subsequent phase changes. It takes the source phase and a typed command,
then returns the destination or refuses the command. The transaction adapter
checks the relevant owner and evidence requirements and records the outcome.
Workspace and native session starts use `domain::insert_started_task_tx`.
The low-level task machine can also create a task in `CREATED`. Once a task
exists, `domain::apply_tx` reads its current phase and applies the command
in the writer transaction. The service test `lifecycle_authority_tests`
checks literal SQL writes and the callers of the transition and scheduling
adapters in both crates.
The [lifecycle model](spec/README.md) provides an independent reference for
the Rust policy and selected transaction paths.

Core uses deterministic transition functions in `lifecycle/transition.rs`
for node review reconciliation. The caller collects review rows for a single
accepted execution and passes the observed scope to `reconcile_node_review`.
The function returns ordered commands to supersede obsolete packets and
queue a replacement when needed. The same transaction applies these commands,
records events and preserves the scheduler’s existing claim checks. Repeating
the observation against the updated rows produces no further commands.

## Current source map

- `crates/cortex-core/src`: store, lifecycle, scheduler, routing, events, projections, recovery context, ownership and workspace modules.
- `crates/cortex-engine/src`: outgoing engine adapters (`engine.rs`, `external.rs`), the MCP gateway and broker (`gateway.rs`, `broker.rs`), permissions (`permission.rs`) and tool contracts (`schema.rs`).
- `crates/workspace-service/src`: the native host (`native_*`), configuration readers and machine tools. `native_mcp` prepares and records the bundled checkout index; `native_code_intel` refreshes it. See [the built-in codebase endpoint](../features/permissions-and-containment/index.md#built-in-codebase-endpoint).
- `agent-sources/`, `skills/`, `profiles.json`: the five [worker instruction bases](adaptive-profiles.md), competency sources and retained role mappings, rendered by `scripts/cortex-xtask.sh profiles write` and checked by `check-generated`.

Fresh sessions durably initialize Development in the project store. The
host-side MCP broker gives a writing worker's brokered `command_run` in a Development or
Auto task host-writable mounts, with retained cwd/profile/policy receipts. Read-only roles
and automatic verification use the host-visible read-only profile in every
mode. Ordinary verification retains host networking; the isolated shared
container verifier disables container networking. Only existing Git-ignored directories
can retain writes inside the checkout; other checkout writes are discarded or
refused. Neither route is a general jail for native engine processes. This is a
trusted-local-development boundary, not adversarial containment from Docker or
arbitrary owner code. Legacy/missing/unreadable state stays Guarded; explicit
owner choices are preserved. See [access modes](../features/permissions-and-containment/index.md#access-mode-development-guarded-and-auto).

Feature behavior is described in the [feature index](../features/index.md); project-wide rules are in [conventions](conventions.md), [storage](storage.md), [security](security.md) and [verification](verification.md).



Cortex activates only when the owner opens a project in the Workspace. Finding a `.cortex` directory does not activate orchestration. Every logical project has one home store per channel.
